// Package hosts 维护宿主能力矩阵与检测逻辑。
//
// 能力矩阵来自设计文档第 4 节的公开能力，版本变动时以 doctor 的实际探测为准：
// 这里声明的是“我们承诺的接入方式”，不是对宿主实现的假设。
package hosts

import (
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"

	"github.com/tokenless/tokenless/internal/config"
)

// Host 描述一个宿主的接入方式。
type Host struct {
	Name          string
	Title         string
	ReplaceOutput bool   // PostToolUse 能否替换工具输出（主路径）
	RewriteInput  bool   // PreToolUse 能否改写命令
	MCP           bool   // 能否作为 MCP 客户端接代理（兜底）
	Strategy      string // 推荐策略
	ConfigPath    string // 宿主配置文件（~ 开头）
	ConfigKind    string // json / toml / dir / manual
	MCPKey        string // 在配置里的 MCP 键路径（doctor/install 用）
	Bin           string // 宿主可执行名
	Notes         string
}

// All 是宿主矩阵。
var All = []Host{
	{
		Name: "claude-code", Title: "Claude Code",
		ReplaceOutput: true, RewriteInput: true, MCP: true,
		Strategy:   "PostToolUse 输出改写（主）+ MCP（补）",
		ConfigPath: "~/.claude/settings.json", ConfigKind: "json", MCPKey: "mcpServers", Bin: "claude",
		Notes: "updatedToolOutput 需要 2.1.121+；hook 失败默认放行，我们始终 exit 0",
	},
	{
		Name: "qoder", Title: "Qoder CLI",
		ReplaceOutput: true, RewriteInput: true, MCP: true,
		Strategy:   "PostToolUse 输出改写（主）+ MCP（补）",
		ConfigPath: "~/.qoder/settings.json", ConfigKind: "json", MCPKey: "mcpServers", Bin: "qoder",
		Notes: "三层配置合并（用户/项目/项目本地）；matcher 支持 ToolName(arg_pattern)",
	},
	{
		Name: "dsh", Title: "DeepSeek Harness",
		ReplaceOutput: true, RewriteInput: false, MCP: true,
		Strategy:   "原生插件 tools/post-execute（等价 PostToolUse）+ MCP",
		ConfigPath: "~/.dsh/profiles", ConfigKind: "dir", MCPKey: "mcpServers", Bin: "dsh",
		Notes: "插件走 Node ≥24.9；升级会破坏 API，需锁版本；npx dsh 解析不到 profile 内插件",
	},
	{
		Name: "opencode", Title: "OpenCode",
		ReplaceOutput: true, RewriteInput: true, MCP: true,
		Strategy:   "1.x tool.execute.after / 2.x ctx.tool.hook（主）+ MCP（补）",
		ConfigPath: "~/.config/opencode/opencode.json", ConfigKind: "json", MCPKey: "mcp", Bin: "opencode",
		Notes: "2.0 重写插件入口；已知 MCP 工具调用不触发插件 hook，需 MCP 代理补位",
	},
	{
		Name: "codex", Title: "Codex CLI",
		ReplaceOutput: false, RewriteInput: false, MCP: true,
		Strategy:   "MCP 代理（主，唯一承诺）",
		ConfigPath: "~/.codex/config.toml", ConfigKind: "toml", MCPKey: "mcp_servers", Bin: "codex",
		Notes: "PostToolUse 只读、updatedInput 实测被拒；不承诺 Bash 输出压缩",
	},
	{
		Name: "zcode", Title: "ZCode (Z.ai)",
		ReplaceOutput: false, RewriteInput: true, MCP: true,
		Strategy:   "MCP 代理（主）+ 可选命令改写",
		ConfigPath: "~/.zcode/cli/config.json", ConfigKind: "json", MCPKey: "mcp.servers", Bin: "zcode",
		Notes: "PostToolUse 明确不能替换输出，只能 additionalContext；PreToolUse 可整段替换",
	},
	{
		Name: "workbuddy", Title: "WorkBuddy（腾讯）",
		ReplaceOutput: false, RewriteInput: false, MCP: true,
		Strategy:   "MCP 代理（主）",
		ConfigPath: "~/.workbuddy/mcp.json", ConfigKind: "json", MCPKey: "mcpServers", Bin: "",
		Notes: "插件与 CodeBuddy Code 同源；桌面端能否加载本地 hook 未证实，只承诺 MCP",
	},
	{
		Name: "openclaw", Title: "OpenClaw",
		ReplaceOutput: true, RewriteInput: false, MCP: true,
		Strategy:   "hook 输出改写（主）+ MCP",
		ConfigPath: "~/.openclaw/settings.json", ConfigKind: "json", MCPKey: "mcpServers", Bin: "openclaw",
		Notes: "成功率随版本变化，按 doctor 结果降级",
	},
	{
		Name: "qwencode", Title: "Qwen Code",
		ReplaceOutput: false, RewriteInput: true, MCP: true,
		Strategy:   "MCP 代理（主）+ 可选命令改写",
		ConfigPath: "~/.qwen/settings.json", ConfigKind: "json", MCPKey: "mcpServers", Bin: "qwen",
		Notes: "当前宿主不可替换输出，扩展能力受限",
	},
	{
		Name: "generic", Title: "通用（显式包装）",
		ReplaceOutput: true, RewriteInput: false, MCP: true,
		Strategy:   "tokenless run -- <cmd> / tokenless mcp -- <upstream>",
		ConfigPath: "", ConfigKind: "manual", Bin: "",
		Notes: "任何能改 base URL/能起子进程的宿主都可显式接入",
	},
}

// Get 按名称查找宿主。
func Get(name string) (Host, bool) {
	name = strings.ToLower(strings.TrimSpace(name))
	for _, h := range All {
		if h.Name == name {
			return h, true
		}
	}
	return Host{}, false
}

// Names 返回全部宿主名（排序后输出，便于 doctor）。
func Names() []string {
	out := make([]string, 0, len(All))
	for _, h := range All {
		out = append(out, h.Name)
	}
	sort.Strings(out)
	return out
}

// Expand 展开 ~ 开头的路径。
func Expand(p string) string {
	if p == "" {
		return ""
	}
	if strings.HasPrefix(p, "~") {
		hd, err := os.UserHomeDir()
		if err == nil {
			return filepath.Join(hd, strings.TrimPrefix(p, "~"))
		}
	}
	return p
}

// Detected 判断宿主是否可能已安装（配置文件存在或可执行文件在 PATH）。
func Detected(h Host) bool {
	if h.ConfigPath != "" {
		if _, err := os.Stat(Expand(h.ConfigPath)); err == nil {
			return true
		}
	}
	if h.Bin != "" {
		if _, err := exec.LookPath(h.Bin); err == nil {
			return true
		}
	}
	return false
}

// Effective 合并用户配置覆盖后的能力。
func Effective(cfg *config.Config, h Host) Host {
	if cfg == nil {
		return h
	}
	if override, ok := cfg.Hosts[h.Name]; ok {
		h.ReplaceOutput = override.ReplaceOutput
		h.RewriteInput = override.RewriteInput
		h.MCP = override.MCP
	}
	return h
}
