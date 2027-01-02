//! 安装/卸载：把 tokenless 写进各宿主配置，且可逆。
//!
//! 原则：`--dry-run` 只展示将写入的内容；写入前备份；卸载只删自己的条目，
//! 绝不动用户配置。

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use tokenless_core::config;
use tokenless_core::hosts::{self, Host};

use crate::assets;

/// 安装/卸载参数。
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub host: String,
    pub binary: String,
    pub upstream: String,
    pub config_path: String,
    /// MCP server 配置位置（与 hook 配置分开；为空时用宿主默认值）。
    pub mcp_config_path: String,
    pub dry_run: bool,
    pub profile: String,
}

/// 安装结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct InstallResult {
    pub host: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    pub changed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub backup: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preview: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

const HOOK_MATCHER: &str = "Bash|mcp__.*";

/// 写入宿主配置。
pub fn install(opt: &Options) -> Result<InstallResult, String> {
    let h = hosts::get(&opt.host).ok_or_else(|| {
        format!(
            "未知宿主 {:?}（可用: {}）",
            opt.host,
            hosts::names().join(", ")
        )
    })?;
    let binary = if opt.binary.is_empty() {
        "tokenless".to_string()
    } else {
        opt.binary.clone()
    };
    let path = if opt.config_path.is_empty() {
        hosts::expand(h.config_path)
    } else {
        PathBuf::from(&opt.config_path)
    };
    match h.name {
        // A+B：hook 主路径 + 可选 MCP 兜底（给了 --upstream 才写 MCP）。
        "claude-code" | "qoder" => install_hook_and_mcp(&h, &path, opt, &binary),
        // OpenClaw 没有 Claude 风格 command hook，只承诺 MCP。
        "openclaw" => install_mcp_json(&h, &mcp_path(&h, opt), opt, &binary),
        "zcode" | "workbuddy" | "qwencode" => install_mcp_json(&h, &path, opt, &binary),
        "codex" => install_mcp_toml(&h, &path, opt, &binary),
        "opencode" => install_opencode(&h, &path, opt, &binary),
        "dsh" => install_dsh(&h, opt, &binary),
        _ => Ok(InstallResult {
            host: h.name.to_string(),
            notes: vec![
                "通用宿主无需安装配置，直接使用：".to_string(),
                "  tokenless run -- <命令>".to_string(),
                "  tokenless mcp -- <上游 MCP 命令...>".to_string(),
                "  或把 tokenless hook --host generic --protocol v1 接入你自己的管线".to_string(),
            ],
            ..Default::default()
        }),
    }
}

/// 移除 tokenless 写入的配置（只删自己的条目）。
pub fn uninstall(opt: &Options) -> Result<InstallResult, String> {
    let h = hosts::get(&opt.host).ok_or_else(|| format!("未知宿主 {:?}", opt.host))?;
    let path = if opt.config_path.is_empty() {
        hosts::expand(h.config_path)
    } else {
        PathBuf::from(&opt.config_path)
    };
    match h.name {
        "claude-code" | "qoder" => {
            let mut res = uninstall_hook_json(&h, &path, opt.dry_run)?;
            merge_result(
                &mut res,
                uninstall_mcp_json(&h, &mcp_path(&h, opt), opt.dry_run)?,
            );
            Ok(res)
        }
        "openclaw" => uninstall_mcp_json(&h, &mcp_path(&h, opt), opt.dry_run),
        "zcode" | "workbuddy" | "qwencode" => uninstall_mcp_json(&h, &path, opt.dry_run),
        "codex" => uninstall_mcp_toml(&h, &path, opt.dry_run),
        "opencode" => {
            let mut res = uninstall_opencode(&h, &path, opt.dry_run)?;
            merge_result(
                &mut res,
                uninstall_mcp_json(&h, &mcp_path(&h, opt), opt.dry_run)?,
            );
            Ok(res)
        }
        "dsh" => {
            let mut res = uninstall_mcp_json(&h, &mcp_path(&h, opt), opt.dry_run)?;
            res.notes.push("dsh 插件需手动移除：".to_string());
            res.notes.push(format!(
                "  dsh plugin --profile {} remove @tokenless/dsh",
                profile_name(opt)
            ));
            Ok(res)
        }
        _ => Ok(InstallResult {
            host: h.name.to_string(),
            notes: vec!["该宿主无需卸载".to_string()],
            ..Default::default()
        }),
    }
}

fn profile_name(opt: &Options) -> String {
    if opt.profile.is_empty() {
        // DeepSeek Harness 桌面端使用保留 profile `desktop`；Web 版用 `--profile web`。
        "desktop".to_string()
    } else {
        opt.profile.clone()
    }
}

fn hook_command(host_name: &str, bin: &str) -> String {
    format!("{bin} hook --host {host_name} --event post-tool")
}

fn path_string(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

/// MCP server 的写入位置：显式 `--mcp-config-path` > 宿主默认 > hook 配置覆盖值。
fn mcp_path(h: &Host, opt: &Options) -> PathBuf {
    if !opt.mcp_config_path.is_empty() {
        return PathBuf::from(&opt.mcp_config_path);
    }
    if !h.mcp_config_path.is_empty() {
        return hosts::expand(h.mcp_config_path);
    }
    if !opt.config_path.is_empty() {
        return PathBuf::from(&opt.config_path);
    }
    hosts::expand(h.config_path)
}

/// A+B：先写 hook，再（可选）写 MCP 兜底。
fn install_hook_and_mcp(
    h: &Host,
    path: &Path,
    opt: &Options,
    binary: &str,
) -> Result<InstallResult, String> {
    let mut res = install_hook_json(h, path, opt, binary)?;
    if opt.upstream.trim().is_empty() {
        res.notes.push(format!(
            "未提供 --upstream：仅安装 hook。需要 MCP 兜底时加 --upstream \"<MCP 命令>\"，会写入 {}",
            path_string(&mcp_path(h, opt))
        ));
        return Ok(res);
    }
    merge_result(
        &mut res,
        install_mcp_json(h, &mcp_path(h, opt), opt, binary)?,
    );
    Ok(res)
}

fn merge_result(base: &mut InstallResult, extra: InstallResult) {
    base.changed |= extra.changed;
    if base.backup.is_empty() {
        base.backup = extra.backup;
    }
    if !extra.preview.is_empty() {
        if !base.preview.is_empty() {
            base.preview.push('\n');
        }
        base.preview.push_str(&extra.preview);
    }
    if !extra.path.is_empty() && extra.path != base.path {
        base.notes.push(format!("MCP 配置：{}", extra.path));
    }
    base.notes.extend(extra.notes);
}

// ---- JSON hooks ----

fn install_hook_json(
    h: &Host,
    path: &Path,
    opt: &Options,
    binary: &str,
) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    let mut root = read_json_object(path)?;
    let hooks = ensure_object(&mut root, "hooks");
    let list = hooks
        .entry("PostToolUse".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = Value::Array(Vec::new());
    }
    let entries = list.as_array_mut().expect("上面已保证是数组");
    let cmd = hook_command(h.name, binary);
    if entries.iter().any(has_our_hook) {
        res.notes
            .push("PostToolUse 已存在 tokenless hook，无需重复安装".to_string());
        return Ok(res);
    }
    let entry = serde_json::json!({
        "matcher": HOOK_MATCHER,
        "hooks": [{
            "type": "command",
            "command": cmd,
            "timeout": 5
        }]
    });
    res.preview = render(&entry);
    entries.push(entry);
    res.changed = true;
    if opt.dry_run {
        return Ok(res);
    }
    res.backup = write_json_object(path, &root)?;
    res.notes
        .push(format!("已写入 PostToolUse hook：{cmd}"));
    Ok(res)
}

fn uninstall_hook_json(h: &Host, path: &Path, dry: bool) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    let mut root = read_json_object(path)?;
    let Some(hooks) = root.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        res.notes.push("配置文件不存在或无 hooks，跳过".to_string());
        return Ok(res);
    };
    let mut removed = 0usize;
    if let Some(list) = hooks.get_mut("PostToolUse").and_then(|v| v.as_array_mut()) {
        let before = list.len();
        list.retain(|e| !has_our_hook(e));
        removed = before - list.len();
        if list.is_empty() {
            hooks.remove("PostToolUse");
        }
    }
    if removed == 0 {
        res.notes.push("未发现 tokenless hook，跳过".to_string());
        return Ok(res);
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    res.changed = true;
    res.notes
        .push(format!("已移除 {removed} 个 tokenless hook"));
    if dry {
        return Ok(res);
    }
    res.backup = write_json_object(path, &root)?;
    Ok(res)
}

fn has_our_hook(entry: &Value) -> bool {
    let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) else {
        return false;
    };
    hooks.iter().any(|item| {
        item.get("command")
            .and_then(|v| v.as_str())
            .map(|cmd| cmd.contains("tokenless") && cmd.contains("hook"))
            .unwrap_or(false)
    })
}

// ---- JSON MCP ----

fn install_mcp_json(
    h: &Host,
    path: &Path,
    opt: &Options,
    binary: &str,
) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    let Some(server) = mcp_server(opt, binary)? else {
        res.notes = mcp_server_notes(opt, binary);
        return Ok(res);
    };
    let mut root = read_json_object(path)?;
    let keys: Vec<&str> = h.mcp_key.split('.').collect();
    let node = ensure_path(&mut root, &keys);
    if let Some(existing) = node.get("tokenless").and_then(|v| v.as_object()) {
        if existing.get("command").and_then(|v| v.as_str()) == Some(binary) {
            res.notes
                .push("已存在 tokenless MCP server，无需重复安装".to_string());
            return Ok(res);
        }
    }
    let mut wrapper = Map::new();
    wrapper.insert("tokenless".to_string(), server.clone());
    res.preview = render(&Value::Object(wrapper));
    node.insert("tokenless".to_string(), server);
    res.changed = true;
    if opt.dry_run {
        return Ok(res);
    }
    res.backup = write_json_object(path, &root)?;
    res.notes
        .push(format!("已写入 MCP server：tokenless → {}", opt.upstream));
    Ok(res)
}

fn uninstall_mcp_json(h: &Host, path: &Path, dry: bool) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    let mut root = read_json_object(path)?;
    let keys: Vec<&str> = h.mcp_key.split('.').collect();
    let mut node = &mut root;
    for k in &keys {
        match node.get_mut(*k).and_then(|v| v.as_object_mut()) {
            Some(next) => node = next,
            None => {
                res.notes
                    .push("未发现 tokenless MCP 配置，跳过".to_string());
                return Ok(res);
            }
        }
    }
    let Some(existing) = node.get("tokenless").and_then(|v| v.as_object()) else {
        res.notes
            .push("未发现 tokenless MCP 配置，跳过".to_string());
        return Ok(res);
    };
    let cmd_is_ours = existing
        .get("command")
        .and_then(|v| v.as_str())
        .map(|c| c.contains("tokenless"))
        .unwrap_or(false);
    let has_mcp_arg = existing
        .get("args")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().any(|x| x.as_str() == Some("mcp")))
        .unwrap_or(false);
    if !(cmd_is_ours && has_mcp_arg) {
        res.notes
            .push("同名 server 不是 tokenless 写入的，拒绝删除".to_string());
        return Ok(res);
    }
    node.remove("tokenless");
    prune_empty(&mut root, &keys);
    res.changed = true;
    res.notes.push("已移除 tokenless MCP server".to_string());
    if dry {
        return Ok(res);
    }
    res.backup = write_json_object(path, &root)?;
    Ok(res)
}

/// 删除条目后把变空的父对象一并剪掉，避免留下 `mcpServers: {}`。
fn prune_empty(root: &mut Map<String, Value>, keys: &[&str]) -> bool {
    if keys.is_empty() {
        return root.is_empty();
    }
    let k = keys[0];
    if let Some(Value::Object(child)) = root.get_mut(k) {
        if prune_empty(child, &keys[1..]) {
            root.remove(k);
        }
        return root.is_empty();
    }
    false
}

fn mcp_server(opt: &Options, binary: &str) -> Result<Option<Value>, String> {
    if opt.upstream.trim().is_empty() {
        return Ok(None);
    }
    let mut args = vec!["mcp".to_string(), "--".to_string()];
    args.extend(split_command(&opt.upstream));
    Ok(Some(serde_json::json!({
        "command": binary,
        "args": args
    })))
}

/// 按 shell 风格切分命令，支持单/双引号与反斜杠转义。
///
/// 旧实现用 `split_whitespace`，`--upstream "npx -y pkg /path with space"` 会被
/// 静默截断；这里至少保证引号内的空格不被拆开。
fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            has_token = true;
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    has_token = true;
                }
                '\\' => escaped = true,
                c if c.is_whitespace() => {
                    if has_token {
                        out.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                }
                c => {
                    cur.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

fn mcp_server_notes(opt: &Options, binary: &str) -> Vec<String> {
    vec![
        "未提供 --upstream，无法生成可用的 MCP 配置。示例：".to_string(),
        format!(
            "  {binary} install --host {} --upstream \"npx -y @modelcontextprotocol/server-filesystem /repo\"",
            opt.host
        ),
        "安装后用宿主自己的 MCP 面板确认 tokenless 已连接；模型会看到 tokenless_retrieve 工具。"
            .to_string(),
    ]
}

// ---- TOML（Codex）----

fn install_mcp_toml(
    h: &Host,
    path: &Path,
    opt: &Options,
    binary: &str,
) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    if opt.upstream.trim().is_empty() {
        res.notes = vec![
            "未提供 --upstream。Codex 需要显式指定要代理的 MCP server：".to_string(),
            format!(
                "  {binary} install --host codex --upstream \"npx -y @modelcontextprotocol/server-filesystem /repo\""
            ),
            "若不希望代理某个 server，可只在 Codex 中使用 tokenless run -- <cmd> 显式压缩。".to_string(),
        ];
        return Ok(res);
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    if existing.contains("[mcp_servers.tokenless]") {
        res.notes
            .push("已存在 [mcp_servers.tokenless]，无需重复安装".to_string());
        return Ok(res);
    }
    let mut args = vec!["mcp".to_string(), "--".to_string()];
    args.extend(split_command(&opt.upstream));
    let args_toml: Vec<String> = args.iter().map(|a| quote_toml(a)).collect();
    let block = format!(
        "\n[mcp_servers.tokenless]\ncommand = {}\nargs = [{}]\n",
        quote_toml(binary),
        args_toml.join(", ")
    );
    res.changed = true;
    res.preview = block.clone();
    if opt.dry_run {
        return Ok(res);
    }
    res.backup = backup_file(path);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    use std::io::Write;
    file.write_all(block.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    res.notes.push("已追加 [mcp_servers.tokenless]".to_string());
    Ok(res)
}

fn quote_toml(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn uninstall_mcp_toml(h: &Host, path: &Path, dry: bool) -> Result<InstallResult, String> {
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(path),
        ..Default::default()
    };
    let body = match fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            res.notes.push("配置文件不存在，跳过".to_string());
            return Ok(res);
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut out: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    let mut skipping = false;
    for line in body.split('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            skipping = trimmed == "[mcp_servers.tokenless]"
                || trimmed.starts_with("[mcp_servers.tokenless.");
            if skipping {
                removed += 1;
                continue;
            }
        }
        if skipping {
            continue;
        }
        out.push(line);
    }
    if removed == 0 {
        res.notes
            .push("未发现 [mcp_servers.tokenless]，跳过".to_string());
        return Ok(res);
    }
    res.changed = true;
    res.notes.push("已移除 [mcp_servers.tokenless]".to_string());
    if dry {
        return Ok(res);
    }
    res.backup = backup_file(path);
    fs::write(path, out.join("\n")).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(res)
}

// ---- OpenCode 插件 ----

fn opencode_plugin_path(h: &Host, path: &Path) -> PathBuf {
    if !path.as_os_str().is_empty() {
        if path_string(path).ends_with(".json") {
            return path
                .parent()
                .unwrap_or(Path::new("."))
                .join("plugin")
                .join("tokenless.js");
        }
        return path.to_path_buf();
    }
    let base = hosts::expand(h.config_path);
    base.parent()
        .unwrap_or(Path::new("."))
        .join("plugin")
        .join("tokenless.js")
}

fn install_opencode(
    h: &Host,
    path: &Path,
    opt: &Options,
    binary: &str,
) -> Result<InstallResult, String> {
    let target = opencode_plugin_path(h, path);
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(&target),
        ..Default::default()
    };
    let content = assets::OPENCODE_PLUGIN;
    let up_to_date = fs::read_to_string(&target)
        .map(|existing| existing == content)
        .unwrap_or(false);
    if up_to_date {
        res.notes.push("OpenCode 插件已是最新".to_string());
    } else {
        res.changed = true;
        res.preview = format!(
            "写入 {} 字节的 OpenCode 插件（tool.execute.after → tokenless hook --protocol v1）",
            content.len()
        );
        if !opt.dry_run {
            res.backup = backup_file(&target);
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            fs::write(&target, content).map_err(|e| format!("{}: {e}", target.display()))?;
            res.notes
                .push("已安装插件；OpenCode 重启或 /reload 后生效".to_string());
        }
    }
    // MCP 工具调用不触发插件 hook，给了 upstream 时再补 MCP 兜底。
    if opt.upstream.trim().is_empty() {
        res.notes.push(format!(
            "未提供 --upstream：MCP 工具调用不会被插件改写。需要兜底时加 --upstream \"<MCP 命令>\"，会写入 {}",
            path_string(&mcp_path(h, opt))
        ));
        return Ok(res);
    }
    merge_result(
        &mut res,
        install_mcp_json(h, &mcp_path(h, opt), opt, binary)?,
    );
    Ok(res)
}

fn uninstall_opencode(h: &Host, path: &Path, dry: bool) -> Result<InstallResult, String> {
    let target = opencode_plugin_path(h, path);
    let mut res = InstallResult {
        host: h.name.to_string(),
        path: path_string(&target),
        ..Default::default()
    };
    if !target.exists() {
        res.notes.push("插件未安装，跳过".to_string());
        return Ok(res);
    }
    res.changed = true;
    if !dry {
        res.backup = backup_file(&target);
        if !res.backup.is_empty() {
            fs::remove_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    res.notes.push("已移除 OpenCode 插件".to_string());
    Ok(res)
}

// ---- dsh ----

fn install_dsh(h: &Host, opt: &Options, binary: &str) -> Result<InstallResult, String> {
    let dir = config::home().join("adapters").join("dsh");
    let mut res = InstallResult {
        host: "dsh".to_string(),
        path: path_string(&dir),
        changed: true,
        preview: format!(
            "解压 dsh 插件到 {}（{} 个文件）",
            dir.display(),
            assets::DSH_FILES.len()
        ),
        ..Default::default()
    };
    if !opt.dry_run {
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for (name, data) in assets::DSH_FILES {
            let target = dir.join(name);
            fs::write(&target, data).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    let profile = profile_name(opt);
    res.notes = vec![
        "dsh 通过 Cordis 插件接入（waterfall tools/post-execute，等价 PostToolUse）：".to_string(),
        format!("  桌面端：插件 → 添加插件，填本地目录 {}", dir.display()),
        format!("  命令行等价：dsh plugin --profile {profile} add link:{}", dir.display()),
        format!("  重启桌面端（或 dsh --profile {profile}），再用 tokenless stats summary 验证"),
        format!("卸载：dsh plugin --profile {profile} remove @tokenless/dsh"),
    ];
    // 插件失效时的兜底：MCP 代理。dsh 本身支持 MCP server。
    if opt.upstream.trim().is_empty() {
        res.notes.push(format!(
            "未提供 --upstream：插件失效时没有兜底。建议加 --upstream \"<MCP 命令>\"，会写入 {}",
            path_string(&mcp_path(h, opt))
        ));
        return Ok(res);
    }
    merge_result(
        &mut res,
        install_mcp_json(h, &mcp_path(h, opt), opt, binary)?,
    );
    res.notes.push(format!(
        "MCP 兜底已写入 {}；桌面端若未读取该文件，请在 设置/MCP（写入 profiles/desktop/cordis.patch.yml）添加同样的 server",
        path_string(&mcp_path(h, opt))
    ));
    Ok(res)
}

// ---- 通用工具 ----

fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let body = match fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if body.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{} 不是 JSON 对象", path.display())),
        Err(e) => Err(format!("{} 不是合法 JSON: {e}", path.display())),
    }
}

fn write_json_object(path: &Path, root: &Map<String, Value>) -> Result<String, String> {
    let mut body = serde_json::to_string_pretty(root)
        .map_err(|e| format!("JSON 序列化失败: {e}"))?;
    body.push('\n');
    let backup = backup_file(path);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension(format!(
        "tokenless-tmp-{}-{}",
        std::process::id(),
        tokenless_core::timeutil::now_millis()
    ));
    fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(backup)
}

fn backup_file(path: &Path) -> String {
    if path.as_os_str().is_empty() || !path.exists() {
        return String::new();
    }
    let backup = PathBuf::from(format!("{}.tokenless.bak", path.display()));
    if backup.exists() {
        return path_string(&backup);
    }
    match fs::copy(path, &backup) {
        Ok(_) => path_string(&backup),
        Err(_) => String::new(),
    }
}

fn ensure_object<'a>(root: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let entry = root
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("上面已保证是对象")
}

fn ensure_path<'a>(root: &'a mut Map<String, Value>, keys: &[&str]) -> &'a mut Map<String, Value> {
    let mut node = root;
    for k in keys {
        let entry = node
            .entry(k.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        node = entry.as_object_mut().expect("上面已保证是对象");
    }
    node
}

fn render(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        // 并行测试必须各有独立目录，否则一个用例的清理会删掉另一个的配置。
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "tl-install-{}-{}-{}",
            std::process::id(),
            tokenless_core::timeutil::now_millis(),
            n
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn dry_run_does_not_write() {
        let dir = tmp();
        let target = dir.join("settings.json");
        let opt = Options {
            host: "claude-code".to_string(),
            binary: "tokenless".to_string(),
            config_path: path_string(&target),
            dry_run: true,
            ..Default::default()
        };
        let res = install(&opt).unwrap();
        assert!(res.changed);
        assert!(!target.exists(), "--dry-run 不得写文件");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_then_uninstall() {
        let dir = tmp();
        let target = dir.join("settings.json");
        let opt = Options {
            host: "claude-code".to_string(),
            binary: "tokenless".to_string(),
            config_path: path_string(&target),
            ..Default::default()
        };
        let res = install(&opt).unwrap();
        assert!(res.changed);
        let body = fs::read_to_string(&target).unwrap();
        assert!(body.contains("tokenless hook --host claude-code"));
        uninstall(&Options {
            host: "claude-code".to_string(),
            config_path: path_string(&target),
            ..Default::default()
        })
        .unwrap();
        let body = fs::read_to_string(&target).unwrap();
        assert!(!body.contains("tokenless hook"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_toml_roundtrip() {
        let dir = tmp();
        let target = dir.join("config.toml");
        let opt = Options {
            host: "codex".to_string(),
            binary: "tokenless".to_string(),
            upstream: "npx -y @modelcontextprotocol/server-filesystem .".to_string(),
            config_path: path_string(&target),
            ..Default::default()
        };
        install(&opt).unwrap();
        let body = fs::read_to_string(&target).unwrap();
        assert!(body.contains("[mcp_servers.tokenless]"));
        uninstall(&Options {
            host: "codex".to_string(),
            config_path: path_string(&target),
            ..Default::default()
        })
        .unwrap();
        let body = fs::read_to_string(&target).unwrap();
        assert!(!body.contains("[mcp_servers.tokenless]"));
        let _ = fs::remove_dir_all(&dir);
    }
}
