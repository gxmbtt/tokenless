// Package hook 把宿主事件 JSON 归一化为内核协议，并把内核响应写回宿主格式。
//
// 适配器只做字段映射与能力声明，不含任何压缩策略；策略全部在内核，
// 避免 10 个宿主出现 10 份会漂移的策略。
package hook

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/tokenless/tokenless/internal/core"
	"github.com/tokenless/tokenless/internal/hosts"
	"github.com/tokenless/tokenless/internal/proto"
)

// Result 是适配器输出。
type Result struct {
	Stdout []byte
	Stderr string
}

// Run 处理一次宿主事件。protocol: "host"（默认）或 "v1"。
func Run(eng *core.Engine, hostName, event, protocol string, stdin []byte) Result {
	if protocol == "" {
		protocol = "host"
	}
	hostName = strings.ToLower(strings.TrimSpace(hostName))
	if hostName == "" {
		hostName = "generic"
	}

	req, err := parseRequest(hostName, event, stdin)
	if err != nil {
		return Result{Stderr: fmt.Sprintf("tokenless: bad hook payload: %v", err)}
	}
	if req.Event == "" {
		req.Event = normalizeEvent(event)
	}

	mode := "hook"
	if protocol == "host" {
		h, _ := hosts.Get(hostName)
		h = hosts.Effective(eng.Cfg, h)
		if !h.ReplaceOutput {
			// 宿主不支持替换输出：只计量（影子模式），不改写。
			mode = "shadow"
		}
	}
	resp := eng.Process(req, mode)
	if resp == nil {
		resp = proto.Pass()
	}

	if protocol == "v1" || hostName == "dsh" || hostName == "opencode" || hostName == "generic" {
		return Result{Stdout: resp.Encode()}
	}
	if resp.Action != proto.ActionReplace || resp.Output == "" {
		return Result{}
	}
	out, ok := encodeHost(hostName, resp)
	if !ok {
		return Result{Stderr: fmt.Sprintf("tokenless: host %s 不支持输出替换，已跳过", hostName)}
	}
	return Result{Stdout: out}
}

func parseRequest(hostName, event string, stdin []byte) (*proto.Request, error) {
	trimmed := bytes.TrimSpace(stdin)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, fmt.Errorf("payload 不是 JSON 对象")
	}
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.UseNumber()
	var m map[string]any
	if err := dec.Decode(&m); err != nil {
		return nil, err
	}
	// 已是协议 v1 形态（dsh 插件直连、--protocol v1 复用）
	if _, hasV := m["v"]; hasV {
		if _, hasResult := m["result"]; hasResult {
			if req, err := proto.Parse(trimmed); err == nil {
				if req.Host == "" {
					req.Host = hostName
				}
				return req, nil
			}
		}
	}
	req := &proto.Request{
		V:         proto.Version,
		Host:      hostName,
		Event:     normalizeEvent(pickString(m, "hook_event_name", "hookEventName", "event")),
		SessionID: pickString(m, "session_id", "sessionId", "conversation_id", "conversationId"),
		Tool:      pickString(m, "tool_name", "toolName", "tool"),
		Cwd:       pickString(m, "cwd", "working_directory", "workingDirectory"),
	}
	if req.Event == "" {
		req.Event = normalizeEvent(event)
	}
	if raw := pickRaw(m, "tool_input", "toolInput", "input", "arguments", "args"); raw != nil {
		if b, err := json.Marshal(raw); err == nil {
			req.Input = b
		}
	}
	if raw := pickRaw(m, "tool_response", "toolResponse", "tool_result", "toolResult", "result", "output", "response"); raw != nil {
		text, exit := extractText(raw)
		req.Result = proto.Result{Text: text, ExitCode: exit}
	}
	return req, nil
}

func normalizeEvent(e string) string {
	switch strings.ToLower(strings.TrimSpace(e)) {
	case "", "post-tool", "posttooluse", "post_tool_use", "tool.execute.after", "execute.after", "post-execute":
		return "post-tool"
	case "pre-tool", "pretooluse", "pre_tool_use", "tool.execute.before", "execute.before", "pre-execute":
		return "pre-tool"
	}
	return strings.ToLower(strings.TrimSpace(e))
}

func pickString(m map[string]any, keys ...string) string {
	for _, k := range keys {
		if v, ok := m[k].(string); ok && v != "" {
			return v
		}
	}
	return ""
}

func pickRaw(m map[string]any, keys ...string) any {
	for _, k := range keys {
		if v, ok := m[k]; ok && v != nil {
			return v
		}
	}
	return nil
}

func pickExit(m map[string]any) *int {
	for _, k := range []string{"exit_code", "exitCode", "return_code", "returnCode", "code", "status_code"} {
		v, ok := m[k]
		if !ok {
			continue
		}
		switch n := v.(type) {
		case json.Number:
			if i, err := strconv.Atoi(n.String()); err == nil {
				return &i
			}
		case float64:
			i := int(n)
			return &i
		case string:
			if i, err := strconv.Atoi(strings.TrimSpace(n)); err == nil {
				return &i
			}
		}
	}
	return nil
}

// extractText 从宿主返回结构里提取可读文本。
// 覆盖：纯字符串、{stdout,stderr}、{content:[{type:text,text}]}、{text/output/result}。
func extractText(v any) (string, *int) {
	switch val := v.(type) {
	case nil:
		return "", nil
	case string:
		return val, nil
	case json.Number:
		return val.String(), nil
	case []any:
		parts := make([]string, 0, len(val))
		for _, item := range val {
			if s, ok := item.(string); ok {
				if s != "" {
					parts = append(parts, s)
				}
				continue
			}
			if s, _ := extractText(item); s != "" {
				parts = append(parts, s)
			}
		}
		return strings.Join(parts, "\n"), nil
	case map[string]any:
		exit := pickExit(val)
		stdout, _ := val["stdout"].(string)
		stderr, _ := val["stderr"].(string)
		if stdout != "" || stderr != "" {
			out := stdout
			if stderr != "" {
				if out != "" && !strings.HasSuffix(out, "\n") {
					out += "\n"
				}
				out += stderr
			}
			return out, exit
		}
		if content, ok := val["content"]; ok {
			if s, _ := extractText(content); s != "" {
				return s, exit
			}
		}
		for _, k := range []string{"text", "output", "result", "body", "message", "data", "value"} {
			if inner, ok := val[k]; ok {
				if s, e := extractText(inner); s != "" {
					if e != nil {
						return s, e
					}
					return s, exit
				}
			}
		}
		if len(val) == 0 {
			return "", exit
		}
		// 未知结构：不把整个 JSON 当输出（可能包含图像/元数据），直接放行。
		return "", exit
	}
	return "", nil
}

// encodeHost 把替换结果写回宿主特定格式。
func encodeHost(hostName string, resp *proto.Response) ([]byte, bool) {
	switch hostName {
	case "claude-code", "qoder", "openclaw":
		out := map[string]any{
			"hookSpecificOutput": map[string]any{
				"hookEventName":      "PostToolUse",
				"updatedToolOutput":  resp.Output,
			},
		}
		b, err := json.Marshal(out)
		if err != nil {
			return nil, false
		}
		return b, true
	}
	return nil, false
}

// WriteResult 把适配器输出写到 stdout/stderr。
func WriteResult(r Result) {
	if len(r.Stdout) > 0 {
		os.Stdout.Write(r.Stdout)
		os.Stdout.Write([]byte("\n"))
	}
	if r.Stderr != "" {
		fmt.Fprintln(os.Stderr, r.Stderr)
	}
}
