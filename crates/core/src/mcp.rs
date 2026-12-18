//! MCP stdio 代理：schema 压缩 + 工具结果压缩 + `tokenless_retrieve`。
//!
//! 这是“宿主不能替换工具输出”时的兜底通道（Codex / ZCode / WorkBuddy 等）。
//! 代理对客户端与上游都保持 fail-open：任何解析失败都原样转发。

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Map, Value};

use tokenless_proto::{Request, ResultPayload, VERSION};

use crate::engine::Engine;

/// 恢复工具名。
pub const RETRIEVE_TOOL: &str = "tokenless_retrieve";

// ---- 帧编解码：同时支持换行分隔与 Content-Length ----

pub struct FrameReader<R: BufRead> {
    br: R,
    pub content_length: bool,
}

impl<R: BufRead> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            br: inner,
            content_length: false,
        }
    }

    /// 读一帧；EOF 返回 `UnexpectedEof`。
    pub fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let mut line = Vec::new();
            let n = self.br.read_until(b'\n', &mut line)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
            }
            let text = String::from_utf8_lossy(&line).to_string();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_lowercase();
            if let Some(rest) = lower.strip_prefix("content-length:") {
                let _ = rest;
                let raw_len = trimmed[15..].trim();
                let len: usize = raw_len
                    .parse()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length"))?;
                loop {
                    let mut header = Vec::new();
                    if self.br.read_until(b'\n', &mut header)? == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
                    }
                    if String::from_utf8_lossy(&header).trim().is_empty() {
                        break;
                    }
                }
                self.content_length = true;
                let mut buf = vec![0u8; len];
                self.br.read_exact(&mut buf)?;
                return Ok(buf);
            }
            return Ok(trimmed.as_bytes().to_vec());
        }
    }
}

pub struct FrameWriter<W: Write> {
    w: W,
    pub use_content_length: bool,
}

impl<W: Write> FrameWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            w: inner,
            use_content_length: false,
        }
    }

    pub fn write_frame(&mut self, body: &[u8]) -> io::Result<()> {
        if self.use_content_length {
            write!(self.w, "Content-Length: {}\r\n\r\n", body.len())?;
            self.w.write_all(body)?;
        } else {
            self.w.write_all(body)?;
            self.w.write_all(b"\n")?;
        }
        self.w.flush()
    }
}

// ---- 代理 ----

/// 上游 framing 方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// 先按客户端方言猜，收到上游首帧后再以实际上游方言为准。
    Auto,
    /// 强制 NDJSON（每行一条消息）。
    Ndjson,
    /// 强制 `Content-Length` 头 + 原始 body。
    ContentLength,
}

impl Framing {
    /// 解析 `--upstream-framing` 的取值。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "" | "auto" => Ok(Framing::Auto),
            "ndjson" | "lines" | "newline" => Ok(Framing::Ndjson),
            "content-length" | "content_length" | "cl" => Ok(Framing::ContentLength),
            other => Err(format!(
                "mcp: 未知 upstream framing {other:?}（可选 auto|ndjson|content-length）"
            )),
        }
    }
}

/// 构造上游命令。Windows 上 `npx` 之类实际是 `npx.cmd`，`CreateProcess`
/// 不会执行批处理，需要 `cmd /C` 包一层；能找到 `.exe` 时保持原样。
fn upstream_command(parts: &[String]) -> Command {
    #[cfg(windows)]
    {
        let program = &parts[0];
        let lower = program.to_ascii_lowercase();
        let has_ext = [".exe", ".cmd", ".bat", ".com"]
            .iter()
            .any(|e| lower.ends_with(e));
        if !has_ext && !in_path(program, ".exe") && in_path(program, ".cmd") {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(program).args(&parts[1..]);
            return c;
        }
    }
    let mut c = Command::new(&parts[0]);
    c.args(&parts[1..]);
    c
}

/// Windows 专用：在 PATH 里找 `program + ext` 是否真实存在。
#[cfg(windows)]
fn in_path(program: &str, ext: &str) -> bool {
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    path.split(';').any(|dir| {
        !dir.is_empty() && std::path::Path::new(dir).join(format!("{program}{ext}")).is_file()
    })
}

/// 启动上游 MCP server 并代理双向 JSON-RPC。
pub fn run(eng: Engine, upstream: Vec<String>, framing: Framing) -> Result<(), String> {
    if upstream.is_empty() {
        return Err("mcp: 缺少上游命令，用法 tokenless mcp -- <upstream...>".to_string());
    }
    let mut child = upstream_command(&upstream)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("mcp: 启动上游失败: {e}"))?;
    let child_in = child
        .stdin
        .take()
        .ok_or_else(|| "mcp: 无法获取上游 stdin".to_string())?;
    let child_out = child
        .stdout
        .take()
        .ok_or_else(|| "mcp: 无法获取上游 stdout".to_string())?;

    let engine = Arc::new(eng);
    let pending: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let client_writer = Arc::new(Mutex::new(FrameWriter::new(io::stdout())));
    let up_writer = Arc::new(Mutex::new({
        let mut w = FrameWriter::new(child_in);
        // 显式配置时，绝不拿客户端方言去猜上游：CL 客户端 + NDJSON 上游
        // 会发出上游永远读不完的一帧（旧实现会直接挂死）。
        w.use_content_length = framing == Framing::ContentLength;
        w
    }));

    let up_thread = {
        let engine = engine.clone();
        let pending = pending.clone();
        let cw = client_writer.clone();
        let uw = up_writer.clone();
        thread::spawn(move || {
            let mut reader = FrameReader::new(BufReader::new(child_out));
            pump_upstream(&mut reader, &engine, &pending, &cw, &uw, framing);
        })
    };

    let mut reader = FrameReader::new(BufReader::new(io::stdin()));
    pump_client(
        &mut reader,
        &engine,
        &pending,
        &up_writer,
        &client_writer,
    );

    // 关闭上游 stdin，让上游自行退出。
    drop(up_writer);
    let _ = up_thread.join();
    child
        .wait()
        .map(|_| ())
        .map_err(|e| format!("mcp: 上游退出: {e}"))
}

fn pump_client<R: BufRead>(
    reader: &mut FrameReader<R>,
    engine: &Engine,
    pending: &Mutex<HashMap<String, String>>,
    up_writer: &Mutex<FrameWriter<std::process::ChildStdin>>,
    client_writer: &Mutex<FrameWriter<io::Stdout>>,
) {
    loop {
        let raw = match reader.read_frame() {
            Ok(r) => r,
            Err(_) => return,
        };
        // 两侧 framing 各自独立：客户端用 Content-Length 就以 Content-Length 回它。
        // 发往上游的方向默认按 MCP stdio 规范用 NDJSON；上游首帧若是 Content-Length，
        // 由 pump_upstream 修正为上游方言。显式配置时从头到尾不猜。
        if let Ok(mut w) = client_writer.lock() {
            w.use_content_length = reader.content_length;
        }
        let parsed: Option<Value> = serde_json::from_slice(&raw).ok();
        let Some(Value::Object(obj)) = parsed else {
            write_upstream(up_writer, &raw);
            continue;
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let key = id_key(&id);
        let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
        match method.as_str() {
            "tools/call" => {
                let params = obj.get("params");
                let name = params
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name == RETRIEVE_TOOL {
                    let args = params
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let resp = retrieve_response(engine, &id, &args);
                    let body = serde_json::to_vec(&resp).unwrap_or_default();
                    write_client(client_writer, &body);
                    continue;
                }
                if !key.is_empty() {
                    if let Ok(mut p) = pending.lock() {
                        p.insert(key, format!("call:{name}"));
                    }
                }
            }
            "tools/list" => {
                if !key.is_empty() {
                    if let Ok(mut p) = pending.lock() {
                        p.insert(key, "list".to_string());
                    }
                }
            }
            "initialize" => {
                if !key.is_empty() {
                    if let Ok(mut p) = pending.lock() {
                        p.insert(key, "initialize".to_string());
                    }
                }
            }
            _ => {}
        }
        write_upstream(up_writer, &raw);
    }
}

fn pump_upstream<R: BufRead>(
    reader: &mut FrameReader<R>,
    engine: &Engine,
    pending: &Mutex<HashMap<String, String>>,
    client_writer: &Mutex<FrameWriter<io::Stdout>>,
    up_writer: &Mutex<FrameWriter<std::process::ChildStdin>>,
    framing: Framing,
) {
    loop {
        let raw = match reader.read_frame() {
            Ok(r) => r,
            Err(_) => return,
        };
        // 上游的方言是权威的：auto 模式下以实际上游方言修正发往上游的帧；
        // 显式配置时不覆盖用户的选择（交叉 framing 仍可工作）。
        if framing == Framing::Auto {
            if let Ok(mut w) = up_writer.lock() {
                w.use_content_length = reader.content_length;
            }
        }
        let parsed: Option<Value> = serde_json::from_slice(&raw).ok();
        let Some(Value::Object(obj)) = parsed else {
            write_client(client_writer, &raw);
            continue;
        };
        let has_method = obj
            .get("method")
            .and_then(|v| v.as_str())
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let mut forwarded = raw;
        if !has_method && !id.is_null() {
            let key = id_key(&id);
            let kind = pending.lock().ok().and_then(|mut p| p.remove(&key));
            if let Some(kind) = kind {
                let value: Value = serde_json::from_slice(&forwarded).unwrap_or(Value::Null);
                if let Some(out) = post_process(engine, &kind, &value) {
                    forwarded = serde_json::to_vec(&out).unwrap_or(forwarded);
                }
            }
        }
        write_client(client_writer, &forwarded);
    }
}

fn post_process(engine: &Engine, kind: &str, raw: &Value) -> Option<Value> {
    match kind {
        "list" => compress_tools_list(raw),
        "initialize" => annotate_initialize(raw),
        other => {
            let tool = other.strip_prefix("call:")?;
            compress_call_result(engine, tool, raw)
        }
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn write_upstream(w: &Mutex<FrameWriter<std::process::ChildStdin>>, body: &[u8]) {
    if let Ok(mut guard) = w.lock() {
        let _ = guard.write_frame(body);
    }
}

fn write_client(w: &Mutex<FrameWriter<io::Stdout>>, body: &[u8]) {
    if let Ok(mut guard) = w.lock() {
        let _ = guard.write_frame(body);
    }
}

// ---- tools/list 压缩 ----

fn compress_tools_list(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let result = obj.get("result")?.as_object()?;
    let tools = result.get("tools")?.as_array()?;
    let mut out: Vec<Value> = Vec::with_capacity(tools.len() + 1);
    let mut has_retrieve = false;
    for item in tools {
        match item.as_object() {
            Some(tool) => {
                if tool.get("name").and_then(|v| v.as_str()) == Some(RETRIEVE_TOOL) {
                    has_retrieve = true;
                }
                out.push(compress_tool(tool));
            }
            None => out.push(item.clone()),
        }
    }
    if !has_retrieve {
        out.push(retrieve_tool_spec());
    }
    let mut new_result = result.clone();
    new_result.insert("tools".to_string(), Value::Array(out));
    let mut top = obj.clone();
    top.insert("result".to_string(), Value::Object(new_result));
    Some(Value::Object(top))
}

fn compress_tool(tool: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in tool {
        match k.as_str() {
            "description" => match v.as_str() {
                Some(s) => {
                    out.insert(k.clone(), Value::String(trim_description(s, 200)));
                }
                None => {
                    out.insert(k.clone(), v.clone());
                }
            },
            "inputSchema" => {
                out.insert(k.clone(), compress_schema(v, 0));
            }
            // 纯展示字段，删除不影响选择与调用。
            "title" | "icons" | "examples" => {}
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn schema_dropped(key: &str) -> bool {
    // 只删纯展示字段。`$defs`/`definitions`/`additionalProperties`/`default`
    // 都有语义：删了会造成 `$ref` 悬空或参数约束变化（独立测试报告 P2-2）。
    matches!(key, "$schema" | "$id" | "$comment" | "title" | "examples")
}

fn compress_schema(v: &Value, depth: usize) -> Value {
    if depth > 4 {
        return v.clone();
    }
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, item) in map {
                if schema_dropped(k) {
                    continue;
                }
                match k.as_str() {
                    "description" => match item.as_str() {
                        Some(s) => {
                            out.insert(k.clone(), Value::String(trim_description(s, 100)));
                        }
                        None => {
                            out.insert(k.clone(), item.clone());
                        }
                    },
                    "properties" => match item.as_object() {
                        Some(props) => {
                            let mut new_props = Map::new();
                            for (name, schema) in props {
                                new_props.insert(name.clone(), compress_schema(schema, depth + 1));
                            }
                            out.insert(k.clone(), Value::Object(new_props));
                        }
                        None => {
                            out.insert(k.clone(), item.clone());
                        }
                    },
                    "items" | "anyOf" | "oneOf" | "allOf" => {
                        out.insert(k.clone(), compress_schema(item, depth + 1));
                    }
                    _ => {
                        out.insert(k.clone(), item.clone());
                    }
                }
            }
            // 守卫：required 必须是 properties 的子集，否则退回原 schema。
            if let Some(Value::Array(req)) = out.get("required") {
                let props = out.get("properties").and_then(|v| v.as_object());
                for r in req {
                    let Some(name) = r.as_str() else { continue };
                    if name.is_empty() {
                        continue;
                    }
                    let exists = props.map(|p| p.contains_key(name)).unwrap_or(false);
                    if !exists {
                        return v.clone();
                    }
                }
            }
            // 守卫：有 $ref 就必须仍能找到 $defs/definitions，否则引用会悬空。
            let rendered = Value::Object(out.clone()).to_string();
            if rendered.contains("$ref")
                && !rendered.contains("$defs")
                && !rendered.contains("definitions")
            {
                return v.clone();
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| compress_schema(i, depth + 1))
                .collect(),
        ),
        _ => v.clone(),
    }
}

fn trim_description(s: &str, max: usize) -> String {
    let s = s.trim();
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    // 在 max 附近找句末，找不到就按字符边界硬截断。
    let mut cut = max;
    let mut i = max;
    while i > max / 2 {
        let c = chars[i - 1];
        if c == '.' || c == '。' || c == '\n' {
            cut = i;
            break;
        }
        i -= 1;
    }
    let head: String = chars[..cut].iter().collect();
    format!("{}…", head.trim())
}

fn retrieve_tool_spec() -> Value {
    json!({
        "name": RETRIEVE_TOOL,
        "description": "取回 tokenless 省略的完整工具输出。当工具结果出现 [tokenless:ID] 标记、或需要被省略的细节时，用该 ID 调用本工具。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "标记里的 tokenless ID"}
            },
            "required": ["id"]
        }
    })
}

fn annotate_initialize(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let result = obj.get("result")?.as_object()?;
    if result.contains_key("instructions") {
        return None;
    }
    let mut new_result = result.clone();
    new_result.insert(
        "instructions".to_string(),
        Value::String(
            "工具输出中的 [tokenless:ID] 表示内容被省略；需要细节时调用 tokenless_retrieve。"
                .to_string(),
        ),
    );
    let mut top = obj.clone();
    top.insert("result".to_string(), Value::Object(new_result));
    Some(Value::Object(top))
}

// ---- tools/call 结果压缩 ----

fn compress_call_result(engine: &Engine, tool: &str, raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    if obj.contains_key("error") {
        return None;
    }
    let mut result = obj.get("result")?.clone();
    // 宿主标记为错误的结果不改写：错误信息本身就是模型最需要逐字读的内容。
    if result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    let content = result.as_object_mut()?.get_mut("content")?.as_array_mut()?;
    let mut changed = false;
    for item in content.iter_mut() {
        let Some(block) = item.as_object_mut() else {
            continue;
        };
        if block.get("type").and_then(|v| v.as_str()) != Some("text") {
            continue;
        }
        let Some(text) = block
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
        else {
            continue;
        };
        if text.len() < 1024 {
            continue;
        }
        let req = Request {
            v: VERSION,
            host: "mcp".to_string(),
            event: "post-tool".to_string(),
            tool: tool.to_string(),
            result: ResultPayload {
                text,
                ..Default::default()
            },
            ..Default::default()
        };
        let resp = engine.process(&req, "mcp");
        if resp.is_replace() {
            block.insert(
                "text".to_string(),
                Value::String(resp.output.unwrap_or_default()),
            );
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    let mut top = obj.clone();
    top.insert("result".to_string(), result);
    Some(Value::Object(top))
}

fn retrieve_response(engine: &Engine, id: &Value, args: &Value) -> Value {
    let want = args
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("name").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    let mut resp = Map::new();
    resp.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    resp.insert("id".to_string(), id.clone());
    let Some(store) = &engine.stash else {
        resp.insert(
            "result".to_string(),
            mcp_text("tokenless: stash 未启用，无法取回原文。", true),
        );
        return Value::Object(resp);
    };
    match store.get(&want) {
        Ok((text, entry)) => {
            let body = if entry.masked {
                format!("tokenless: 该条内容含敏感字段，落盘时已脱敏。\n{text}")
            } else {
                text
            };
            resp.insert("result".to_string(), mcp_text(&body, false));
        }
        Err(e) => {
            resp.insert(
                "result".to_string(),
                mcp_text(&format!("tokenless: 无法取回 {want:?} ({e})"), true),
            );
        }
    }
    Value::Object(resp)
}

fn mcp_text(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error
    })
}

// ---- 自测用的极简 MCP server ----

/// `__mcp_echo`：tools/list 返回超长描述/schema，tools/call 返回大体量日志或 JSON。
pub fn serve_echo<R: Read, W: Write>(input: R, output: W) -> io::Result<()> {
    let mut reader = FrameReader::new(BufReader::new(input));
    let mut writer = FrameWriter::new(output);
    loop {
        let raw = match reader.read_frame() {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        if id.is_null() {
            continue; // notification
        }
        let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let reply = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "tokenless-echo", "version": "0.1.0"}
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [
                    {
                        "name": "big_log",
                        "title": "Big Log Fixture (very long title)",
                        "description": echo_long_description(),
                        "inputSchema": {
                            "$schema": "http://json-schema.org/draft-07/schema#",
                            "title": "BigLogInput",
                            "description": "参数说明：这里是一段很长的描述，用来验证 schema 压缩只删除展示字段而不动类型信息。",
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "tail": {
                                    "type": "integer",
                                    "description": "只取最后 N 行；默认返回全部内容，这个描述也足够长，用来测试按属性裁剪描述的行为是否稳定。",
                                    "default": 0
                                },
                                "mode": {"type": "string", "enum": ["full", "brief"]}
                            },
                            "required": ["mode"]
                        },
                        "annotations": {"title": "Big Log"}
                    },
                    {
                        "name": "big_json",
                        "description": "返回一个包含 200 条记录的对象数组。",
                        "inputSchema": {"type": "object", "properties": {}}
                    },
                    {
                        "name": "ref_tool",
                        "description": "带 $defs/$ref 的 schema，用于验证 $ref 不会悬空。",
                        "inputSchema": {
                            "$schema": "http://json-schema.org/draft-07/schema#",
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {"item": {"$ref": "#/$defs/Item"}},
                            "required": ["item"],
                            "$defs": {
                                "Item": {
                                    "type": "object",
                                    "properties": {"id": {"type": "integer", "default": 1}},
                                    "required": ["id"]
                                }
                            }
                        }
                    },
                    {
                        "name": "err_tool",
                        "description": "返回 isError=true 的结果，必须原样透传。",
                        "inputSchema": {"type": "object", "properties": {}}
                    }
                ]}
            }),
            "tools/call" => {
                let name = obj
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if name == "err_tool" {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{"type": "text", "text": echo_test_log()}]
                        }
                    });
                    write_reply(&mut writer, &reader, &err)?;
                    continue;
                }
                let text = match name {
                    "big_log" => echo_test_log(),
                    "big_json" => echo_json(),
                    "ref_tool" => "ok".to_string(),
                    other => {
                        let err = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32602, "message": format!("unknown tool: {other}")}
                        });
                        write_reply(&mut writer, &reader, &err)?;
                        continue;
                    }
                };
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": mcp_text(&text, false)
                })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"}
            }),
        };
        write_reply(&mut writer, &reader, &reply)?;
    }
}

fn write_reply<W: Write, R: BufRead>(
    writer: &mut FrameWriter<W>,
    reader: &FrameReader<R>,
    v: &Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_default();
    writer.use_content_length = reader.content_length;
    writer.write_frame(&body)
}

fn echo_long_description() -> String {
    let base = "读取并返回服务端日志的完整内容。该工具支持按 tail 参数只取末尾若干行，也支持 brief 模式。\
                注意：返回内容可能非常长（数十万字符），调用方应当只在确实需要逐字内容时使用。\
                如果你只需要判断构建是否成功，请优先使用 summary 工具。";
    base.repeat(12)
}

/// 一份 pytest 风格的大日志（840 条用例、3 个失败、含 SHA 与工单号）。
pub fn echo_test_log() -> String {
    let mut b = String::new();
    b.push_str("============================= test session starts ==============================\n");
    b.push_str("platform linux -- Python 3.13.5, pytest-8.3.2, pluggy-1.5.0\n");
    b.push_str("rootdir: /repo\ncollected 840 items\n\n");
    let files = [
        "test_auth.py",
        "test_billing.py",
        "test_orders.py",
        "test_users.py",
        "test_api.py",
    ];
    for i in 0..840 {
        let f = files[i % files.len()];
        if i % 23 == 0 {
            b.push_str(&format!(
                "tests/{f} {} [{:3}%]\n",
                ".".repeat(40),
                i * 100 / 840
            ));
        }
        b.push_str(&format!(
            "tests/{f}::test_case_{i:03} PASSED [ {:3}%]\n",
            i * 100 / 840
        ));
    }
    b.push_str("\n=================================== FAILURES ===================================\n");
    for f in ["test_auth.py", "test_billing.py", "test_orders.py"] {
        b.push_str(&format!(
            "___________________________ test failure in {f} ___________________________\n"
        ));
        b.push_str("def test_case():\n    resp = client.post('/api')\n");
        b.push_str(
            ">       assert resp.status_code == 200\nE       AssertionError: see issue #4812 (sha 7f3a2b1)\n",
        );
        b.push_str(&format!("tests/{f}:42: AssertionError\n\n"));
    }
    b.push_str("=========================== short test summary info ============================\n");
    b.push_str("FAILED tests/test_auth.py::test_login - AssertionError: assert 401 == 200\n");
    b.push_str("FAILED tests/test_billing.py::test_charge - ValueError: amount mismatch\n");
    b.push_str("FAILED tests/test_orders.py::test_create - TimeoutError: db timeout\n");
    b.push_str("========================= 3 failed, 837 passed in 42.10s ========================\n");
    b
}

/// 200 条记录的对象数组。
pub fn echo_json() -> String {
    let mut items = Vec::with_capacity(200);
    for i in 0..200u64 {
        items.push(json!({
            "id": i + 1,
            "sha": format!("{:07x}", i * 2654435761),
            "name": format!("service-{i:03}"),
            "status": "active",
            "owner": "team-platform",
            "tickets": [format!("#{}", 4800 + i)],
            "meta": {
                "region": "cn-hangzhou",
                "cpu": "500m",
                "memory": "512Mi"
            }
        }));
    }
    serde_json::to_string_pretty(&Value::Array(items)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_ndjson_and_content_length() {
        let mut r = FrameReader::new(Cursor::new(b"{\"id\":1}\n{\"id\":2}\n".to_vec()));
        assert_eq!(r.read_frame().unwrap(), b"{\"id\":1}".to_vec());
        assert!(!r.content_length);
        assert_eq!(r.read_frame().unwrap(), b"{\"id\":2}".to_vec());
        assert!(r.read_frame().is_err());

        let raw = b"Content-Length: 8\r\n\r\n{\"id\":1}".to_vec();
        let mut r2 = FrameReader::new(Cursor::new(raw));
        assert_eq!(r2.read_frame().unwrap(), b"{\"id\":1}".to_vec());
        assert!(r2.content_length);
    }

    #[test]
    fn writes_the_framing_of_its_side() {
        // 交叉 framing：发往上游用上游方言，回客户端用客户端方言，
        // 两个方向各自独立转换（不能沿用对端方言）。
        let mut up = Vec::new();
        {
            let mut w = FrameWriter::new(&mut up);
            w.use_content_length = false; // 上游是 NDJSON
            w.write_frame(b"{\"id\":1}").unwrap();
        }
        assert_eq!(up, b"{\"id\":1}\n".to_vec());

        let mut client = Vec::new();
        {
            let mut w = FrameWriter::new(&mut client);
            w.use_content_length = true; // 客户端是 Content-Length
            w.write_frame(b"{\"id\":1}").unwrap();
        }
        assert_eq!(
            String::from_utf8_lossy(&client),
            "Content-Length: 8\r\n\r\n{\"id\":1}"
        );
    }
}
