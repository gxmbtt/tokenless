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
    // 超大 payload 走定向解析：20MB 输出建成 `Value` 要 100ms 以上，而宿主
    // 只有 50ms 预算（读取 + 解析）。定向解析只反转义需要的那一段字符串。
    if stdin.len() > FAST_PARSE_BYTES {
        return parse_request_fast(host_name, event, stdin);
    }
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

/// 超过这个体积就不再整段建 `Value`：定向解析（见 `parse_request_fast`）。
const FAST_PARSE_BYTES: usize = 512 * 1024;

/// 超大 payload 的定向解析。
///
/// 只做两件事：从头部取小字段（event/session/tool/command/exit_code），
/// 从 `stdout` / `tool_response` / `result` 等键上取工具输出并反转义。
/// 任何一步对不上就返回 `Err`，由上层静默放行（fail-open），绝不猜。
fn parse_request_fast(host_name: &str, event: &str, stdin: &[u8]) -> Result<Request, String> {
    let s = std::str::from_utf8(stdin).map_err(|_| "payload 不是 UTF-8".to_string())?;
    let head = &s[..char_boundary_at(s, 16 * 1024)];
    // 未知协议版本必须始终放行：快速解析不允许把 `v` 写死成 1 后继续压缩。
    // 版本字段可能在几 MB 的输出之后，所以这里按顶层键顺序扫描（跳过字符串值）。
    if let Some(v) = top_level_version(s) {
        if v != 1 {
            return Err(VERSION_MISMATCH.to_string());
        }
    }
    let mut req = Request {
        v: VERSION,
        host: host_name.to_string(),
        event: normalize_event(
            &head_string_field(head, &["hook_event_name", "hookEventName", "event"])
                .unwrap_or_default(),
        ),
        session_id: head_string_field(
            head,
            &["session_id", "sessionId", "sessionID", "conversation_id"],
        )
        .unwrap_or_default(),
        tool: head_string_field(head, &["tool_name", "toolName", "tool"]).unwrap_or_default(),
        ..Default::default()
    };
    if req.event.is_empty() {
        req.event = normalize_event(event);
    }
    if let Some(cmd) = head_string_field(head, &["command"]) {
        req.input = Some(json!({ "command": cmd }));
    }
    let exit = head_number_field(head, &["exit_code", "exitCode", "return_code", "returnCode"]);

    // 工具输出：先找字符串形态的 stdout/stderr（对象形态也能命中），
    // 再找直接把整段输出放在字符串里的键。
    let mut raws: Vec<&str> = Vec::with_capacity(2);
    if let Some(raw) = find_string_slice(s, "stdout") {
        raws.push(raw);
        if let Some(raw) = find_string_slice(s, "stderr") {
            if !raw.is_empty() {
                raws.push(raw);
            }
        }
    } else {
        for key in [
            "tool_response",
            "toolResponse",
            "tool_result",
            "toolResult",
            "result",
            "output",
            "response",
            "text",
        ] {
            if let Some(raw) = find_string_slice(s, key) {
                raws.push(raw);
                break;
            }
        }
    }
    if raws.is_empty() || raws.iter().all(|r| r.is_empty()) {
        return Err("超大 payload 未找到可压缩的工具输出".to_string());
    }
    // 真实字节数按反转义后的内容算：否则 `bytes_total` 会把转义开销也算进去。
    let real_bytes: usize = raws.iter().map(|r| unescaped_len(r)).sum();

    let mut text = String::with_capacity(real_bytes.min(FAST_FULL_BYTES));
    let mut cut = false;
    if real_bytes <= FAST_FULL_BYTES {
        // 能完整放下：保留完整原文，stash/retrieve 才会逐字一致。
        for raw in &raws {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            push_unescaped(&mut text, raw);
        }
    } else {
        // 超过快速解析上限：只留头尾，并明确标记“中段已丢”，不允许声称可恢复。
        for raw in &raws {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            cut |= take_output(&mut text, raw);
        }
    }
    if text.is_empty() {
        return Err("超大 payload 未找到可压缩的工具输出".to_string());
    }
    // 真实字节：完整保留时就是最终文本长度（含 stdout/stderr 之间的换行）；
    // 被裁剪时用反转义后的总长度，别把 JSON 转义开销算进去。
    let bytes_total = if cut { real_bytes } else { text.len() };
    req.result = ResultPayload {
        text,
        exit_code: exit,
        truncated: cut,
        input_bytes: Some(bytes_total),
        payload_truncated: cut,
        ..Default::default()
    };
    Ok(req)
}

/// 快速解析的上限：超过后无法保留完整原文（默认 stash 上限也是 4MB）。
const FAST_FULL_BYTES: usize = 4 << 20;

/// 顶层 `"v"` 字段（协议版本）。只认深度 1，避免把正文里的同名键当版本。
///
/// 版本字段可能排在巨大的输出字符串之后，所以这里做一次顶层结构扫描：
/// 键用 `string_end` 取，值按类型跳过（字符串同样只找结束引号）。
fn top_level_version(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    let mut i = 0usize;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= b.len() || b[i] != b'{' {
        return None;
    }
    i += 1;
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
            i += 1;
        }
        if i >= b.len() || b[i] == b'}' {
            return None;
        }
        if b[i] != b'"' {
            return None;
        }
        let key_end = string_end(&s[i..])? + i;
        let key = &s[i + 1..key_end];
        i = key_end + 1;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b':' {
            return None;
        }
        i += 1;
        if key == "v" {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'-') {
                i += 1;
            }
            // 版本存在但不是数字：按“未知版本”处理，宁可 pass。
            return match s[start..i].parse::<u32>() {
                Ok(v) => Some(v),
                Err(_) => Some(u32::MAX),
            };
        }
        i = skip_json_value(s, i)?;
    }
}

/// 跳过一个 JSON 值，返回其后的偏移。字符串与嵌套容器都要能跳过。
fn skip_json_value(s: &str, mut i: usize) -> Option<usize> {
    let b = s.as_bytes();
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'"' => Some(i + string_end(&s[i..])? + 1),
        b'{' | b'[' => {
            let mut depth = 0i32;
            while i < b.len() {
                match b[i] {
                    b'"' => {
                        i += string_end(&s[i..])? + 1;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        }
        _ => {
            let start = i;
            while i < b.len() && b[i] != b',' && b[i] != b'}' && b[i] != b']' {
                i += 1;
            }
            if i == start {
                None
            } else {
                Some(i)
            }
        }
    }
}

/// 反转义后的字节数：只做长度计算，不分配整段字符串。
fn unescaped_len(raw: &str) -> usize {
    let b = raw.as_bytes();
    let mut out = b.len();
    let mut i = 0usize;
    while i < b.len() {
        let Some(k) = memchr::memchr(b'\\', &b[i..]) else {
            break;
        };
        let bs = i + k;
        if bs + 1 >= b.len() {
            out -= 1;
            break;
        }
        if b[bs + 1] == b'u' {
            let code = u32::from_str_radix(raw.get(bs + 2..bs + 6).unwrap_or(""), 16)
                .unwrap_or(0xfffd);
            let mut consumed = 6usize;
            let mut ch = char::from_u32(code).unwrap_or('\u{fffd}');
            if (0xd800..0xdc00).contains(&code) && raw.get(bs + 6..bs + 8) == Some("\\u") {
                let low = u32::from_str_radix(raw.get(bs + 8..bs + 12).unwrap_or(""), 16)
                    .unwrap_or(0xfffd);
                if (0xdc00..0xe000).contains(&low) {
                    let full = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    ch = char::from_u32(full).unwrap_or('\u{fffd}');
                    consumed = 12;
                }
            }
            out -= consumed - ch.len_utf8();
            i = bs + consumed;
        } else {
            // `\X`（2 字节）解码为 1 字节。
            out -= 1;
            i = bs + 2;
        }
    }
    out
}

/// 头尾各保留多少（引擎的硬闸门是 1MB，这里留一半给事实索引）。
const FAST_TEXT_CAP: usize = 480 * 1024;

/// 把工具输出写进 `text`；超过上限时只保留头尾并插入可见的截断提示。
///
/// 几十 MB 的输出照原样反转义没有任何收益（引擎随后就会截断到 1MB），
/// 反而要多花几十毫秒、多占几十 MB 内存。返回是否发生了截断。
fn take_output(text: &mut String, raw: &str) -> bool {
    if raw.len() <= FAST_TEXT_CAP + 4096 {
        push_unescaped(text, raw);
        return false;
    }
    let head = &raw[..safe_cut(raw, FAST_TEXT_CAP, true)];
    let tail = &raw[safe_cut(raw, FAST_TEXT_CAP, false)..];
    push_unescaped(text, head);
    text.push_str("\n… [tokenless] input truncated: middle of the tool output omitted …\n");
    push_unescaped(text, tail);
    true
}

/// 找一个不会切断转义序列的切点。`prefix` 为真时从前往后切，否则从后往前。
fn safe_cut(raw: &str, cap: usize, prefix: bool) -> usize {
    if raw.len() <= cap {
        return if prefix { raw.len() } else { 0 };
    }
    let base = if prefix { cap } else { raw.len() - cap };
    let span = if prefix { -1isize } else { 1isize };
    let mut cut = base;
    // 最多回退/前进 8 个字节找一个“转义边界干净”的位置。
    for _ in 0..8 {
        if cut >= raw.len() {
            return raw.len();
        }
        while cut > 0 && !raw.is_char_boundary(cut) {
            cut = (cut as isize + span) as usize;
        }
        if escape_clean(raw, cut) {
            return cut;
        }
        cut = (cut as isize + span) as usize;
    }
    base
}

/// `cut` 处是否不在任何转义序列内部。
fn escape_clean(raw: &str, cut: usize) -> bool {
    let b = raw.as_bytes();
    if cut == 0 || cut >= b.len() {
        return true;
    }
    // 前面连续反斜杠的个数必须是偶数（否则是半个 `\\`）。
    let mut j = cut;
    while j > 0 && b[j - 1] == b'\\' {
        j -= 1;
    }
    if (cut - j) % 2 == 1 {
        return false;
    }
    // 不能切在 `\uXXXX` 中间。
    let mut k = cut.saturating_sub(6);
    while k < cut {
        if b[k] == b'\\' && k + 1 < b.len() && b[k + 1] == b'u' {
            if k + 6 > cut {
                return false;
            }
            k += 6;
            continue;
        }
        k += 1;
    }
    true
}

/// 头部小字段：`"key": "value"`。
fn head_string_field(head: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        let needle = format!("\"{key}\"");
        let Some(pos) = head.find(&needle) else {
            continue;
        };
        let rest = &head[pos + needle.len()..];
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start();
        if !rest.starts_with('"') {
            continue;
        }
        if let Some(end) = string_end(rest) {
            return Some(unescape_json(&rest[1..end]));
        }
    }
    None
}

/// 头部小字段：`"key": 123`。
fn head_number_field(head: &str, keys: &[&str]) -> Option<i32> {
    for key in keys {
        let needle = format!("\"{key}\"");
        let Some(pos) = head.find(&needle) else {
            continue;
        };
        let rest = head[pos + needle.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(v) = digits.parse::<i32>() {
            return Some(v);
        }
    }
    None
}

/// 找到 `"key": "..."` 里的字符串值（原始转义切片），并做轻量结构校验：
/// 键必须出现在对象里（深度 1~3），不能是某个字符串字面量内部。
///
/// 返回切片而不是 String：几十 MB 的工具输出不该先复制一遍再拼进去。
fn find_string_slice<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    // 键一定出现在头部（真正的“大值”是工具输出本身），只在头 256KB 内找：
    // 否则每个候选键都要扫一遍几十 MB 的 payload。定位用窗口，取值用完整串。
    let window = &s[..char_boundary_at(s, 256 * 1024)];
    let needle = format!("\"{key}\"");
    let mut from = 0usize;
    // 同一个键最多试 3 次，仍不合法就放弃（交给上层 fail-open）。
    for _ in 0..3 {
        let pos = window[from..].find(&needle)? + from;
        from = pos + needle.len();
        let Some(depth) = depth_at(window, pos) else {
            continue;
        };
        if !(1..=3).contains(&depth) {
            continue;
        }
        let rest = s[from..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start();
        if !rest.starts_with('"') {
            continue;
        }
        let end = string_end(rest)?;
        return Some(&rest[1..end]);
    }
    None
}

/// 把原始（可能含转义）的 JSON 字符串追加到 `out`。
fn push_unescaped(out: &mut String, raw: &str) {
    if raw.as_bytes().contains(&b'\\') {
        out.push_str(&unescape_json(raw));
    } else {
        out.push_str(raw);
    }
}

/// 不超过 `n` 的最近 UTF-8 边界。
fn char_boundary_at(s: &str, n: usize) -> usize {
    if s.len() <= n {
        return s.len();
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// 计算 `pos` 处的 JSON 嵌套深度；`pos` 落在字符串内部时返回 `None`。
fn depth_at(s: &str, pos: usize) -> Option<i32> {
    let b = s.as_bytes();
    if pos > 64 * 1024 {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut i = 0usize;
    while i < pos {
        let c = b[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    if in_str {
        None
    } else {
        Some(depth)
    }
}

/// 返回字符串字面量（以 `"` 开头）结束引号的下标。
///
/// 只判断“引号前是否是未被转义的反斜杠”（数一数连续反斜杠的奇偶），
/// 这样整段只需要一遍 SIMD 搜索，而不是每个转义都跳一次：20MB 的 JSON 字符串
/// 有约 35 万个 `\n`，逐转义跳会退化成几毫秒到几十毫秒。
fn string_end(s: &str) -> Option<usize> {
    if !s.starts_with('"') {
        return None;
    }
    let b = s.as_bytes();
    let mut from = 1usize;
    loop {
        let k = memchr::memchr(b'"', &b[from..])?;
        let q = from + k;
        // 数一下引号前面连续的反斜杠：奇数说明这个引号被转义了。
        let mut j = q;
        while j > 0 && b[j - 1] == b'\\' {
            j -= 1;
        }
        if (q - j) % 2 == 0 {
            return Some(q);
        }
        from = q + 1;
    }
}

/// JSON 字符串反转义（`\n`、`\"`、`\uXXXX` 与代理对）。
///
/// 用 `find('\\')` 跳着走（memchr），不逐字节循环：20MB 的 stdout 里
/// 约 35 万个 `\n`，逐字节扫描要 30ms+。
fn unescape_json(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < b.len() {
        let Some(k) = memchr::memchr(b'\\', &b[i..]) else {
            out.push_str(&raw[i..]);
            break;
        };
        let bs = i + k;
        out.push_str(&raw[i..bs]);
        i = bs + 1;
        if i >= b.len() {
            break;
        }
        let c = raw[i..].chars().next().unwrap_or('\u{0}');
        i += c.len_utf8();
        match c {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'u' => {
                let mut code =
                    u32::from_str_radix(raw.get(i..i + 4).unwrap_or(""), 16).unwrap_or(0xfffd);
                i += 4;
                // 代理对
                if (0xd800..0xdc00).contains(&code) && raw.get(i..i + 2) == Some("\\u") {
                    let low = u32::from_str_radix(raw.get(i + 2..i + 6).unwrap_or(""), 16)
                        .unwrap_or(0xfffd);
                    if (0xdc00..0xe000).contains(&low) {
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                        i += 6;
                    }
                }
                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            }
            other => out.push(other),
        }
    }
    out
}

fn normalize_event(e: &str) -> String {    let t = e.trim().to_lowercase();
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
