// Package selftest 是“开箱即验”的端到端自测：真实跑一遍内核、宿主适配、MCP 代理与安装器。
//
// 它不依赖 go test，二进制拷到任何机器上都能执行：tokenless selftest
package selftest

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	tok "github.com/tokenless/tokenless"
	"github.com/tokenless/tokenless/internal/config"
	"github.com/tokenless/tokenless/internal/core"
	"github.com/tokenless/tokenless/internal/hook"
	"github.com/tokenless/tokenless/internal/install"
	"github.com/tokenless/tokenless/internal/proto"
	"github.com/tokenless/tokenless/internal/tokens"
)

// Case 是单项自测结果。
type Case struct {
	Name   string `json:"name"`
	OK     bool   `json:"ok"`
	Detail string `json:"detail"`
}

// Saving 是单个样本的压缩结果。
type Saving struct {
	Fixture      string  `json:"fixture"`
	Class        string  `json:"class"`
	Action       string  `json:"action"`
	TokensBefore int     `json:"tokens_before"`
	TokensAfter  int     `json:"tokens_after"`
	SavedPct     float64 `json:"saved_pct"`
}

// Report 是自测总报告。
type Report struct {
	Cases      []Case    `json:"cases"`
	Passed     int       `json:"passed"`
	Failed     int       `json:"failed"`
	Savings    []Saving  `json:"savings"`
	LatencyP50 float64   `json:"latency_p50_ms"`
	LatencyP99 float64   `json:"latency_p99_ms"`
	InputBytes int       `json:"perf_input_bytes"`
	DurationMs float64   `json:"duration_ms"`
}

// Add 记录一项结果。
func (r *Report) Add(name string, ok bool, detail string) {
	r.Cases = append(r.Cases, Case{Name: name, OK: ok, Detail: detail})
	if ok {
		r.Passed++
	} else {
		r.Failed++
	}
}

// Run 执行全部自测。exe 是 tokenless 自身可执行文件路径（MCP 子进程用）。
func Run(exe, version string) *Report {
	start := time.Now()
	rep := &Report{}
	tmp, err := os.MkdirTemp("", "tokenless-selftest-*")
	if err != nil {
		rep.Add("tempdir", false, err.Error())
		return rep
	}
	defer os.RemoveAll(tmp)
	oldHome, hadHome := os.LookupEnv("TOKENLESS_HOME")
	oldCfg := os.Getenv("TOKENLESS_CONFIG")
	os.Setenv("TOKENLESS_HOME", tmp)
	os.Setenv("TOKENLESS_CONFIG", filepath.Join(tmp, "config.toml"))
	defer func() {
		if hadHome {
			os.Setenv("TOKENLESS_HOME", oldHome)
		} else {
			os.Unsetenv("TOKENLESS_HOME")
		}
		os.Setenv("TOKENLESS_CONFIG", oldCfg)
	}()

	cfg := config.Default()
	eng := core.New(cfg)

	fixtures := loadFixtures(rep)
	if len(fixtures) == 0 {
		rep.Add("fixtures", false, "未找到内置 fixtures")
	}
	runFixtures(rep, cfg, fixtures)
	runEdgeCases(rep, cfg, eng)
	runHostShapes(rep, cfg)
	runMCPCase(rep, exe)
	runInstallCase(rep, tmp)
	runPerfCase(rep, fixtures)
	rep.DurationMs = float64(time.Since(start).Microseconds()) / 1000
	return rep
}

type fixture struct {
	name  string
	class string
	text  string
}

var fixtureClass = map[string]string{
	"test":        core.ClassTest,
	"build":       core.ClassBuild,
	"search-list": core.ClassSearchList,
	"json":        core.ClassJSON,
	"csv":         core.ClassCSV,
	"log":         core.ClassLog,
	"html":        core.ClassHTML,
	"git-status":  core.ClassGitStatus,
	"git-log":     core.ClassGitLog,
	"git-diff":    core.ClassGitDiff,
	"unknown":     core.ClassUnknown,
}

// 需要达到节省门槛的类别（白名单 L2）。
var savingClasses = map[string]bool{
	core.ClassTest: true, core.ClassBuild: true, core.ClassSearchList: true,
	core.ClassJSON: true, core.ClassCSV: true, core.ClassGitDiff: true, core.ClassLog: true,
}

func loadFixtures(rep *Report) []fixture {
	dirs, err := tok.Assets.ReadDir("fixtures")
	if err != nil {
		return nil
	}
	var out []fixture
	for _, d := range dirs {
		if !d.IsDir() {
			continue
		}
		class, ok := fixtureClass[d.Name()]
		if !ok {
			continue
		}
		files, err := tok.Assets.ReadDir("fixtures/" + d.Name())
		if err != nil {
			continue
		}
		for _, f := range files {
			if f.IsDir() || strings.HasPrefix(f.Name(), ".") {
				continue
			}
			data, err := tok.Assets.ReadFile("fixtures/" + d.Name() + "/" + f.Name())
			if err != nil {
				continue
			}
			out = append(out, fixture{
				name:  d.Name() + "/" + f.Name(),
				class: class,
				text:  string(data),
			})
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].name < out[j].name })
	rep.Add("fixtures", true, fmt.Sprintf("加载 %d 个黄金样本", len(out)))
	return out
}

func runFixtures(rep *Report, cfg *config.Config, fixtures []fixture) {
	classOK := 0
	for _, fx := range fixtures {
		req := &proto.Request{
			V:         proto.Version,
			Host:      "selftest",
			Event:     "post-tool",
			Tool:      "Bash",
			SessionID: "fixture-" + fx.name,
			Result:    proto.Result{Text: fx.text},
		}
		cls := core.Classify(req.Tool, req.Input, fx.text)
		if cls.Class == fx.class {
			classOK++
		} else {
			rep.Add("classify:"+fx.name, false, fmt.Sprintf("期望 %s，得到 %s", fx.class, cls.Class))
		}
		resp := core.New(cfg).Process(req, "hook")
		if resp == nil {
			rep.Add("process:"+fx.name, false, "响应为空")
			continue
		}
		if resp.Action == proto.ActionReplace {
			if resp.Meta == nil || !strings.Contains(resp.Output, "[tokenless") {
				rep.Add("marker:"+fx.name, false, "替换结果缺少恢复标记")
			}
			rep.Savings = append(rep.Savings, Saving{
				Fixture:      fx.name,
				Class:        fx.class,
				Action:       resp.Action,
				TokensBefore: resp.Meta.TokensBefore,
				TokensAfter:  resp.Meta.TokensAfter,
				SavedPct:     resp.Meta.SavedPct,
			})
			if savingClasses[fx.class] && resp.Meta.SavedPct < 25 {
				rep.Add("saving:"+fx.name, false, fmt.Sprintf("节省仅 %.1f%%，低于 25%%", resp.Meta.SavedPct))
			}
		} else {
			rep.Savings = append(rep.Savings, Saving{Fixture: fx.name, Class: fx.class, Action: "pass"})
			if savingClasses[fx.class] {
				rep.Add("saving:"+fx.name, false, "该类别应产生替换，实际 pass")
			}
		}
	}
	rep.Add("classify", classOK == len(fixtures), fmt.Sprintf("%d/%d 样本分类正确", classOK, len(fixtures)))
}

func runEdgeCases(rep *Report, cfg *config.Config, eng *core.Engine) {
	// 1) 小输出必须放行（净收益门控）
	small := &proto.Request{V: 1, Host: "selftest", Event: "post-tool", Tool: "Bash", SessionID: "small", Result: proto.Result{Text: "ok\n"}}
	rep.Add("gate:small", eng.Process(small, "hook").Action == proto.ActionPass, "13 token 级输出应 pass")

	// 2) 错误行必须保留（埋在噪音里）
	var b strings.Builder
	b.WriteString("2026-12-17T10:00:00Z INFO starting build\n")
	for i := 0; i < 400; i++ {
		b.WriteString(fmt.Sprintf("2026-12-17T10:00:%02dZ INFO processing step %d ok\n", i%60, i))
	}
	b.WriteString("2026-12-17T10:01:00Z ERROR failed to connect to db-primary:5432\n")
	for i := 0; i < 400; i++ {
		b.WriteString(fmt.Sprintf("2026-12-17T10:01:%02dZ INFO retry %d scheduled\n", i%60, i))
	}
	errReq := &proto.Request{V: 1, Host: "selftest", Event: "post-tool", Tool: "Bash", SessionID: "err", Result: proto.Result{Text: b.String()}}
	errResp := eng.Process(errReq, "hook")
	if errResp.Action != proto.ActionReplace {
		rep.Add("guard:error", false, "长日志应被压缩，实际 pass")
	} else {
		rep.Add("guard:error", strings.Contains(errResp.Output, "ERROR failed to connect to db-primary"),
			"错误行必须出现在压缩结果中")
		second := eng.Process(&proto.Request{V: 1, Host: "selftest", Event: "post-tool", Tool: "Bash", SessionID: "err2",
			Result: proto.Result{Text: errResp.Output}}, "hook")
		rep.Add("idempotent", second.Action == proto.ActionPass, "二次压缩应放行（无可再省）")
	}

	// 3) 文件读取不压缩
	readReq := &proto.Request{V: 1, Host: "selftest", Event: "post-tool", Tool: "Read", SessionID: "read",
		Result: proto.Result{Text: strings.Repeat("package main\n", 400)}}
	rep.Add("skip:read", eng.Process(readReq, "hook").Action == proto.ActionPass, "Read 工具必须放行")

	// 4) 二进制/NUL 放行
	binReq := &proto.Request{V: 1, Host: "selftest", Event: "post-tool", Tool: "Bash", SessionID: "bin",
		Result: proto.Result{Text: "abc\x00def"}}
	rep.Add("skip:binary", eng.Process(binReq, "hook").Action == proto.ActionPass, "含 NUL 的输出必须放行")

	// 5) stash 往返一致
	if eng.Stash != nil {
		probe := strings.Repeat("stash roundtrip 中文 ✓\n", 100)
		entry, err := eng.Stash.Put(probe, "test", "Bash", "selftest", "s")
		if err != nil {
			rep.Add("stash:roundtrip", false, err.Error())
		} else {
			got, _, gerr := eng.Stash.Get(entry.ID)
			rep.Add("stash:roundtrip", gerr == nil && got == probe, "取回内容必须与原文逐字一致")
		}
	} else {
		rep.Add("stash:roundtrip", false, "stash 未启用")
	}

	// 6) 协议容错：坏 JSON / 未知版本 → pass
	bad := hook.Run(eng, "claude-code", "post-tool", "host", []byte("{not json"))
	rep.Add("protocol:bad_json", len(bad.Stdout) == 0, "非法 JSON 应静默放行")
	future := hook.Run(eng, "dsh", "post-tool", "v1", []byte(`{"v":99,"event":"post-tool"}`))
	rep.Add("protocol:future_version", len(future.Stdout) > 0 && strings.Contains(string(future.Stdout), `"pass"`),
		"未知协议版本必须 pass")
}

func runHostShapes(rep *Report, cfg *config.Config) {
	bigLog := strings.Builder{}
	bigLog.WriteString("============================= test session starts ==============================\n")
	for i := 0; i < 300; i++ {
		bigLog.WriteString(fmt.Sprintf("tests/test_mod.py::test_case_%03d PASSED [%3d%%]\n", i, i/3))
	}
	bigLog.WriteString("========================= 1 failed, 299 passed in 12.3s ========================\n")

	payload, _ := json.Marshal(map[string]any{
		"session_id":      "host-shape",
		"hook_event_name": "PostToolUse",
		"cwd":             "/repo",
		"tool_name":       "Bash",
		"tool_input":      map[string]any{"command": "pytest -q"},
		"tool_response":   map[string]any{"stdout": bigLog.String(), "stderr": "", "interrupted": false},
	})
	res := hook.Run(core.New(cfg), "claude-code", "post-tool", "host", payload)
	var out map[string]any
	if err := json.Unmarshal(res.Stdout, &out); err != nil {
		rep.Add("host:claude-code", false, "输出不是合法 JSON: "+err.Error())
	} else {
		hso, _ := out["hookSpecificOutput"].(map[string]any)
		updated, _ := hso["updatedToolOutput"].(string)
		rep.Add("host:claude-code",
			hso["hookEventName"] == "PostToolUse" && strings.Contains(updated, "[tokenless"),
			"应输出 hookSpecificOutput.updatedToolOutput")
	}

	// Codex 不支持替换输出 → 必须零输出（影子模式只记账）
	codexRes := hook.Run(core.New(cfg), "codex", "post-tool", "host", payload)
	rep.Add("host:codex-shadow", len(codexRes.Stdout) == 0, "Codex 不得输出替换结果")

	// dsh 走协议 v1
	dshRes := hook.Run(core.New(cfg), "dsh", "post-tool", "v1", payload)
	var v1 proto.Response
	if err := json.Unmarshal(dshRes.Stdout, &v1); err != nil {
		rep.Add("host:dsh", false, "v1 响应不合法: "+err.Error())
	} else {
		rep.Add("host:dsh", v1.Action == proto.ActionReplace && strings.Contains(v1.Output, "[tokenless"),
			"dsh 应返回 v1 replace 响应")
	}
}

func runMCPCase(rep *Report, exe string) {
	if exe == "" {
		rep.Add("mcp", false, "无法定位自身可执行文件")
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, exe, "mcp", "--", exe, "__mcp_echo")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		rep.Add("mcp", false, "stdin: "+err.Error())
		return
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		rep.Add("mcp", false, "stdout: "+err.Error())
		return
	}
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		rep.Add("mcp", false, "启动: "+err.Error())
		return
	}
	defer func() {
		_ = stdin.Close()
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = cmd.Wait()
	}()

	br := bufio.NewReaderSize(stdout, 4<<20)
	send := func(v any) error {
		b, _ := json.Marshal(v)
		_, err := stdin.Write(append(b, '\n'))
		return err
	}
	recv := func() (map[string]any, error) {
		line, err := br.ReadString('\n')
		if err != nil {
			return nil, fmt.Errorf("%w (stderr: %.300s)", err, stderr.String())
		}
		var m map[string]any
		if err := json.Unmarshal([]byte(line), &m); err != nil {
			return nil, err
		}
		return m, nil
	}

	if err := send(map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize",
		"params": map[string]any{"protocolVersion": "2025-06-18", "capabilities": map[string]any{},
			"clientInfo": map[string]any{"name": "selftest", "version": "0"}}}); err != nil {
		rep.Add("mcp", false, "initialize 写入失败: "+err.Error())
		return
	}
	if _, err := recv(); err != nil {
		rep.Add("mcp", false, "initialize 响应失败: "+err.Error())
		return
	}
	_ = send(map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"})

	if err := send(map[string]any{"jsonrpc": "2.0", "id": 2, "method": "tools/list"}); err != nil {
		rep.Add("mcp", false, "tools/list 写入失败: "+err.Error())
		return
	}
	listResp, err := recv()
	if err != nil {
		rep.Add("mcp", false, "tools/list 响应失败: "+err.Error())
		return
	}
	digest := digestTools(listResp)
	hasRetrieve := strings.Contains(digest, "tokenless_retrieve")
	rep.Add("mcp:tools-list", hasRetrieve, digest)

	if err := send(map[string]any{"jsonrpc": "2.0", "id": 3, "method": "tools/call",
		"params": map[string]any{"name": "big_log", "arguments": map[string]any{"mode": "full"}}}); err != nil {
		rep.Add("mcp:call", false, "tools/call 写入失败: "+err.Error())
		return
	}
	callResp, err := recv()
	if err != nil {
		rep.Add("mcp:call", false, "tools/call 响应失败: "+err.Error())
		return
	}
	text, dig := firstText(callResp)
	marker := regexp.MustCompile(`tokenless:([0-9a-f]{8})`).FindStringSubmatch(text)
	rep.Add("mcp:result", len(marker) == 2 && strings.Contains(text, "[tokenless:"),
		fmt.Sprintf("压缩后 %d 字符，摘录：%.120s", len(text), dig))
	if len(marker) != 2 {
		return
	}
	id := marker[1]
	if err := send(map[string]any{"jsonrpc": "2.0", "id": 4, "method": "tools/call",
		"params": map[string]any{"name": "tokenless_retrieve", "arguments": map[string]any{"id": id}}}); err != nil {
		rep.Add("mcp:retrieve", false, "写入失败: "+err.Error())
		return
	}
	retrResp, err := recv()
	if err != nil {
		rep.Add("mcp:retrieve", false, "响应失败: "+err.Error())
		return
	}
	full, _ := firstText(retrResp)
	rep.Add("mcp:retrieve", strings.Contains(full, "test_case_150") && len(full) > len(text)*2,
		fmt.Sprintf("取回 %d 字符，含被省略测试名", len(full)))

	// JSON 工具结果压缩
	if err := send(map[string]any{"jsonrpc": "2.0", "id": 5, "method": "tools/call",
		"params": map[string]any{"name": "big_json", "arguments": map[string]any{}}}); err != nil {
		return
	}
	jsonResp, err := recv()
	if err != nil {
		return
	}
	jsonText, _ := firstText(jsonResp)
	rep.Add("mcp:json", strings.Contains(jsonText, "_tokenless_omitted") && json.Valid([]byte(jsonText)),
		fmt.Sprintf("JSON 压缩后仍是合法 JSON（%d 字符）", len(jsonText)))
}

func digestTools(resp map[string]any) string {
	result, _ := resp["result"].(map[string]any)
	tools, _ := result["tools"].([]any)
	var names []string
	for _, t := range tools {
		m, _ := t.(map[string]any)
		name, _ := m["name"].(string)
		desc, _ := m["description"].(string)
		names = append(names, fmt.Sprintf("%s(desc=%d)", name, len(desc)))
	}
	return strings.Join(names, " ")
}

func firstText(resp map[string]any) (string, string) {
	result, _ := resp["result"].(map[string]any)
	content, _ := result["content"].([]any)
	for _, c := range content {
		m, _ := c.(map[string]any)
		if s, ok := m["text"].(string); ok {
			return s, s
		}
	}
	return "", ""
}

func runInstallCase(rep *Report, tmp string) {
	target := filepath.Join(tmp, "host-settings.json")
	res, err := install.Install(install.Options{Host: "claude-code", Binary: "tokenless", ConfigPath: target, DryRun: true})
	if err != nil {
		rep.Add("install:dry-run", false, err.Error())
		return
	}
	_, statErr := os.Stat(target)
	rep.Add("install:dry-run", res.Changed && os.IsNotExist(statErr), "--dry-run 不得写文件")

	res, err = install.Install(install.Options{Host: "claude-code", Binary: "tokenless", ConfigPath: target})
	if err != nil {
		rep.Add("install:write", false, err.Error())
		return
	}
	body, _ := os.ReadFile(target)
	ok := res.Changed && strings.Contains(string(body), "tokenless hook --host claude-code")
	rep.Add("install:write", ok, "应写入 PostToolUse hook")

	if _, err := install.Uninstall(install.Options{Host: "claude-code", ConfigPath: target}); err != nil {
		rep.Add("install:uninstall", false, err.Error())
		return
	}
	body, _ = os.ReadFile(target)
	rep.Add("install:uninstall", !strings.Contains(string(body), "tokenless hook"), "卸载后不得残留 tokenless hook")
}

func runPerfCase(rep *Report, fixtures []fixture) {
	var base string
	for _, fx := range fixtures {
		if fx.class == core.ClassTest {
			base = fx.text
			break
		}
	}
	if base == "" {
		rep.Add("perf", false, "缺少性能样本")
		return
	}
	size := 1 << 20
	text := strings.Repeat(base, size/len(base)+1)[:size]
	o := core.Options{Level: 2, MaxLines: 200, MaxItems: 32, Dedupe: true}
	// 预热
	_ = core.Compress(core.ClassTest, text, o)
	const n = 30
	lat := make([]float64, 0, n)
	for i := 0; i < n; i++ {
		t0 := time.Now()
		_ = core.Compress(core.ClassTest, text, o)
		lat = append(lat, float64(time.Since(t0).Microseconds())/1000)
	}
	sort.Float64s(lat)
	rep.LatencyP50 = lat[len(lat)/2]
	rep.LatencyP99 = lat[len(lat)*99/100]
	rep.InputBytes = len(text)
	rep.Add("perf:1MB", rep.LatencyP99 <= 15,
		fmt.Sprintf("1MB 输入 p50=%.2fms p99=%.2fms（目标 p99 ≤ 15ms）", rep.LatencyP50, rep.LatencyP99))
}

// Format 把报告渲染成人类可读文本。
func Format(rep *Report) string {
	var b strings.Builder
	fmt.Fprintf(&b, "tokenless selftest: %d passed, %d failed (%.1fms)\n", rep.Passed, rep.Failed, rep.DurationMs)
	for _, c := range rep.Cases {
		status := "PASS"
		if !c.OK {
			status = "FAIL"
		}
		fmt.Fprintf(&b, "  [%s] %-26s %s\n", status, c.Name, c.Detail)
	}
	if len(rep.Savings) > 0 {
		b.WriteString("\n压缩效果（按样本）:\n")
		fmt.Fprintf(&b, "  %-40s %-12s %-8s %10s %10s %8s\n", "fixture", "class", "action", "before", "after", "saved")
		var before, after int
		for _, s := range rep.Savings {
			fmt.Fprintf(&b, "  %-40s %-12s %-8s %10d %10d %7.1f%%\n", s.Fixture, s.Class, s.Action, s.TokensBefore, s.TokensAfter, s.SavedPct)
			before += s.TokensBefore
			after += s.TokensAfter
		}
		if before > 0 {
			fmt.Fprintf(&b, "  %-40s %-12s %-8s %10d %10d %7.1f%%\n", "TOTAL", "", "", before, after, tokens.SavingsPct(before, after))
		}
	}
	return b.String()
}
