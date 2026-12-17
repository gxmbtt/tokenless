// Package mcpx 实现 MCP stdio 代理：schema 压缩 + 工具结果压缩 + tokenless_retrieve。
//
// 这是“宿主不能替换工具输出”时的兜底通道（Codex / ZCode / WorkBuddy 等）。
// 代理对客户端与上游都保持 fail-open：任何解析失败都原样转发。
package mcpx

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"sync"

	"github.com/tokenless/tokenless/internal/core"
	"github.com/tokenless/tokenless/internal/proto"
)

const retrieveToolName = "tokenless_retrieve"

// Options 是代理参数。
type Options struct {
	Upstream []string
	Stdin    io.Reader
	Stdout   io.Writer
	Stderr   io.Writer
}

// Run 启动上游 MCP server 并代理双向 JSON-RPC。
func Run(ctx context.Context, eng *core.Engine, opt Options) error {
	if len(opt.Upstream) == 0 {
		return fmt.Errorf("mcp: 缺少上游命令，用法 tokenless mcp -- <upstream...>")
	}
	if opt.Stdin == nil {
		opt.Stdin = os.Stdin
	}
	if opt.Stdout == nil {
		opt.Stdout = os.Stdout
	}
	if opt.Stderr == nil {
		opt.Stderr = os.Stderr
	}
	cmd := exec.CommandContext(ctx, opt.Upstream[0], opt.Upstream[1:]...)
	cmd.Stderr = opt.Stderr
	upIn, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	upOut, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("mcp: 启动上游失败: %w", err)
	}
	p := &proxy{
		eng:      eng,
		client:   opt.Stdout,
		stderr:   opt.Stderr,
		upWriter: &frameWriter{w: upIn},
		clWriter: &frameWriter{w: opt.Stdout},
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		p.pumpUpstream(newFrameReader(upOut))
	}()
	p.pumpClient(newFrameReader(opt.Stdin))
	_ = upIn.Close()
	<-done
	if err := cmd.Wait(); err != nil {
		return fmt.Errorf("mcp: 上游退出: %w", err)
	}
	return nil
}

type proxy struct {
	eng      *core.Engine
	client   io.Writer
	stderr   io.Writer
	upWriter *frameWriter
	clWriter *frameWriter

	mu      sync.Mutex
	pending map[string]string
}

// pumpClient 读客户端请求，必要时拦截/转发。
func (p *proxy) pumpClient(r *frameReader) {
	p.pending = map[string]string{}
	for {
		raw, err := r.read()
		if err != nil {
			return
		}
		if r.contentLength {
			p.upWriter.useContentLength = true
		}
		if len(raw) > 0 && raw[0] != '{' && raw[0] != '[' {
			p.logf("忽略非 JSON 客户端消息: %.80s", raw)
			continue
		}
		var probe struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.Unmarshal(raw, &probe); err != nil {
			p.writeUpstream(raw)
			continue
		}
		key := idKey(probe.ID)
		switch probe.Method {
		case "tools/call":
			var params struct {
				Name      string         `json:"name"`
				Arguments map[string]any `json:"arguments"`
			}
			_ = json.Unmarshal(probe.Params, &params)
			if params.Name == retrieveToolName {
				p.writeClient(retrieveResponse(p.eng, probe.ID, params.Arguments))
				continue
			}
			if key != "" {
				p.setPending(key, "call:"+params.Name)
			}
		case "tools/list":
			if key != "" {
				p.setPending(key, "list")
			}
		case "initialize":
			if key != "" {
				p.setPending(key, "initialize")
			}
		}
		p.writeUpstream(raw)
	}
}

// pumpUpstream 读上游响应，必要时压缩后转发。
func (p *proxy) pumpUpstream(r *frameReader) {
	for {
		raw, err := r.read()
		if err != nil {
			return
		}
		if r.contentLength {
			p.clWriter.useContentLength = true
		}
		if len(raw) > 0 && raw[0] != '{' && raw[0] != '[' {
			p.logf("忽略非 JSON 上游消息: %.80s", raw)
			continue
		}
		var probe struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
		}
		if err := json.Unmarshal(raw, &probe); err != nil {
			p.writeClient(raw)
			continue
		}
		if probe.Method == "" && len(probe.ID) > 0 {
			if kind, ok := p.takePending(idKey(probe.ID)); ok {
				if out, changed := p.postProcess(kind, raw); changed {
					raw = out
				}
			}
		}
		p.writeClient(raw)
	}
}

func (p *proxy) postProcess(kind string, raw []byte) ([]byte, bool) {
	defer func() {
		if r := recover(); r != nil {
			p.logf("压缩异常已放行: %v", r)
		}
	}()
	switch {
	case kind == "list":
		return p.compressToolsList(raw)
	case kind == "initialize":
		return p.annotateInitialize(raw)
	case strings.HasPrefix(kind, "call:"):
		return p.compressCallResult(strings.TrimPrefix(kind, "call:"), raw)
	}
	return raw, false
}

func (p *proxy) compressToolsList(raw []byte) ([]byte, bool) {
	var top map[string]json.RawMessage
	if err := json.Unmarshal(raw, &top); err != nil {
		return raw, false
	}
	resultRaw, ok := top["result"]
	if !ok {
		return raw, false
	}
	var result map[string]any
	if err := json.Unmarshal(resultRaw, &result); err != nil {
		return raw, false
	}
	tools, ok := result["tools"].([]any)
	if !ok {
		return raw, false
	}
	out := make([]any, 0, len(tools)+1)
	hasRetrieve := false
	for _, item := range tools {
		tool, ok := item.(map[string]any)
		if !ok {
			out = append(out, item)
			continue
		}
		if name, _ := tool["name"].(string); name == retrieveToolName {
			hasRetrieve = true
		}
		out = append(out, compressTool(tool))
	}
	if !hasRetrieve {
		out = append(out, retrieveToolSpec())
	}
	result["tools"] = out
	b, err := json.Marshal(result)
	if err != nil {
		return raw, false
	}
	top["result"] = b
	outRaw, err := json.Marshal(top)
	if err != nil {
		return raw, false
	}
	return outRaw, true
}

func compressTool(tool map[string]any) map[string]any {
	out := make(map[string]any, len(tool))
	for k, v := range tool {
		switch k {
		case "description":
			if s, ok := v.(string); ok {
				out[k] = trimDescription(s, 200)
				continue
			}
			out[k] = v
		case "inputSchema":
			out[k] = compressSchema(v, 0)
		case "title", "icons", "examples":
			// 纯展示字段，删除不影响选择与调用。
			continue
		default:
			out[k] = v
		}
	}
	return out
}

var schemaDropKeys = map[string]bool{
	"$schema": true, "$id": true, "$comment": true, "title": true, "default": true,
	"examples": true, "additionalProperties": true, "deprecated": true, "nullable": true,
	"readOnly": true, "writeOnly": true, "$defs": true, "definitions": true,
}

func compressSchema(v any, depth int) any {
	if depth > 4 {
		return v
	}
	switch val := v.(type) {
	case map[string]any:
		out := make(map[string]any, len(val))
		for k, item := range val {
			if schemaDropKeys[k] {
				continue
			}
			switch k {
			case "description":
				if s, ok := item.(string); ok {
					out[k] = trimDescription(s, 100)
					continue
				}
				out[k] = item
			case "properties":
				props, ok := item.(map[string]any)
				if !ok {
					out[k] = item
					continue
				}
				newProps := make(map[string]any, len(props))
				for name, schema := range props {
					newProps[name] = compressSchema(schema, depth+1)
				}
				out[k] = newProps
			case "items", "anyOf", "oneOf", "allOf":
				out[k] = compressSchema(item, depth+1)
			default:
				out[k] = item
			}
		}
		// 守卫：required 必须仍然是 properties 的子集，否则退回原 schema。
		if req, ok := out["required"].([]any); ok {
			props, _ := out["properties"].(map[string]any)
			for _, r := range req {
				name, _ := r.(string)
				if name == "" {
					continue
				}
				if _, exists := props[name]; !exists {
					return v
				}
			}
		}
		return out
	case []any:
		out := make([]any, len(val))
		for i, item := range val {
			out[i] = compressSchema(item, depth+1)
		}
		return out
	}
	return v
}

func trimDescription(s string, max int) string {
	s = strings.TrimSpace(s)
	rs := []rune(s)
	if len(rs) <= max {
		return s
	}
	// 在 max 附近找句末，找不到就按 rune 边界硬截断。
	cut := max
	for i := max; i > max/2; i-- {
		if rs[i-1] == '.' || rs[i-1] == '。' || rs[i-1] == '\n' {
			cut = i
			break
		}
	}
	return strings.TrimSpace(string(rs[:cut])) + "…"
}

func retrieveToolSpec() map[string]any {
	return map[string]any{
		"name": retrieveToolName,
		"description": "取回 tokenless 省略的完整工具输出。当工具结果出现 [tokenless:ID] 标记、" +
			"或需要被省略的细节时，用该 ID 调用本工具。",
		"inputSchema": map[string]any{
			"type": "object",
			"properties": map[string]any{
				"id": map[string]any{"type": "string", "description": "标记里的 tokenless ID"},
			},
			"required": []any{"id"},
		},
	}
}

func (p *proxy) annotateInitialize(raw []byte) ([]byte, bool) {
	var top map[string]json.RawMessage
	if err := json.Unmarshal(raw, &top); err != nil {
		return raw, false
	}
	resultRaw, ok := top["result"]
	if !ok {
		return raw, false
	}
	var result map[string]any
	if err := json.Unmarshal(resultRaw, &result); err != nil {
		return raw, false
	}
	if _, exists := result["instructions"]; exists {
		return raw, false
	}
	result["instructions"] = "工具输出中的 [tokenless:ID] 表示内容被省略；需要细节时调用 tokenless_retrieve。"
	b, err := json.Marshal(result)
	if err != nil {
		return raw, false
	}
	top["result"] = b
	out, err := json.Marshal(top)
	if err != nil {
		return raw, false
	}
	return out, true
}

func (p *proxy) compressCallResult(tool string, raw []byte) ([]byte, bool) {
	var top map[string]json.RawMessage
	if err := json.Unmarshal(raw, &top); err != nil {
		return raw, false
	}
	if _, isErr := top["error"]; isErr {
		return raw, false
	}
	resultRaw, ok := top["result"]
	if !ok {
		return raw, false
	}
	var result map[string]any
	if err := json.Unmarshal(resultRaw, &result); err != nil {
		return raw, false
	}
	content, ok := result["content"].([]any)
	if !ok {
		return raw, false
	}
	changed := false
	for _, item := range content {
		block, ok := item.(map[string]any)
		if !ok {
			continue
		}
		if typ, _ := block["type"].(string); typ != "text" {
			continue
		}
		text, _ := block["text"].(string)
		if len(text) < 1024 {
			continue
		}
		req := &proto.Request{
			V:     proto.Version,
			Host:  "mcp",
			Event: "post-tool",
			Tool:  tool,
			Result: proto.Result{
				Text: text,
			},
		}
		resp := p.eng.Process(req, "mcp")
		if resp != nil && resp.Action == proto.ActionReplace && resp.Output != "" {
			block["text"] = resp.Output
			changed = true
		}
	}
	if !changed {
		return raw, false
	}
	b, err := json.Marshal(result)
	if err != nil {
		return raw, false
	}
	top["result"] = b
	out, err := json.Marshal(top)
	if err != nil {
		return raw, false
	}
	return out, true
}

func retrieveResponse(eng *core.Engine, id json.RawMessage, args map[string]any) []byte {
	want, _ := args["id"].(string)
	if want == "" {
		if v, ok := args["name"].(string); ok {
			want = v
		}
	}
	resp := map[string]any{
		"jsonrpc": "2.0",
		"id":      json.RawMessage(id),
	}
	if eng == nil || eng.Stash == nil {
		resp["result"] = mcpText("tokenless: stash 未启用，无法取回原文。", true)
		return mustJSON(resp)
	}
	text, entry, err := eng.Stash.Get(strings.TrimSpace(want))
	if err != nil {
		resp["result"] = mcpText(fmt.Sprintf("tokenless: 无法取回 %q (%v)", want, err), true)
		return mustJSON(resp)
	}
	body := text
	if entry.Masked {
		body = "tokenless: 该条内容含敏感字段，落盘时已脱敏。\n" + body
	}
	resp["result"] = mcpText(body, false)
	return mustJSON(resp)
}

func mcpText(text string, isError bool) map[string]any {
	return map[string]any{
		"content": []any{map[string]any{"type": "text", "text": text}},
		"isError": isError,
	}
}

func mustJSON(v any) []byte {
	b, err := json.Marshal(v)
	if err != nil {
		return []byte(`{"jsonrpc":"2.0","error":{"code":-32603,"message":"internal error"}}`)
	}
	return b
}

func idKey(raw json.RawMessage) string {
	s := strings.TrimSpace(string(raw))
	if s == "" || s == "null" {
		return ""
	}
	return s
}

func (p *proxy) setPending(key, kind string) {
	p.mu.Lock()
	p.pending[key] = kind
	p.mu.Unlock()
}

func (p *proxy) takePending(key string) (string, bool) {
	p.mu.Lock()
	kind, ok := p.pending[key]
	delete(p.pending, key)
	p.mu.Unlock()
	return kind, ok
}

func (p *proxy) writeUpstream(b []byte) {
	if err := p.upWriter.write(b); err != nil {
		p.logf("写上游失败: %v", err)
	}
}

func (p *proxy) writeClient(b []byte) {
	if err := p.clWriter.write(b); err != nil {
		p.logf("写客户端失败: %v", err)
	}
}

func (p *proxy) logf(format string, args ...any) {
	if p.stderr != nil {
		fmt.Fprintf(p.stderr, "tokenless mcp: "+format+"\n", args...)
	}
}

// --- framing（同时支持 newline-delimited 与 Content-Length，保持与客户端一致）---

type frameReader struct {
	br            *bufio.Reader
	contentLength bool
}

func newFrameReader(r io.Reader) *frameReader {
	return &frameReader{br: bufio.NewReaderSize(r, 64*1024)}
}

func (f *frameReader) read() ([]byte, error) {
	for {
		line, err := f.br.ReadString('\n')
		if err != nil {
			if strings.TrimSpace(line) != "" {
				return []byte(strings.TrimSpace(line)), nil
			}
			return nil, err
		}
		t := strings.TrimSpace(line)
		if t == "" {
			continue
		}
		lower := strings.ToLower(t)
		if strings.HasPrefix(lower, "content-length:") {
			n, perr := strconv.Atoi(strings.TrimSpace(t[len("content-length:"):]))
			if perr != nil {
				return nil, fmt.Errorf("bad Content-Length: %v", perr)
			}
			for {
				h, herr := f.br.ReadString('\n')
				if herr != nil {
					return nil, herr
				}
				if strings.TrimSpace(h) == "" {
					break
				}
			}
			f.contentLength = true
			buf := make([]byte, n)
			if _, rerr := io.ReadFull(f.br, buf); rerr != nil {
				return nil, rerr
			}
			return buf, nil
		}
		return []byte(t), nil
	}
}

type frameWriter struct {
	mu               sync.Mutex
	w                io.Writer
	useContentLength bool
}

func (w *frameWriter) write(b []byte) error {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.useContentLength {
		if _, err := fmt.Fprintf(w.w, "Content-Length: %d\r\n\r\n", len(b)); err != nil {
			return err
		}
		_, err := w.w.Write(b)
		return err
	}
	if _, err := w.w.Write(b); err != nil {
		return err
	}
	_, err := w.w.Write([]byte("\n"))
	return err
}

// Stats 返回代理侧统计路径（doctor 用）。
func Stats() string { return "" }

// sortedKeys 仅用于稳定日志输出。
func sortedKeys(m map[string]any) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}
