//! 宿主事件适配：把宿主 JSON 归一化为内核协议，再把内核响应写回宿主格式。
//!
//! 适配器只做字段映射与能力声明，不含任何压缩策略；策略全部在内核，
//! 避免 10 个宿主出现 10 份会漂移的策略。

use serde_json::{json, Value};

use crate::engine::Engine;
use crate::hosts;
use crate::types::CLASS_FILE_READ;
use tokenless_proto::{Request, Response, ResultPayload, ACTION_REPLACE, VERSION};

/// 只有 v1 是已知版本；其它版本一律 pass（协议文档承诺）。
const VERSION_MISMATCH: &str = "unsupported protocol version";

/// 适配器输出。
#[derive(Debug, Default)]
pub struct HookResult {
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// 处理一次宿主事件。`protocol`: `host`（默认）或 `v1`。
pub fn run(eng: &Engine, host_name: &str, event: &str, protocol: &str, stdin: &[u8]) -> HookResult {
    let protocol = if protocol.is_empty() { "host" } else { protocol };
    let host_name = {
        let h = host_name.trim().to_lowercase();
        if h.is_empty() {
            "generic".to_string()
        } else {
            h
        }
    };

    let mut req = match parse_request(&host_name, event, stdin) {
        Ok(r) => r,
        Err(e) => {
            // 未知协议版本必须放行（文档承诺），且对 v1 通道要显式回一个 pass。
            if e == VERSION_MISMATCH {
                let out = if protocol == "v1"
                    || matches!(host_name.as_str(), "dsh" | "opencode" | "generic")
                {
                    Response::pass().encode()
                } else {
                    Vec::new()
                };
                return HookResult {
                    stdout: out,
                    stderr: String::new(),
                };
            }
            // fail_open.enabled=false 时把原因打出来，便于排查；默认静默放行。
            let stderr = if eng.cfg.fail_open.enabled {
                String::new()
            } else {
                format!("tokenless: bad hook payload: {e}")
            };
            return HookResult {
                stdout: Vec::new(),
                stderr,
            };
        }
    };
    if req.event.is_empty() {
        req.event = normalize_event(event);
    }

    let mut mode = "hook";
    if protocol == "host" {
        let h = hosts::get(&host_name)
            .map(|h| hosts::effective(&eng.cfg, h))
            .unwrap_or_else(|| hosts::get("generic").expect("generic 永远存在"));
        if !h.replace_output {
            // 宿主不支持替换输出：只计量（影子模式），不改写。
            mode = "shadow";
        }
    }
    let resp = eng.process(&req, mode);

    if protocol == "v1" || matches!(host_name.as_str(), "dsh" | "opencode" | "generic") {
        return HookResult {
            stdout: resp.encode(),
            stderr: String::new(),
        };
    }
    if resp.action != ACTION_REPLACE || resp.output.as_deref().unwrap_or("").is_empty() {
        return HookResult::default();
    }
    match encode_host(&host_name, &resp) {
        Some(out) => HookResult {
            stdout: out,
            stderr: String::new(),
        },
        None => HookResult {
            stdout: Vec::new(),
            stderr: format!("tokenless: host {host_name} 不支持输出替换，已跳过"),
        },
    }
}

fn parse_request(host_name: &str, event: &str, stdin: &[u8]) -> Result<Request, String> {
    let text = String::from_utf8_lossy(stdin);
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return Err("payload 不是 JSON 对象".to_string());
    }
    let Value::Object(map) = serde_json::from_str::<Value>(trimmed).map_err(|e| e.to_string())?
    else {
        return Err("payload 不是 JSON 对象".to_string());
    };
    // 已是协议 v1 形态（dsh 插件直连、--protocol v1 复用）。
    if map.contains_key("v") && map.contains_key("result") {
        match tokenless_proto::parse(trimmed.as_bytes()) {
            Some(mut req) => {
                if req.host.is_empty() {
                    req.host = host_name.to_string();
                }
                return Ok(req);
            }
            // 版本不匹配：不许回落到宿主字段映射，否则未来版本会被错误压缩。
            None => return Err(VERSION_MISMATCH.to_string()),
        }
    }
    let mut req = Request {
        v: VERSION,
        host: host_name.to_string(),
        event: normalize_event(&pick_string(
            &map,
            &["hook_event_name", "hookEventName", "event"],
        )),
        session_id: pick_string(
            &map,
            &[
                "session_id",
                "sessionId",
                "sessionID",
                "conversation_id",
                "conversationId",
            ],
        ),
        tool: pick_string(&map, &["tool_name", "toolName", "tool"]),
        cwd: pick_string(
            &map,
            &["cwd", "working_directory", "workingDirectory"],
        ),
        ..Default::default()
    };
    if req.event.is_empty() {
        req.event = normalize_event(event);
    }
    if let Some(raw) = pick_raw(&map, &["tool_input", "toolInput", "input", "arguments", "args"]) {
        req.input = Some(raw.clone());
    }
    if let Some(raw) = pick_raw(
        &map,
        &[
            "tool_response",
            "toolResponse",
            "tool_result",
            "toolResult",
            "result",
            "output",
            "response",
        ],
    ) {
        let (text, exit) = extract_text(raw);
        req.result = ResultPayload {
            text,
            exit_code: exit,
            ..Default::default()
        };
    }
    Ok(req)
}

fn normalize_event(e: &str) -> String {
    let t = e.trim().to_lowercase();
    match t.as_str() {
        "" | "post-tool" | "posttooluse" | "post_tool_use" | "tool.execute.after"
        | "execute.after" | "post-execute" => "post-tool".to_string(),
        "pre-tool" | "pretooluse" | "pre_tool_use" | "tool.execute.before" | "execute.before"
        | "pre-execute" => "pre-tool".to_string(),
        _ => t,
    }
}

fn pick_string(map: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        if let Some(Value::String(s)) = map.get(*k) {
            if !s.is_empty() {
                return s.clone();
            }
        }
    }
    String::new()
}

fn pick_raw<'a>(map: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for k in keys {
        if let Some(v) = map.get(*k) {
            if !v.is_null() {
                return Some(v);
            }
        }
    }
    None
}

fn pick_exit(map: &serde_json::Map<String, Value>) -> Option<i32> {
    for k in [
        "exit_code",
        "exitCode",
        "return_code",
        "returnCode",
        "code",
        "status_code",
    ] {
        match map.get(k) {
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i as i32);
                }
                if let Some(f) = n.as_f64() {
                    return Some(f as i32);
                }
            }
            Some(Value::String(s)) => {
                if let Ok(i) = s.trim().parse::<i32>() {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// 从宿主返回结构里提取可读文本。
///
/// 覆盖：纯字符串、`{stdout,stderr}`、`{content:[{type:text,text}]}`、`{text/output/result}`。
fn extract_text(v: &Value) -> (String, Option<i32>) {
    match v {
        Value::Null => (String::new(), None),
        Value::Bool(_) => (String::new(), None),
        Value::String(s) => (s.clone(), None),
        Value::Number(n) => (n.to_string(), None),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                if let Value::String(s) = item {
                    if !s.is_empty() {
                        parts.push(s.clone());
                    }
                    continue;
                }
                let (s, _) = extract_text(item);
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            (parts.join("\n"), None)
        }
        Value::Object(map) => {
            let exit = pick_exit(map);
            let stdout = map.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
            let stderr = map.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
            if !stdout.is_empty() || !stderr.is_empty() {
                let mut out = stdout.to_string();
                if !stderr.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(stderr);
                }
                return (out, exit);
            }
            if let Some(content) = map.get("content") {
                let (s, _) = extract_text(content);
                if !s.is_empty() {
                    return (s, exit);
                }
            }
            for k in ["text", "output", "result", "body", "message", "data", "value"] {
                if let Some(inner) = map.get(k) {
                    let (s, e) = extract_text(inner);
                    if !s.is_empty() {
                        return (s, e.or(exit));
                    }
                }
            }
            // 未知结构：不把整个 JSON 当输出（可能包含图像/元数据），直接放行。
            (String::new(), exit)
        }
    }
}

/// 把替换结果写回宿主特定格式。
fn encode_host(host_name: &str, resp: &Response) -> Option<Vec<u8>> {
    match host_name {
        "claude-code" | "qoder" | "openclaw" => {
            let out = json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "updatedToolOutput": resp.output.clone().unwrap_or_default(),
                }
            });
            serde_json::to_vec(&out).ok()
        }
        _ => None,
    }
}

/// 把适配器输出写到 stdout/stderr。
pub fn write_result(r: HookResult) {
    use std::io::Write;
    if !r.stdout.is_empty() {
        let mut out = std::io::stdout();
        let _ = out.write_all(&r.stdout);
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
    if !r.stderr.is_empty() {
        eprintln!("{}", r.stderr);
    }
}

/// 供 selftest 使用：构造最小 Claude Code payload。
pub fn claude_payload(text: &str, tool: &str, command: &str) -> Vec<u8> {
    claude_payload_with_session(text, tool, command, "selftest")
}

/// 指定 session 的 payload（重跑检测按会话隔离，自测里每个宿主用不同 session）。
pub fn claude_payload_with_session(
    text: &str,
    tool: &str,
    command: &str,
    session: &str,
) -> Vec<u8> {
    let v = json!({
        "session_id": session,
        "hook_event_name": "PostToolUse",
        "cwd": "/repo",
        "tool_name": tool,
        "tool_input": {"command": command},
        "tool_response": {"stdout": text, "stderr": "", "interrupted": false}
    });
    serde_json::to_vec(&v).unwrap_or_default()
}

/// 判断该工具名是否是文件读取（供 CLI/doctor 展示）。
pub fn is_file_read_tool(tool: &str) -> bool {
    crate::classify::classify(tool, None, "").class == CLASS_FILE_READ
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn engine() -> Engine {
        let dir = std::env::temp_dir().join(format!(
            "tl-hook-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis()
        ));
        std::env::set_var("TOKENLESS_HOME", dir);
        let mut cfg = Config::default();
        cfg.policy.pass_through_under_tokens = 50;
        Engine::new(cfg)
    }

    #[test]
    fn claude_shape() {
        let eng = engine();
        let text: String = (0..300)
            .map(|i| format!("tests/test_mod.py::test_{i} PASSED\n"))
            .collect::<String>()
            + "1 failed, 299 passed in 2.0s\n";
        let payload = claude_payload(&text, "Bash", "pytest -q");
        let res = run(&eng, "claude-code", "post-tool", "host", &payload);
        let v: Value = serde_json::from_slice(&res.stdout).expect("输出必须是 JSON");
        let updated = v["hookSpecificOutput"]["updatedToolOutput"]
            .as_str()
            .unwrap_or("");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert!(updated.contains("[tokenless"));
    }

    #[test]
    fn codex_is_silent() {
        let eng = engine();
        let text: String = (0..300)
            .map(|i| format!("tests/test_mod.py::test_{i} PASSED\n"))
            .collect::<String>();
        let payload = claude_payload(&text, "Bash", "pytest -q");
        let res = run(&eng, "codex", "post-tool", "host", &payload);
        assert!(res.stdout.is_empty(), "Codex 不得输出替换结果");
    }

    #[test]
    fn bad_json_is_silent() {
        let eng = engine();
        let res = run(&eng, "claude-code", "post-tool", "host", b"{not json");
        assert!(res.stdout.is_empty());
        // 默认 fail_open：坏 payload 静默放行，不能把宿主日志刷满。
        assert!(res.stderr.is_empty());
    }

    #[test]
    fn bad_json_reports_when_fail_open_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "tl-hook-strict-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis()
        ));
        std::env::set_var("TOKENLESS_HOME", dir);
        let mut cfg = Config::default();
        cfg.fail_open.enabled = false;
        let eng = Engine::new(cfg);
        let res = run(&eng, "claude-code", "post-tool", "host", b"{not json");
        assert!(res.stdout.is_empty());
        assert!(!res.stderr.is_empty(), "关闭 fail_open 时要给出诊断");
    }
}
