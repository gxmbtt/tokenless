// Package install 负责把 tokenless 写进各宿主配置，并支持可逆卸载。
//
// 原则：--dry-run 展示将写入的内容；写入前备份；卸载只删自己的条目，绝不动用户配置。
package install

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"

	tok "github.com/tokenless/tokenless"
	"github.com/tokenless/tokenless/internal/config"
	"github.com/tokenless/tokenless/internal/hosts"
)

// Options 是安装/卸载参数。
type Options struct {
	Host       string
	Binary     string
	Upstream   string
	ConfigPath string
	DryRun     bool
	Profile    string
}

// Result 是安装结果。
type Result struct {
	Host    string
	Path    string
	Changed bool
	Backup  string
	Preview string
	Notes   []string
}

const hookMatcher = "Bash|mcp__.*"

// Install 写入宿主配置。
func Install(opt Options) (Result, error) {
	h, ok := hosts.Get(opt.Host)
	if !ok {
		return Result{}, fmt.Errorf("未知宿主 %q（可用: %s）", opt.Host, strings.Join(hosts.Names(), ", "))
	}
	if opt.Binary == "" {
		opt.Binary = "tokenless"
	}
	path := opt.ConfigPath
	if path == "" {
		path = hosts.Expand(h.ConfigPath)
	}
	switch h.Name {
	case "claude-code", "qoder", "openclaw":
		return installHookJSON(h, path, opt)
	case "zcode", "workbuddy", "qwencode":
		return installMCPJSON(h, path, opt)
	case "codex":
		return installMCPTOML(h, path, opt)
	case "opencode":
		return installOpenCode(h, path, opt)
	case "dsh":
		return installDSH(opt)
	case "generic":
		return Result{Host: h.Name, Notes: []string{
			"通用宿主无需安装配置，直接使用：",
			"  tokenless run -- <命令>",
			"  tokenless mcp -- <上游 MCP 命令...>",
			"  或把 tokenless hook --host generic --protocol v1 接入你自己的管线",
		}}, nil
	}
	return Result{}, fmt.Errorf("宿主 %s 暂无安装器", h.Name)
}

// Uninstall 移除 tokenless 写入的配置（只删自己的条目）。
func Uninstall(opt Options) (Result, error) {
	h, ok := hosts.Get(opt.Host)
	if !ok {
		return Result{}, fmt.Errorf("未知宿主 %q", opt.Host)
	}
	path := opt.ConfigPath
	if path == "" {
		path = hosts.Expand(h.ConfigPath)
	}
	switch h.Name {
	case "claude-code", "qoder", "openclaw":
		return uninstallHookJSON(h, path, opt.DryRun)
	case "zcode", "workbuddy", "qwencode":
		return uninstallMCPJSON(h, path, opt.DryRun)
	case "codex":
		return uninstallMCPTOML(h, path, opt.DryRun)
	case "opencode":
		return uninstallOpenCode(h, path, opt.DryRun)
	case "dsh":
		return Result{Host: h.Name, Notes: []string{
			"dsh 插件需手动移除：",
			"  dsh plugin --profile " + profileName(opt) + " remove @tokenless/dsh",
		}}, nil
	}
	return Result{Host: h.Name, Notes: []string{"该宿主无需卸载"}}, nil
}

func profileName(opt Options) string {
	if opt.Profile != "" {
		return opt.Profile
	}
	return "default"
}

// ---- JSON hooks ----

func hookCommand(hostName, bin string) string {
	return fmt.Sprintf("%s hook --host %s --event post-tool", bin, hostName)
}

func installHookJSON(h hosts.Host, path string, opt Options) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	root, err := readJSONObject(path)
	if err != nil {
		return res, err
	}
	hooks, _ := root["hooks"].(map[string]any)
	if hooks == nil {
		hooks = map[string]any{}
		root["hooks"] = hooks
	}
	list, _ := hooks["PostToolUse"].([]any)
	cmd := hookCommand(h.Name, opt.Binary)
	for _, entry := range list {
		if hasOurHook(entry) {
			res.Notes = append(res.Notes, "PostToolUse 已存在 tokenless hook，无需重复安装")
			return res, nil
		}
	}
	entry := map[string]any{
		"matcher": hookMatcher,
		"hooks": []any{map[string]any{
			"type":    "command",
			"command": cmd,
			"timeout": 5,
		}},
	}
	hooks["PostToolUse"] = append(list, entry)
	res.Changed = true
	res.Preview = renderSnippet(entry)
	if opt.DryRun {
		return res, nil
	}
	res.Backup, err = writeJSONObject(path, root)
	if err != nil {
		return res, err
	}
	res.Notes = append(res.Notes, "已写入 PostToolUse hook："+cmd)
	return res, nil
}

func uninstallHookJSON(h hosts.Host, path string, dry bool) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	root, err := readJSONObject(path)
	if err != nil {
		return res, err
	}
	hooks, _ := root["hooks"].(map[string]any)
	if hooks == nil {
		res.Notes = append(res.Notes, "配置文件不存在或无 hooks，跳过")
		return res, nil
	}
	list, _ := hooks["PostToolUse"].([]any)
	kept := make([]any, 0, len(list))
	removed := 0
	for _, entry := range list {
		if hasOurHook(entry) {
			removed++
			continue
		}
		kept = append(kept, entry)
	}
	if removed == 0 {
		res.Notes = append(res.Notes, "未发现 tokenless hook，跳过")
		return res, nil
	}
	if len(kept) == 0 {
		delete(hooks, "PostToolUse")
	} else {
		hooks["PostToolUse"] = kept
	}
	if len(hooks) == 0 {
		delete(root, "hooks")
	}
	res.Changed = true
	res.Notes = append(res.Notes, fmt.Sprintf("已移除 %d 个 tokenless hook", removed))
	if dry {
		return res, nil
	}
	res.Backup, err = writeJSONObject(path, root)
	return res, err
}

func hasOurHook(entry any) bool {
	m, ok := entry.(map[string]any)
	if !ok {
		return false
	}
	arr, _ := m["hooks"].([]any)
	for _, item := range arr {
		hm, ok := item.(map[string]any)
		if !ok {
			continue
		}
		cmd, _ := hm["command"].(string)
		if strings.Contains(cmd, "tokenless") && strings.Contains(cmd, "hook") {
			return true
		}
	}
	return false
}

// ---- JSON MCP ----

func installMCPJSON(h hosts.Host, path string, opt Options) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	server, notes := mcpServer(opt)
	if server == nil {
		res.Notes = notes
		return res, nil
	}
	root, err := readJSONObject(path)
	if err != nil {
		return res, err
	}
	keys := strings.Split(h.MCPKey, ".")
	node := ensurePath(root, keys)
	if existing, ok := node["tokenless"].(map[string]any); ok {
		if cmd, _ := existing["command"].(string); cmd == opt.Binary {
			res.Notes = append(res.Notes, "已存在 tokenless MCP server，无需重复安装")
			return res, nil
		}
	}
	node["tokenless"] = server
	res.Changed = true
	res.Preview = renderSnippet(map[string]any{"tokenless": server})
	if opt.DryRun {
		return res, nil
	}
	res.Backup, err = writeJSONObject(path, root)
	if err != nil {
		return res, err
	}
	res.Notes = append(res.Notes, "已写入 MCP server：tokenless → "+opt.Upstream)
	return res, nil
}

func uninstallMCPJSON(h hosts.Host, path string, dry bool) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	root, err := readJSONObject(path)
	if err != nil {
		return res, err
	}
	var node map[string]any = root
	for _, k := range strings.Split(h.MCPKey, ".") {
		next, ok := node[k].(map[string]any)
		if !ok {
			res.Notes = append(res.Notes, "未发现 tokenless MCP 配置，跳过")
			return res, nil
		}
		node = next
	}
	existing, ok := node["tokenless"].(map[string]any)
	if !ok {
		res.Notes = append(res.Notes, "未发现 tokenless MCP 配置，跳过")
		return res, nil
	}
	if cmd, _ := existing["command"].(string); cmd != "tokenless" {
		res.Notes = append(res.Notes, "同名 server 不是 tokenless 写入的，拒绝删除")
		return res, nil
	}
	delete(node, "tokenless")
	res.Changed = true
	res.Notes = append(res.Notes, "已移除 tokenless MCP server")
	if dry {
		return res, nil
	}
	res.Backup, err = writeJSONObject(path, root)
	return res, err
}

func mcpServer(opt Options) (map[string]any, []string) {
	if strings.TrimSpace(opt.Upstream) == "" {
		return nil, []string{
			"未提供 --upstream，无法生成可用的 MCP 配置。示例：",
			"  " + opt.Binary + " install --host " + opt.Host + ` --upstream "npx -y @modelcontextprotocol/server-filesystem /repo"`,
			"安装后用宿主自己的 MCP 面板确认 tokenless 已连接；模型会看到 tokenless_retrieve 工具。",
		}
	}
	args := append([]string{"mcp", "--"}, splitArgs(opt.Upstream)...)
	return map[string]any{"command": opt.Binary, "args": toAny(args)}, nil
}

// ---- TOML（Codex）----

func installMCPTOML(h hosts.Host, path string, opt Options) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	if strings.TrimSpace(opt.Upstream) == "" {
		res.Notes = []string{
			"未提供 --upstream。Codex 需要显式指定要代理的 MCP server：",
			`  tokenless install --host codex --upstream "npx -y @modelcontextprotocol/server-filesystem /repo"`,
			"若不希望代理某个 server，可只在 Codex 中使用 tokenless run -- <cmd> 显式压缩。",
		}
		return res, nil
	}
	body, _ := os.ReadFile(path)
	text := string(body)
	if strings.Contains(text, "[mcp_servers.tokenless]") {
		res.Notes = append(res.Notes, "已存在 [mcp_servers.tokenless]，无需重复安装")
		return res, nil
	}
	args := append([]string{"mcp", "--"}, splitArgs(opt.Upstream)...)
	var b strings.Builder
	b.WriteString("\n[mcp_servers.tokenless]\n")
	b.WriteString(fmt.Sprintf("command = %q\n", opt.Binary))
	b.WriteString("args = [")
	for i, a := range args {
		if i > 0 {
			b.WriteString(", ")
		}
		b.WriteString(fmt.Sprintf("%q", a))
	}
	b.WriteString("]\n")
	res.Changed = true
	res.Preview = b.String()
	if opt.DryRun {
		return res, nil
	}
	res.Backup, _ = backupFile(path)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return res, err
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return res, err
	}
	defer f.Close()
	if _, err := f.WriteString(b.String()); err != nil {
		return res, err
	}
	res.Notes = append(res.Notes, "已追加 [mcp_servers.tokenless]")
	return res, nil
}

func uninstallMCPTOML(h hosts.Host, path string, dry bool) (Result, error) {
	res := Result{Host: h.Name, Path: path}
	body, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			res.Notes = append(res.Notes, "配置文件不存在，跳过")
			return res, nil
		}
		return res, err
	}
	lines := strings.Split(string(body), "\n")
	out := make([]string, 0, len(lines))
	removed := 0
	skipping := false
	for _, line := range lines {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "[") {
			skipping = trimmed == "[mcp_servers.tokenless]" || strings.HasPrefix(trimmed, "[mcp_servers.tokenless.")
			if skipping {
				removed++
				continue
			}
		}
		if skipping {
			continue
		}
		out = append(out, line)
	}
	if removed == 0 {
		res.Notes = append(res.Notes, "未发现 [mcp_servers.tokenless]，跳过")
		return res, nil
	}
	res.Changed = true
	res.Notes = append(res.Notes, "已移除 [mcp_servers.tokenless]")
	if dry {
		return res, nil
	}
	res.Backup, _ = backupFile(path)
	return res, os.WriteFile(path, []byte(strings.Join(out, "\n")), 0o644)
}

// ---- OpenCode 插件 ----

func openCodePluginPath(h hosts.Host, path string) string {
	if path != "" {
		if strings.HasSuffix(path, ".json") {
			return filepath.Join(filepath.Dir(path), "plugin", "tokenless.js")
		}
		return path
	}
	base := filepath.Dir(hosts.Expand(h.ConfigPath))
	return filepath.Join(base, "plugin", "tokenless.js")
}

func installOpenCode(h hosts.Host, path string, opt Options) (Result, error) {
	target := openCodePluginPath(h, path)
	res := Result{Host: h.Name, Path: target}
	content, err := tok.Assets.ReadFile("adapters/opencode/tokenless.js")
	if err != nil {
		return res, err
	}
	if existing, err := os.ReadFile(target); err == nil && string(existing) == string(content) {
		res.Notes = append(res.Notes, "OpenCode 插件已是最新")
		return res, nil
	}
	res.Changed = true
	res.Preview = fmt.Sprintf("写入 %d 字节的 OpenCode 插件（tool.execute.after → tokenless hook --protocol v1）", len(content))
	if opt.DryRun {
		return res, nil
	}
	res.Backup, _ = backupFile(target)
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return res, err
	}
	if err := os.WriteFile(target, content, 0o644); err != nil {
		return res, err
	}
	res.Notes = append(res.Notes, "已安装插件；OpenCode 重启或 /reload 后生效")
	return res, nil
}

func uninstallOpenCode(h hosts.Host, path string, dry bool) (Result, error) {
	target := openCodePluginPath(h, path)
	res := Result{Host: h.Name, Path: target}
	if _, err := os.Stat(target); err != nil {
		res.Notes = append(res.Notes, "插件未安装，跳过")
		return res, nil
	}
	res.Changed = true
	if !dry {
		if res.Backup, _ = backupFile(target); res.Backup != "" {
			if err := os.Remove(target); err != nil {
				return res, err
			}
		}
	}
	res.Notes = append(res.Notes, "已移除 OpenCode 插件")
	return res, nil
}

// ---- dsh ----

func installDSH(opt Options) (Result, error) {
	res := Result{Host: "dsh"}
	dir := filepath.Join(config.Home(), "adapters", "dsh")
	entries, err := assetFiles("adapters/dsh")
	if err != nil {
		return res, err
	}
	res.Path = dir
	res.Changed = true
	res.Preview = fmt.Sprintf("解压 dsh 插件到 %s（%d 个文件）", dir, len(entries))
	if !opt.DryRun {
		for name, data := range entries {
			target := filepath.Join(dir, filepath.Base(name))
			if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
				return res, err
			}
			if err := os.WriteFile(target, data, 0o644); err != nil {
				return res, err
			}
		}
	}
	profile := profileName(opt)
	res.Notes = []string{
		"dsh 通过 Cordis 插件接入（原生 post-execute，等价 PostToolUse）：",
		"  dsh plugin --profile " + profile + " add link:" + dir,
		"  dsh --profile " + profile + "   # 之后用 tokenless stats summary 验证节省",
		"卸载：dsh plugin --profile " + profile + " remove @tokenless/dsh",
	}
	return res, nil
}

func assetFiles(root string) (map[string][]byte, error) {
	entries, err := tok.Assets.ReadDir(root)
	if err != nil {
		return nil, err
	}
	out := make(map[string][]byte, len(entries))
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		data, err := tok.Assets.ReadFile(root + "/" + e.Name())
		if err != nil {
			return nil, err
		}
		out[e.Name()] = data
	}
	return out, nil
}

// ---- 通用工具 ----

func readJSONObject(path string) (map[string]any, error) {
	root := map[string]any{}
	body, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return root, nil
		}
		return nil, err
	}
	if strings.TrimSpace(string(body)) == "" {
		return root, nil
	}
	if err := json.Unmarshal(body, &root); err != nil {
		return nil, fmt.Errorf("%s 不是合法 JSON: %w", path, err)
	}
	return root, nil
}

func writeJSONObject(path string, root map[string]any) (string, error) {
	b, err := json.MarshalIndent(root, "", "  ")
	if err != nil {
		return "", err
	}
	b = append(b, '\n')
	backup, _ := backupFile(path)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return backup, err
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), ".tokenless-*")
	if err != nil {
		return backup, err
	}
	name := tmp.Name()
	defer os.Remove(name)
	if _, err := tmp.Write(b); err != nil {
		tmp.Close()
		return backup, err
	}
	if err := tmp.Close(); err != nil {
		return backup, err
	}
	return backup, os.Rename(name, path)
}

func backupFile(path string) (string, error) {
	if path == "" {
		return "", nil
	}
	if _, err := os.Stat(path); err != nil {
		return "", nil
	}
	backup := path + ".tokenless.bak"
	if _, err := os.Stat(backup); err == nil {
		return backup, nil
	}
	body, err := os.ReadFile(path)
	if err != nil {
		return "", err
	}
	if err := os.WriteFile(backup, body, 0o600); err != nil {
		return "", err
	}
	return backup, nil
}

func ensurePath(root map[string]any, keys []string) map[string]any {
	node := root
	for _, k := range keys {
		next, ok := node[k].(map[string]any)
		if !ok {
			next = map[string]any{}
			node[k] = next
		}
		node = next
	}
	return node
}

func renderSnippet(v any) string {
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return ""
	}
	return string(b)
}

func splitArgs(s string) []string {
	return strings.Fields(s)
}

func toAny(in []string) []any {
	out := make([]any, len(in))
	for i, s := range in {
		out[i] = s
	}
	return out
}

// HostsForDocs 返回按名称排序的宿主名（docs 生成/doctor 展示用）。
func HostsForDocs() []string {
	names := hosts.Names()
	sort.Strings(names)
	return names
}
