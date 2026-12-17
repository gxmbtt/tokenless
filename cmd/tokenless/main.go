// tokenless 命令行入口。
//
// 设计原则：hook 子命令永远 exit 0 且失败即放行；其它子命令正常返回退出码。
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"sort"
	"strings"
	"syscall"
	"time"

	"github.com/tokenless/tokenless/internal/config"
	"github.com/tokenless/tokenless/internal/core"
	"github.com/tokenless/tokenless/internal/doctor"
	"github.com/tokenless/tokenless/internal/hook"
	"github.com/tokenless/tokenless/internal/install"
	"github.com/tokenless/tokenless/internal/mcpx"
	"github.com/tokenless/tokenless/internal/proto"
	"github.com/tokenless/tokenless/internal/selftest"
	"github.com/tokenless/tokenless/internal/stats"
	"github.com/tokenless/tokenless/internal/tokens"
)

const version = "0.1.0"

func main() {
	if len(os.Args) < 2 {
		usage()
		os.Exit(2)
	}
	cmd, args := os.Args[1], os.Args[2:]
	var code int
	switch cmd {
	case "hook":
		code = cmdHook(args)
	case "run":
		code = cmdRun(args)
	case "mcp":
		code = cmdMCP(args)
	case "retrieve":
		code = cmdRetrieve(args)
	case "stats":
		code = cmdStats(args)
	case "doctor":
		code = cmdDoctor(args)
	case "install":
		code = cmdInstall(args)
	case "uninstall":
		code = cmdUninstall(args)
	case "calibrate":
		code = cmdCalibrate(args)
	case "selftest":
		code = cmdSelftest(args)
	case "version", "--version", "-v":
		fmt.Printf("tokenless %s\n", version)
	case "help", "--help", "-h":
		usage()
	case "__mcp_echo":
		_ = mcpx.ServeEcho(os.Stdin, os.Stdout, os.Stderr)
	default:
		fmt.Fprintf(os.Stderr, "tokenless: 未知命令 %q\n\n", cmd)
		usage()
		code = 2
	}
	os.Exit(code)
}

func usage() {
	fmt.Print(`tokenless - 面向 AI coding agent 的工具输出压缩器

用法:
  tokenless hook --host <host> --event post-tool        # 宿主 hook 入口（读 stdin JSON）
  tokenless mcp -- <上游 MCP 命令...>                    # MCP stdio 代理（schema/结果压缩 + 恢复）
  tokenless run -- <命令...>                             # 显式包装命令并压缩输出
  tokenless retrieve <id> [--json]                      # 取回被省略的原文
  tokenless stats summary|list|show|compare|gc|reset    # 本地统计
  tokenless doctor [--host all] [--json] [--probe]      # 能力探测与自检
  tokenless install --host <host> [--dry-run]           # 写入宿主配置（可逆）
  tokenless uninstall --host <host>                     # 移除 tokenless 配置
  tokenless calibrate [文件...]                         # token 估算校准
  tokenless selftest [--json]                           # 端到端自测（无需 go test）
  tokenless version

常用:
  tokenless doctor --host all --probe
  tokenless hook --host claude-code --event post-tool < payload.json
  tokenless mcp -- npx -y @modelcontextprotocol/server-filesystem /repo

配置: ~/.config/tokenless/config.toml（可用 --config 覆盖）
数据: ~/.local/share/tokenless（可用 --home 覆盖，含 stash/stats）
`)
}

// ---- 通用 ----

func loadEngine(cfgPath, home string) (*core.Engine, *config.Config) {
	if home != "" {
		os.Setenv("TOKENLESS_HOME", home)
	}
	if cfgPath == "" {
		cfgPath = os.Getenv("TOKENLESS_CONFIG")
	}
	cfg, err := config.Load(cfgPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: 配置解析失败，回退默认值: %v\n", err)
		cfg = config.Default()
	}
	return core.New(cfg), cfg
}

func newFlagSet(name string, discard bool) *flag.FlagSet {
	fs := flag.NewFlagSet(name, flag.ContinueOnError)
	if discard {
		fs.SetOutput(io.Discard)
	}
	return fs
}

// ---- hook ----

func cmdHook(args []string) (code int) {
	defer func() {
		if r := recover(); r != nil {
			fmt.Fprintf(os.Stderr, "tokenless: hook panic 已放行: %v\n", r)
			code = 0
		}
	}()
	fs := newFlagSet("hook", true)
	host := fs.String("host", "generic", "宿主名")
	event := fs.String("event", "post-tool", "pre-tool|post-tool")
	protocol := fs.String("protocol", "host", "host|v1")
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	shadow := fs.Bool("shadow", false, "影子模式：只计量不改写")
	dry := fs.Bool("dry-run", false, "打印将返回的响应，不写 stash/stats")
	if err := fs.Parse(args); err != nil {
		return 0
	}
	stdin, err := io.ReadAll(io.LimitReader(os.Stdin, 32<<20))
	if err != nil {
		return 0
	}
	eng, cfg := loadEngine(*cfgPath, *home)
	if *shadow {
		cfg.General.Shadow = true
	}
	if *dry {
		cfg.Stats.Enabled = false
		cfg.Stash.Enabled = false
		eng = core.New(cfg)
	}
	res := hook.Run(eng, *host, *event, *protocol, stdin)
	hook.WriteResult(res)
	return 0
}

// ---- run ----

func cmdRun(args []string) (code int) {
	fs := newFlagSet("run", false)
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	quiet := fs.Bool("quiet", false, "仅在压缩生效时打印标记说明")
	_ = fs.Parse(splitAtDash(args))
	cmdArgs := dashArgs(args)
	if len(cmdArgs) == 0 {
		fmt.Fprintln(os.Stderr, "用法: tokenless run -- <命令...>")
		return 2
	}
	eng, _ := loadEngine(*cfgPath, *home)

	var c *exec.Cmd
	if len(cmdArgs) == 1 {
		c = exec.Command("sh", "-c", cmdArgs[0])
	} else {
		c = exec.Command(cmdArgs[0], cmdArgs[1:]...)
	}
	c.Stdin = os.Stdin
	var buf bytes.Buffer
	c.Stdout = &buf
	c.Stderr = &buf
	runErr := c.Run()
	exit := 0
	if ee, ok := runErr.(*exec.ExitError); ok {
		exit = ee.ExitCode()
	} else if runErr != nil {
		fmt.Fprintf(os.Stderr, "tokenless run: %v\n", runErr)
		return 127
	}
	text := buf.String()
	input, _ := json.Marshal(map[string]any{"command": strings.Join(cmdArgs, " ")})
	req := &proto.Request{
		V:      proto.Version,
		Host:   "run",
		Event:  "post-tool",
		Tool:   "Bash",
		Input:  input,
		Result: proto.Result{Text: text, ExitCode: &exit},
	}
	resp := eng.Process(req, "run")
	if resp != nil && resp.Action == proto.ActionReplace {
		fmt.Print(resp.Output)
		if !strings.HasSuffix(resp.Output, "\n") {
			fmt.Println()
		}
		if !*quiet {
			fmt.Fprintf(os.Stderr, "tokenless: %s 节省 %.1f%%（%d → %d tokens）\n",
				resp.Meta.Class, resp.Meta.SavedPct, resp.Meta.TokensBefore, resp.Meta.TokensAfter)
		}
	} else {
		fmt.Print(text)
	}
	return exit
}

func splitAtDash(args []string) []string {
	out := make([]string, 0, len(args))
	for _, a := range args {
		if a == "--" {
			break
		}
		out = append(out, a)
	}
	return out
}

func dashArgs(args []string) []string {
	for i, a := range args {
		if a == "--" {
			return args[i+1:]
		}
	}
	return args
}

// ---- mcp ----

func cmdMCP(args []string) int {
	fs := newFlagSet("mcp", false)
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	if err := fs.Parse(splitAtDash(args)); err != nil {
		return 2
	}
	upstream := dashArgs(args)
	if len(upstream) == 0 {
		fmt.Fprintln(os.Stderr, "用法: tokenless mcp -- <上游 MCP 命令...>")
		return 2
	}
	eng, _ := loadEngine(*cfgPath, *home)
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := mcpx.Run(ctx, eng, mcpx.Options{Upstream: upstream}); err != nil && ctx.Err() == nil {
		fmt.Fprintf(os.Stderr, "tokenless mcp: %v\n", err)
		return 1
	}
	return 0
}

// ---- retrieve ----

func cmdRetrieve(args []string) int {
	fs := newFlagSet("retrieve", false)
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	asJSON := fs.Bool("json", false, "输出元信息 JSON")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	rest := fs.Args()
	if len(rest) == 0 {
		fmt.Fprintln(os.Stderr, "用法: tokenless retrieve <id>")
		return 2
	}
	eng, _ := loadEngine(*cfgPath, *home)
	if eng.Stash == nil {
		fmt.Fprintln(os.Stderr, "tokenless: stash 未启用")
		return 1
	}
	id := strings.TrimSpace(rest[0])
	text, entry, err := eng.Stash.Get(id)
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
		return 1
	}
	if *asJSON {
		b, _ := json.MarshalIndent(map[string]any{"entry": entry, "bytes": len(text)}, "", "  ")
		fmt.Println(string(b))
		return 0
	}
	fmt.Print(text)
	if !strings.HasSuffix(text, "\n") {
		fmt.Println()
	}
	return 0
}

// ---- stats ----

func cmdStats(args []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, "用法: tokenless stats summary|list|show|compare|gc|reset")
		return 2
	}
	sub, rest := args[0], args[1:]
	fs := newFlagSet("stats "+sub, false)
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	asJSON := fs.Bool("json", false, "JSON 输出")
	tag := fs.String("tag", "", "只统计该 tag")
	yes := fs.Bool("yes", false, "确认执行")
	limit := fs.Int("n", 20, "list 条数")
	if err := fs.Parse(rest); err != nil {
		return 2
	}
	eng, _ := loadEngine(*cfgPath, *home)
	if !eng.Cfg.Stats.Enabled {
		fmt.Fprintln(os.Stderr, "tokenless: stats 已关闭")
		return 1
	}
	st := stats.Open(config.StatsPath(), config.SessionDir())
	records, err := st.Records()
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: 读取统计失败: %v\n", err)
		return 1
	}
	switch sub {
	case "summary":
		sum := stats.Summarize(records, *tag)
		if *asJSON {
			printJSON(sum)
			return 0
		}
		printSummary(sum)
		return 0
	case "list":
		start := len(records) - *limit
		if start < 0 {
			start = 0
		}
		rows := records[start:]
		if *asJSON {
			printJSON(rows)
			return 0
		}
		fmt.Printf("%-20s %-10s %-12s %-8s %8s %8s %7s %8s\n", "time", "host", "class", "action", "before", "after", "saved", "ms")
		for _, r := range rows {
			fmt.Printf("%-20s %-10s %-12s %-8s %8d %8d %6.1f%% %8.2f\n",
				shortTime(r.TS), r.Host, r.Class, r.Action, r.TokensBefore, r.TokensAfter, r.SavedPct, r.LatencyMs)
		}
		return 0
	case "show":
		rest := fs.Args()
		if len(rest) == 0 {
			fmt.Fprintln(os.Stderr, "用法: tokenless stats show <stash-id>")
			return 2
		}
		if eng.Stash == nil {
			fmt.Fprintln(os.Stderr, "tokenless: stash 未启用")
			return 1
		}
		text, entry, err := eng.Stash.Get(rest[0])
		if err != nil {
			fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
			return 1
		}
		preview := text
		if len(preview) > 800 {
			preview = preview[:800] + "\n…"
		}
		if *asJSON {
			printJSON(map[string]any{"entry": entry, "bytes": len(text), "preview": preview})
			return 0
		}
		fmt.Printf("id=%s class=%s host=%s tool=%s bytes=%d masked=%v created=%s\n\n%s\n",
			entry.ID, entry.Class, entry.Host, entry.Tool, entry.Bytes, entry.Masked,
			entry.CreatedAt.Format(time.RFC3339), preview)
		return 0
	case "compare":
		rest := fs.Args()
		if len(rest) != 2 {
			fmt.Fprintln(os.Stderr, "用法: tokenless stats compare <sessionA> <sessionB>")
			return 2
		}
		a := stats.Summarize(filterSession(records, rest[0]), "")
		b := stats.Summarize(filterSession(records, rest[1]), "")
		if *asJSON {
			printJSON(map[string]any{"a": a, "b": b})
			return 0
		}
		fmt.Printf("%-12s %8s %10s %10s %8s\n", "session", "records", "before", "after", "saved")
		for name, s := range map[string]stats.Summary{rest[0]: a, rest[1]: b} {
			fmt.Printf("%-12s %8d %10d %10d %7.1f%%\n", name, s.Count, s.TokensBefore, s.TokensAfter, s.SavedPct)
		}
		return 0
	case "gc":
		if eng.Stash == nil {
			fmt.Fprintln(os.Stderr, "tokenless: stash 未启用")
			return 1
		}
		n, err := eng.Stash.GC()
		if err != nil {
			fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
			return 1
		}
		fmt.Printf("清理 %d 条过期 stash\n", n)
		return 0
	case "reset":
		if !*yes {
			fmt.Fprintln(os.Stderr, "将删除全部本地统计；确认请加 --yes")
			return 2
		}
		if err := os.Remove(config.StatsPath()); err != nil && !os.IsNotExist(err) {
			fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
			return 1
		}
		fmt.Println("已清空统计")
		return 0
	}
	fmt.Fprintf(os.Stderr, "tokenless stats: 未知子命令 %q\n", sub)
	return 2
}

func filterSession(records []stats.Record, session string) []stats.Record {
	out := make([]stats.Record, 0, len(records))
	for _, r := range records {
		if r.Session == session {
			out = append(out, r)
		}
	}
	return out
}

func shortTime(ts string) string {
	if t, err := time.Parse(time.RFC3339, ts); err == nil {
		return t.Local().Format("01-02 15:04:05")
	}
	if len(ts) > 19 {
		return ts[:19]
	}
	return ts
}

func printSummary(s stats.Summary) {
	fmt.Printf("records=%d replaced=%d passed=%d\n", s.Count, s.Replaced, s.Passed)
	fmt.Printf("tokens: %d → %d（节省 %d，%.1f%%）\n", s.TokensBefore, s.TokensAfter, s.Saved, s.SavedPct)
	fmt.Printf("latency: p50=%.2fms p95=%.2fms p99=%.2fms\n\n", s.LatencyP50, s.LatencyP95, s.LatencyP99)
	if len(s.ByClass) == 0 {
		return
	}
	classes := make([]string, 0, len(s.ByClass))
	for k := range s.ByClass {
		classes = append(classes, k)
	}
	sort.Strings(classes)
	fmt.Printf("%-14s %6s %10s %10s %8s\n", "class", "count", "before", "after", "saved")
	for _, c := range classes {
		cs := s.ByClass[c]
		fmt.Printf("%-14s %6d %10d %10d %7.1f%%\n", c, cs.Count, cs.TokensBefore, cs.TokensAfter, cs.SavedPct)
	}
	if len(s.ByHost) > 0 {
		hosts := make([]string, 0, len(s.ByHost))
		for k := range s.ByHost {
			hosts = append(hosts, k)
		}
		sort.Strings(hosts)
		fmt.Println()
		fmt.Printf("%-14s %6s %8s\n", "host", "count", "saved")
		for _, h := range hosts {
			hs := s.ByHost[h]
			fmt.Printf("%-14s %6d %8d\n", h, hs.Count, hs.Saved)
		}
	}
}

// ---- doctor ----

func cmdDoctor(args []string) int {
	fs := newFlagSet("doctor", false)
	cfgPath := fs.String("config", "", "配置文件路径")
	home := fs.String("home", "", "数据目录")
	hostFilter := fs.String("host", "all", "宿主名或 all")
	asJSON := fs.Bool("json", false, "JSON 输出")
	probe := fs.Bool("probe", false, "调用宿主 --version 探测")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	_, cfg := loadEngine(*cfgPath, *home)
	rep, err := doctor.Run(cfg, version, *hostFilter, *probe)
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
		return 1
	}
	if *asJSON {
		printJSON(rep)
		return 0
	}
	fmt.Printf("tokenless %s\nconfig: %s (found=%v)\ndata:   %s\n\n", rep.Version, rep.ConfigPath, rep.ConfigFound, rep.DataDir)
	for _, c := range rep.Checks {
		fmt.Printf("[%-4s] %-10s %s\n", c.Status, c.Name, c.Detail)
	}
	fmt.Println()
	fmt.Printf("%-12s %-6s %-10s %-10s %-8s %s\n", "host", "found", "replace", "rewrite", "mcp", "recommended")
	for _, h := range rep.Hosts {
		found := "no"
		if h.Detected {
			found = "yes"
		}
		fmt.Printf("%-12s %-6s %-10v %-10v %-8v %s\n", h.Name, found, h.ReplaceOutput, h.RewriteInput, h.MCP, h.Recommended)
		if h.Version != "" {
			fmt.Printf("%-12s        version: %s\n", "", h.Version)
		}
	}
	if rep.StatsRecords > 0 {
		fmt.Println()
		fmt.Printf("本地统计: %d 条，节省 %d tokens（%.1f%%）\n", rep.StatsRecords, rep.Stats.Saved, rep.Stats.SavedPct)
	}
	return 0
}

// ---- install / uninstall ----

func cmdInstall(args []string) int {
	fs := newFlagSet("install", false)
	host := fs.String("host", "", "宿主名")
	upstream := fs.String("upstream", "", "要代理的上游 MCP 命令（MCP-only 宿主必填）")
	binary := fs.String("binary", "tokenless", "tokenless 可执行路径")
	cfgPath := fs.String("config-path", "", "覆盖宿主配置文件路径")
	dry := fs.Bool("dry-run", false, "只展示将写入的内容")
	profile := fs.String("profile", "", "dsh profile 名")
	asJSON := fs.Bool("json", false, "JSON 输出")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	if *host == "" {
		fmt.Fprintln(os.Stderr, "用法: tokenless install --host <host> [--dry-run] [--upstream \"...\"]")
		return 2
	}
	res, err := install.Install(install.Options{
		Host: *host, Binary: *binary, Upstream: *upstream, ConfigPath: *cfgPath,
		DryRun: *dry, Profile: *profile,
	})
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
		return 1
	}
	if *asJSON {
		printJSON(res)
		return 0
	}
	fmt.Printf("host: %s\n", res.Host)
	if res.Path != "" {
		fmt.Printf("path: %s\n", res.Path)
	}
	if res.Backup != "" {
		fmt.Printf("backup: %s\n", res.Backup)
	}
	if res.Changed {
		if *dry {
			fmt.Println("状态: dry-run（未写入）")
		} else {
			fmt.Println("状态: 已更新")
		}
	} else {
		fmt.Println("状态: 未变更")
	}
	if res.Preview != "" {
		fmt.Println("\n写入内容:")
		fmt.Println(res.Preview)
	}
	for _, n := range res.Notes {
		fmt.Println(n)
	}
	return 0
}

func cmdUninstall(args []string) int {
	fs := newFlagSet("uninstall", false)
	host := fs.String("host", "", "宿主名")
	cfgPath := fs.String("config-path", "", "覆盖宿主配置文件路径")
	dry := fs.Bool("dry-run", false, "只展示将删除的内容")
	profile := fs.String("profile", "", "dsh profile 名")
	asJSON := fs.Bool("json", false, "JSON 输出")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	if *host == "" {
		fmt.Fprintln(os.Stderr, "用法: tokenless uninstall --host <host>")
		return 2
	}
	res, err := install.Uninstall(install.Options{Host: *host, ConfigPath: *cfgPath, DryRun: *dry, Profile: *profile})
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
		return 1
	}
	if *asJSON {
		printJSON(res)
		return 0
	}
	fmt.Printf("host: %s\n", res.Host)
	if res.Path != "" {
		fmt.Printf("path: %s\n", res.Path)
	}
	if res.Changed {
		fmt.Println("状态: 已移除 tokenless 配置")
	} else {
		fmt.Println("状态: 未变更")
	}
	for _, n := range res.Notes {
		fmt.Println(n)
	}
	return 0
}

// ---- calibrate ----

func cmdCalibrate(args []string) int {
	fs := newFlagSet("calibrate", false)
	asJSON := fs.Bool("json", false, "JSON 输出")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	files := fs.Args()
	type row struct {
		Source     string  `json:"source"`
		Bytes      int     `json:"bytes"`
		Lines      int     `json:"lines"`
		Tokens     int     `json:"tokens"`
		CharsPerTok float64 `json:"chars_per_token"`
	}
	rows := []row{}
	if len(files) == 0 {
		stdin, _ := io.ReadAll(io.LimitReader(os.Stdin, 32<<20))
		if len(stdin) == 0 {
			fmt.Fprintln(os.Stderr, "用法: tokenless calibrate <文件...>（或从 stdin 读入）")
			return 2
		}
		rows = append(rows, measure("stdin", stdin))
	}
	for _, f := range files {
		b, err := os.ReadFile(f)
		if err != nil {
			fmt.Fprintf(os.Stderr, "tokenless: %v\n", err)
			return 1
		}
		rows = append(rows, measure(f, b))
	}
	if *asJSON {
		printJSON(rows)
		return 0
	}
	fmt.Printf("%-40s %10s %8s %10s %10s\n", "source", "bytes", "lines", "tokens", "chars/tok")
	for _, r := range rows {
		fmt.Printf("%-40s %10d %8d %10d %10.2f\n", r.Source, r.Bytes, r.Lines, r.Tokens, r.CharsPerTok)
	}
	return 0
}

type measureRow struct {
	Source      string  `json:"source"`
	Bytes       int     `json:"bytes"`
	Lines       int     `json:"lines"`
	Tokens      int     `json:"tokens"`
	CharsPerTok float64 `json:"chars_per_token"`
}

func measure(source string, b []byte) measureRow {
	t := tokens.Estimate(string(b))
	cpt := 0.0
	if t > 0 {
		cpt = float64(len(b)) / float64(t)
	}
	lines := bytes.Count(b, []byte("\n"))
	if len(b) > 0 && b[len(b)-1] != '\n' {
		lines++
	}
	return measureRow{Source: source, Bytes: len(b), Lines: lines, Tokens: t, CharsPerTok: cpt}
}

// ---- selftest ----

func cmdSelftest(args []string) int {
	fs := newFlagSet("selftest", false)
	asJSON := fs.Bool("json", false, "JSON 输出")
	verbose := fs.Bool("verbose", false, "打印每个样本的压缩明细")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	exe, _ := os.Executable()
	rep := selftest.Run(exe, version)
	if *asJSON {
		printJSON(rep)
	} else if *verbose {
		fmt.Print(selftest.Format(rep))
	} else {
		fmt.Printf("tokenless selftest: %d passed, %d failed (%.1fms)\n", rep.Passed, rep.Failed, rep.DurationMs)
		for _, c := range rep.Cases {
			if !c.OK {
				fmt.Printf("  [FAIL] %-26s %s\n", c.Name, c.Detail)
			}
		}
		if rep.Failed == 0 {
			fmt.Printf("  全部通过；样本总节省见 tokenless selftest --verbose\n")
		}
	}
	if rep.Failed > 0 {
		return 1
	}
	return 0
}

func printJSON(v any) {
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		fmt.Fprintf(os.Stderr, "tokenless: JSON 编码失败: %v\n", err)
		return
	}
	fmt.Println(string(b))
}
