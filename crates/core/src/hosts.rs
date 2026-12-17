//! 宿主能力矩阵与检测逻辑。
//!
//! 能力矩阵来自设计文档第 4 节与各宿主公开文档；版本变动时以 `doctor --probe`
//! 的实际探测为准。这里声明的是“我们承诺的接入方式”，不是对宿主实现的假设。
//!
//! 两次独立测试后的修正：
//! - dsh：`tools/post-execute` 是 waterfall，插件必须 `await next()` 并返回
//!   `PostToolDecision{kind:'accept',content}`；同时补 MCP 兜底配置位。
//! - OpenClaw：配置在 `~/.openclaw/openclaw.json`，没有 Claude 风格的
//!   `PostToolUse` command hook；因此只承诺 MCP。
//! - Claude Code 的 MCP 配置不在 `settings.json`，而在 `~/.claude.json`。

use std::path::{Path, PathBuf};

use crate::config::Config;

/// 宿主描述。
#[derive(Debug, Clone)]
pub struct Host {
    pub name: &'static str,
    pub title: &'static str,
    /// PostToolUse 能否替换工具输出（主路径）。
    pub replace_output: bool,
    /// PreToolUse 能否改写命令。
    pub rewrite_input: bool,
    /// 能否作为 MCP 客户端接代理（兜底）。
    pub mcp: bool,
    pub strategy: &'static str,
    /// 宿主 hook/插件 配置文件（`~` 开头）。
    pub config_path: &'static str,
    /// json / toml / dir / manual
    pub config_kind: &'static str,
    /// MCP 配置文件的键路径（doctor/install 用）。
    pub mcp_key: &'static str,
    /// MCP server 配置所在文件（与 hook 配置分开，避免写错位置）。
    pub mcp_config_path: &'static str,
    /// 宿主可执行名。
    pub bin: &'static str,
    pub notes: &'static str,
}

const fn h(
    name: &'static str,
    title: &'static str,
    replace_output: bool,
    rewrite_input: bool,
    strategy: &'static str,
    config_path: &'static str,
    config_kind: &'static str,
    mcp_key: &'static str,
    mcp_config_path: &'static str,
    bin: &'static str,
    notes: &'static str,
) -> Host {
    Host {
        name,
        title,
        replace_output,
        rewrite_input,
        mcp: true,
        strategy,
        config_path,
        config_kind,
        mcp_key,
        mcp_config_path,
        bin,
        notes,
    }
}

/// 全部宿主。
pub static HOSTS: &[Host] = &[
    h(
        "claude-code",
        "Claude Code",
        true,
        true,
        "PostToolUse 输出改写（主）+ MCP（补）",
        "~/.claude/settings.json",
        "json",
        "mcpServers",
        "~/.claude.json",
        "claude",
        "updatedToolOutput 需 2.1.121+；hook 失败默认放行，我们始终 exit 0；MCP 配置在 ~/.claude.json",
    ),
    h(
        "qoder",
        "Qoder CLI",
        true,
        true,
        "PostToolUse 输出改写（主）+ MCP（补）",
        "~/.qoder/settings.json",
        "json",
        "mcpServers",
        "~/.qoder/settings.json",
        "qoder",
        "三层配置合并（用户/项目/项目本地）；matcher 支持 ToolName(arg_pattern)",
    ),
    h(
        "dsh",
        "DeepSeek Harness",
        true,
        false,
        "原生插件 tools/post-execute（waterfall，等价 PostToolUse）+ MCP 兜底",
        "~/.dsh/mcp.json",
        "json",
        "mcpServers",
        "~/.dsh/mcp.json",
        "dsh",
        "插件必须 await next() 并返回 PostToolDecision{kind:'accept',content}；Node >=24.9；MCP 为插件失效时的兜底",
    ),
    h(
        "opencode",
        "OpenCode",
        true,
        true,
        "1.x tool.execute.after 插件（主）+ MCP（补）",
        "~/.config/opencode/opencode.json",
        "json",
        "mcp",
        "~/.config/opencode/opencode.json",
        "opencode",
        "2.0 重写插件入口，本插件只覆盖 1.x；MCP 工具调用不触发插件 hook",
    ),
    h(
        "codex",
        "Codex CLI",
        false,
        false,
        "MCP 代理（主，唯一承诺）",
        "~/.codex/config.toml",
        "toml",
        "mcp_servers",
        "~/.codex/config.toml",
        "codex",
        "PostToolUse 只读、updatedInput 实测被拒；不承诺 Bash 输出压缩",
    ),
    h(
        "zcode",
        "ZCode (Z.ai)",
        false,
        true,
        "MCP 代理（主）+ 可选命令改写",
        "~/.zcode/cli/config.json",
        "json",
        "mcp.servers",
        "~/.zcode/cli/config.json",
        "zcode",
        "PostToolUse 明确不能替换输出，只能 additionalContext；PreToolUse 可整段替换",
    ),
    h(
        "workbuddy",
        "WorkBuddy（腾讯）",
        false,
        false,
        "MCP 代理（主）",
        "~/.workbuddy/mcp.json",
        "json",
        "mcpServers",
        "~/.workbuddy/mcp.json",
        "",
        "插件与 CodeBuddy Code 同源；桌面端能否加载本地 hook 未证实，只承诺 MCP",
    ),
    h(
        "openclaw",
        "OpenClaw",
        false,
        false,
        "MCP 代理（主）",
        "~/.openclaw/openclaw.json",
        "json",
        "mcpServers",
        "~/.openclaw/openclaw.json",
        "openclaw",
        "真实配置是 openclaw.json，hook 走插件 tool_result_persist，没有 Claude 风格 PostToolUse command hook；只承诺 MCP",
    ),
    h(
        "qwencode",
        "Qwen Code",
        false,
        true,
        "MCP 代理（主）+ 可选命令改写",
        "~/.qwen/settings.json",
        "json",
        "mcpServers",
        "~/.qwen/settings.json",
        "qwen",
        "当前宿主不可替换输出，扩展能力受限",
    ),
    h(
        "generic",
        "通用（显式包装）",
        true,
        false,
        "tokenless run -- <cmd> / tokenless mcp -- <upstream>",
        "",
        "manual",
        "",
        "",
        "",
        "任何能起子进程的宿主都可显式接入",
    ),
];

/// 按名称查找宿主。
pub fn get(name: &str) -> Option<Host> {
    let name = name.trim().to_lowercase();
    HOSTS.iter().find(|h| h.name == name).cloned()
}

/// 全部宿主名（排序后）。
pub fn names() -> Vec<String> {
    let mut out: Vec<String> = HOSTS.iter().map(|h| h.name.to_string()).collect();
    out.sort();
    out
}

/// 展开 `~` 开头的路径。
pub fn expand(p: &str) -> PathBuf {
    if p.is_empty() {
        return PathBuf::new();
    }
    if let Some(rest) = p.strip_prefix('~') {
        if let Some(home) = user_home() {
            let rest = rest.trim_start_matches(['/', '\\']);
            return home.join(rest);
        }
    }
    PathBuf::from(p)
}

fn user_home() -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 宿主是否可能已安装（配置文件存在或可执行文件在 PATH）。
pub fn detected(h: &Host) -> bool {
    if !h.config_path.is_empty() && expand(h.config_path).exists() {
        return true;
    }
    if !h.mcp_config_path.is_empty() && expand(h.mcp_config_path).exists() {
        return true;
    }
    if !h.bin.is_empty() && find_in_path(h.bin).is_some() {
        return true;
    }
    false
}

/// 在 PATH 里查找可执行文件。
pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 合并用户配置覆盖后的能力。
pub fn effective(cfg: &Config, mut h: Host) -> Host {
    if let Some(caps) = cfg.hosts.get(h.name) {
        h.replace_output = caps.replace_output;
        h.rewrite_input = caps.rewrite_input;
        h.mcp = caps.mcp;
    }
    h
}

/// 配置文件所在目录（不存在也能用于创建）。
pub fn config_dir(h: &Host) -> PathBuf {
    let p = expand(h.config_path);
    p.parent().map(Path::to_path_buf).unwrap_or(p)
}
