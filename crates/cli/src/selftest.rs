//! “开箱即验”的端到端自测：真实跑一遍内核、宿主适配、MCP 代理与安装器。
//!
//! 不依赖 cargo test，二进制拷到任何机器上都能执行：`tokenless selftest`。

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Serialize;

use tokenless_core::compress::compress;
use tokenless_core::config::Config;
use tokenless_core::engine::Engine;
use tokenless_core::hook;
use tokenless_core::tokens;
use tokenless_core::types::*;
use tokenless_proto::{Request, ResultPayload, ACTION_PASS, ACTION_REPLACE, VERSION};

use crate::assets;
use crate::install::{self, Options as InstallOptions};

/// 单项自测结果。
#[derive(Debug, Clone, Serialize)]
pub struct Case {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// 单个样本的压缩结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Saving {
    pub fixture: String,
    pub class: String,
    pub action: String,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub saved_pct: f64,
}

/// 自测总报告。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub cases: Vec<Case>,
    pub passed: usize,
    pub failed: usize,
    pub savings: Vec<Saving>,
    pub latency_p50_ms: f64,
    pub latency_p99_ms: f64,
    pub perf_input_bytes: usize,
    pub duration_ms: f64,
}

impl Report {
    fn add(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.cases.push(Case {
            name: name.to_string(),
            ok,
            detail: detail.into(),
        });
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
        }
    }
}

/// 需要达到节省门槛的类别（白名单 L2）。
fn saving_class(class: &str) -> bool {
    matches!(
        class,
        CLASS_TEST | CLASS_BUILD | CLASS_SEARCH_LIST | CLASS_JSON | CLASS_CSV | CLASS_GIT_DIFF
            | CLASS_LOG
    )
}

/// 执行全部自测。`exe` 是 tokenless 自身可执行文件路径（MCP 子进程用）。
pub fn run(exe: &str) -> Report {
    let start = Instant::now();
    let mut rep = Report::default();
    let tmp = std::env::temp_dir().join(format!(
        "tokenless-selftest-{}-{}",
        std::process::id(),
        tokenless_core::timeutil::now_millis()
    ));
    if let Err(e) = fs::create_dir_all(&tmp) {
        rep.add("tempdir", false, e.to_string());
        return rep;
    }
    let old_home = std::env::var("TOKENLESS_HOME").ok();
    let old_cfg = std::env::var("TOKENLESS_CONFIG").ok();
    std::env::set_var("TOKENLESS_HOME", &tmp);
    std::env::set_var("TOKENLESS_CONFIG", tmp.join("config.toml"));

    let cfg = Config::default();
    let eng = Engine::new(cfg.clone());

    rep.add(
        "fixtures",
        true,
        format!("加载 {} 个黄金样本", assets::FIXTURES.len()),
    );
    run_fixtures(&mut rep, &cfg);
    run_edge_cases(&mut rep, &eng);
    run_visible_fact_case(&mut rep, &eng);
    run_fast_parse_case(&mut rep, &cfg);
    run_host_shapes(&mut rep, &cfg);
    run_mcp_case(&mut rep, exe);
    run_cli_retrieve_case(&mut rep, exe);
    run_install_case(&mut rep, &tmp);
    run_perf_case(&mut rep);

    match old_home {
        Some(v) => std::env::set_var("TOKENLESS_HOME", v),
        None => std::env::remove_var("TOKENLESS_HOME"),
    }
    match old_cfg {
        Some(v) => std::env::set_var("TOKENLESS_CONFIG", v),
        None => std::env::remove_var("TOKENLESS_CONFIG"),
    }
    let _ = fs::remove_dir_all(&tmp);
    rep.duration_ms = start.elapsed().as_micros() as f64 / 1000.0;
    rep
}

fn run_fixtures(rep: &mut Report, cfg: &Config) {
    let eng = Engine::new(cfg.clone());
    let mut class_ok = 0usize;
    let total = assets::FIXTURES.len();
    for fx in assets::FIXTURES {
        let cls = tokenless_core::classify::classify("Bash", None, fx.text);
        if cls.class == fx.class {
            class_ok += 1;
        } else {
            rep.add(
                &format!("classify:{}", fx.name),
                false,
                format!("期望 {}，得到 {}", fx.class, cls.class),
            );
        }
        let req = Request {
            v: VERSION,
            host: "selftest".to_string(),
            event: "post-tool".to_string(),
            tool: "Bash".to_string(),
            session_id: format!("fixture-{}", fx.name),
            result: ResultPayload {
                text: fx.text.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let resp = eng.process(&req, "hook");
        if resp.action == ACTION_REPLACE {
            let out = resp.output.clone().unwrap_or_default();
            let meta = resp.meta.clone().unwrap_or_default();
            // JSON 用 `_tokenless_retrieve` 注入正文（保证整段仍是合法 JSON），
            // 其它类别用 `[tokenless:ID]` 标记行；两者都算恢复入口。
            if !(out.contains("[tokenless") || out.contains("_tokenless")) {
                rep.add(&format!("marker:{}", fx.name), false, "替换结果缺少恢复标记");
            }
            if fx.class == CLASS_JSON && serde_json::from_str::<serde_json::Value>(&out).is_err() {
                rep.add(
                    &format!("json_valid:{}", fx.name),
                    false,
                    "JSON 替换结果必须是可直接解析的合法 JSON",
                );
            }
            rep.savings.push(Saving {
                fixture: fx.name.to_string(),
                class: fx.class.to_string(),
                action: resp.action.clone(),
                tokens_before: meta.tokens_before,
                tokens_after: meta.tokens_after,
                saved_pct: meta.saved_pct,
            });
            if saving_class(fx.class) && meta.saved_pct < 25.0 {
                rep.add(
                    &format!("saving:{}", fx.name),
                    false,
                    format!("节省仅 {:.1}%，低于 25%", meta.saved_pct),
                );
            }
        } else {
            rep.savings.push(Saving {
                fixture: fx.name.to_string(),
                class: fx.class.to_string(),
                action: ACTION_PASS.to_string(),
                ..Default::default()
            });
            if saving_class(fx.class) {
                rep.add(
                    &format!("saving:{}", fx.name),
                    false,
                    "该类别应产生替换，实际 pass",
                );
            }
        }
    }
    rep.add(
        "classify",
        class_ok == total,
        format!("{class_ok}/{total} 样本分类正确"),
    );
}

fn run_edge_cases(rep: &mut Report, eng: &Engine) {
    // 1) 小输出必须放行（净收益门控）。
    let small = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        session_id: "small".to_string(),
        result: ResultPayload {
            text: "ok\n".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    rep.add(
        "gate:small",
        eng.process(&small, "hook").action == ACTION_PASS,
        "十几 token 的输出应 pass",
    );

    // 2) 错误行必须保留（埋在噪音里）+ 二次压缩放行。
    let mut log = String::from("2026-12-17T10:00:00Z INFO starting build\n");
    for i in 0..400 {
        log.push_str(&format!(
            "2026-12-17T10:00:{:02}Z INFO processing step {i} ok\n",
            i % 60
        ));
    }
    log.push_str("2026-12-17T10:01:00Z ERROR failed to connect to db-primary:5432\n");
    for i in 0..400 {
        log.push_str(&format!(
            "2026-12-17T10:01:{:02}Z INFO retry {i} scheduled\n",
            i % 60
        ));
    }
    let err_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        session_id: "err".to_string(),
        result: ResultPayload {
            text: log,
            ..Default::default()
        },
        ..Default::default()
    };
    let err_resp = eng.process(&err_req, "hook");
    if err_resp.action != ACTION_REPLACE {
        rep.add("guard:error", false, "长日志应被压缩，实际 pass");
    } else {
        let out = err_resp.output.clone().unwrap_or_default();
        rep.add(
            "guard:error",
            out.contains("ERROR failed to connect to db-primary"),
            "错误行必须出现在压缩结果中",
        );
        let second = Request {
            v: VERSION,
            host: "selftest".to_string(),
            event: "post-tool".to_string(),
            tool: "Bash".to_string(),
            session_id: "err2".to_string(),
            result: ResultPayload {
                text: out,
                ..Default::default()
            },
            ..Default::default()
        };
        rep.add(
            "idempotent",
            eng.process(&second, "hook").action == ACTION_PASS,
            "二次压缩应放行（无可再省）",
        );
    }

    // 3) 文件读取不压缩。
    let read_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Read".to_string(),
        session_id: "read".to_string(),
        result: ResultPayload {
            text: "package main\n".repeat(400),
            ..Default::default()
        },
        ..Default::default()
    };
    rep.add(
        "skip:read",
        eng.process(&read_req, "hook").action == ACTION_PASS,
        "Read 工具必须放行",
    );

    // 4) 二进制/NUL 放行。
    let bin_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        session_id: "bin".to_string(),
        result: ResultPayload {
            text: "abc\0def".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    rep.add(
        "skip:binary",
        eng.process(&bin_req, "hook").action == ACTION_PASS,
        "含 NUL 的输出必须放行",
    );

    // 5) stash 往返一致。
    match &eng.stash {
        Some(store) => {
            let probe = "stash roundtrip 中文 ✓\n".repeat(100);
            match store.put(&probe, "test", "Bash", "selftest", "s") {
                Ok(entry) => match store.get(&entry.id) {
                    Ok((got, _)) => rep.add(
                        "stash:roundtrip",
                        got == probe,
                        "取回内容必须与原文逐字一致",
                    ),
                    Err(e) => rep.add("stash:roundtrip", false, e.to_string()),
                },
                Err(e) => rep.add("stash:roundtrip", false, e.to_string()),
            }
        }
        None => rep.add("stash:roundtrip", false, "stash 未启用"),
    }

    // 6) 协议容错：坏 JSON / 未知版本 → pass。
    let bad = hook::run(eng, "claude-code", "post-tool", "host", b"{not json");
    rep.add(
        "protocol:bad_json",
        bad.stdout.is_empty(),
        "非法 JSON 应静默放行",
    );
    let future = hook::run(eng, "dsh", "post-tool", "v1", br#"{"v":99,"event":"post-tool"}"#);
    let text = String::from_utf8_lossy(&future.stdout).to_string();
    rep.add(
        "protocol:future_version",
        !future.stdout.is_empty() && text.contains("\"pass\""),
        "未知协议版本必须 pass",
    );

    // 7) 中文错误行必须可见（旧实现只认英文关键词）。
    let mut cjk = String::new();
    for i in 0..400 {
        cjk.push_str(&format!("2026-12-17 10:00:00 信息 处理中 状态正常 步骤{i}\n"));
    }
    cjk.push_str("[错误] 模块未找到，构建失败：文件 db/schema.sql:214，工单 #9001\n");
    let cjk_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        input: Some(serde_json::json!({"command": "make build"})),
        session_id: "cjk-error".to_string(),
        result: ResultPayload {
            text: cjk,
            ..Default::default()
        },
        ..Default::default()
    };
    let cjk_resp = eng.process(&cjk_req, "hook");
    let cjk_out = cjk_resp.output.unwrap_or_default();
    rep.add(
        "guard:chinese-error",
        cjk_resp.action == ACTION_REPLACE && cjk_out.contains("模块未找到"),
        "中文错误行必须出现在可见输出里",
    );

    // 8) --shadow / shadow 模式只记账不改写。
    let mut big = String::new();
    for i in 0..2000 {
        big.push_str(&format!("tests/test_mod.py::test_{i} PASSED [ 50%]\n"));
    }
    let shadow_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        input: Some(serde_json::json!({"command": "pytest -q"})),
        session_id: "shadow".to_string(),
        result: ResultPayload {
            text: big,
            ..Default::default()
        },
        ..Default::default()
    };
    let shadow_resp = eng.process(&shadow_req, "shadow");
    rep.add(
        "shadow:no-rewrite",
        shadow_resp.action == ACTION_PASS && shadow_resp.output.is_none(),
        "shadow 模式必须 pass 且不改写输出",
    );

    // 9) >1MB 截断要在可见输出里明示，不能静默丢掉中段。
    let mut huge = String::new();
    while huge.len() < 2 << 20 {
        huge.push_str("tests/test_mod.py::test_pad PASSED [ 99%]\n");
    }
    huge.push_str("E   RuntimeError: middle-error-marker ticket #9001\n");
    while huge.len() < (2 << 20) + 1000 {
        huge.push_str("tests/test_mod.py::test_pad2 PASSED [ 99%]\n");
    }
    let huge_req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        input: Some(serde_json::json!({"command": "pytest -q"})),
        session_id: "huge".to_string(),
        result: ResultPayload {
            text: huge,
            ..Default::default()
        },
        ..Default::default()
    };
    let huge_resp = eng.process(&huge_req, "hook");
    let huge_out = huge_resp.output.unwrap_or_default();
    rep.add(
        "truncate:banner",
        huge_resp.action == ACTION_REPLACE && huge_out.contains("input truncated"),
        ">1MB 截断必须在输出首行可见提示",
    );

    // 10) 早退 pass 也要写 stats（否则监控看不到最坏情况）。
    let stats_ok = eng
        .stats
        .as_ref()
        .and_then(|s| s.records().ok())
        .map(|rs| {
            rs.iter()
                .any(|r| r.session == "small" && r.action == ACTION_PASS)
        })
        .unwrap_or(false);
    rep.add("stats:early-pass", stats_ok, "早退 pass 必须记录 stats");
}

fn run_host_shapes(rep: &mut Report, cfg: &Config) {
    let mut big_log =
        String::from("============================= test session starts ==============================\n");
    for i in 0..300 {
        big_log.push_str(&format!(
            "tests/test_mod.py::test_case_{i:03} PASSED [{:3}%]\n",
            i / 3
        ));
    }
    big_log.push_str("========================= 1 failed, 299 passed in 12.3s ========================\n");
    // 每个宿主用独立会话，避免“同命令重跑检测”让后面的宿主直接 pass。
    let claude_payload =
        hook::claude_payload_with_session(&big_log, "Bash", "pytest -q", "host-claude");
    let codex_payload =
        hook::claude_payload_with_session(&big_log, "Bash", "pytest -q", "host-codex");
    let dsh_payload = hook::claude_payload_with_session(&big_log, "Bash", "pytest -q", "host-dsh");

    let res = hook::run(&Engine::new(cfg.clone()), "claude-code", "post-tool", "host", &claude_payload);
    match serde_json::from_slice::<serde_json::Value>(&res.stdout) {
        Ok(v) => {
            let updated = v["hookSpecificOutput"]["updatedToolOutput"]
                .as_str()
                .unwrap_or("");
            rep.add(
                "host:claude-code",
                v["hookSpecificOutput"]["hookEventName"] == "PostToolUse"
                    && updated.contains("[tokenless"),
                "应输出 hookSpecificOutput.updatedToolOutput",
            );
        }
        Err(e) => rep.add("host:claude-code", false, format!("输出不是合法 JSON: {e}")),
    }

    // Codex 不支持替换输出 → 必须零输出（影子模式只记账）。
    let codex = hook::run(&Engine::new(cfg.clone()), "codex", "post-tool", "host", &codex_payload);
    rep.add(
        "host:codex-shadow",
        codex.stdout.is_empty(),
        "Codex 不得输出替换结果",
    );

    // dsh 走协议 v1。
    let dsh = hook::run(&Engine::new(cfg.clone()), "dsh", "post-tool", "v1", &dsh_payload);
    match serde_json::from_slice::<tokenless_proto::Response>(&dsh.stdout) {
        Ok(v) => {
            let out = v.output.clone().unwrap_or_default();
            rep.add(
                "host:dsh",
                v.action == ACTION_REPLACE && out.contains("[tokenless"),
                "dsh 应返回 v1 replace 响应",
            );
        }
        Err(e) => rep.add("host:dsh", false, format!("v1 响应不合法: {e}")),
    }
}

// ---- MCP 子进程 ----

struct McpClient {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<String>,
}

impl McpClient {
    fn spawn(exe: &str) -> Result<Self, String> {
        let mut child = Command::new(exe)
            .args(["mcp", "--", exe, "__mcp_echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动失败: {e}"))?;
        let stdin = child.stdin.take().ok_or("无法获取 stdin")?;
        let stdout = child.stdout.take().ok_or("无法获取 stdout")?;
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Ok(Self { child, stdin, rx })
    }

    fn send(&mut self, v: serde_json::Value) -> Result<(), String> {
        let mut line = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.stdin.write_all(&line).map_err(|e| e.to_string())
    }

    fn recv(&self) -> Result<serde_json::Value, String> {
        let line = self
            .rx
            .recv_timeout(Duration::from_secs(20))
            .map_err(|_| "等待响应超时".to_string())?;
        serde_json::from_str(&line).map_err(|e| format!("响应不是 JSON: {e}"))
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Content-Length 方言的客户端：验证“CL 客户端 + NDJSON 上游”不再挂死。
struct McpClClient {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<String>,
}

impl McpClClient {
    fn spawn(exe: &str) -> Result<Self, String> {
        let mut child = Command::new(exe)
            .args([
                "mcp",
                "--upstream-framing",
                "ndjson",
                "--",
                exe,
                "__mcp_echo",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动失败: {e}"))?;
        let stdin = child.stdin.take().ok_or("无法获取 stdin")?;
        let stdout = child.stdout.take().ok_or("无法获取 stdout")?;
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            loop {
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let t = line.trim();
                    if t.is_empty() {
                        break;
                    }
                    if t.to_ascii_lowercase().starts_with("content-length:") {
                        len = t[15..].trim().parse().unwrap_or(0);
                    }
                }
                let mut buf = vec![0u8; len];
                if r.read_exact(&mut buf).is_err() {
                    return;
                }
                if tx.send(String::from_utf8_lossy(&buf).to_string()).is_err() {
                    return;
                }
            }
        });
        Ok(Self { child, stdin, rx })
    }

    fn send(&mut self, v: serde_json::Value) -> Result<(), String> {
        let body = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len())
            .map_err(|e| e.to_string())?;
        self.stdin.write_all(&body).map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())
    }

    fn recv(&self) -> Result<serde_json::Value, String> {
        let body = self
            .rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "等待响应超时（CL 客户端可能挂死）".to_string())?;
        serde_json::from_str(&body).map_err(|e| format!("响应不是 JSON: {e}"))
    }
}

impl Drop for McpClClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_visible_fact_case(rep: &mut Report, eng: &Engine) {
    // 针孔事实：埋在中段、又不是错误行的唯一信息，也必须**直接可见**
    // （设计文档要求 visible，不是“retrieve 得到”）。
    let sha = "deadbeefcafe";
    let sym = "unique_symbol_7788";
    let mut log = String::from("npm WARN deprecated old-pkg@1.0.0\n");
    for i in 0..1500 {
        log.push_str(&format!(
            "adding package dep-{i:05}@1.0.0 sha={:012x}\n",
            i as u64 * 7919
        ));
    }
    log.push_str(&format!("adding package probe-k@2.0.0 sha={sha}\n"));
    log.push_str("2026-12-18 10:00:00 警告 库存不足 商品 sku_42 仓库 wh-3 剩余 0\n");
    log.push_str(&format!("    at db/schema.sql:214:{} — {}", 7, sym));
    for i in 0..1500 {
        log.push_str(&format!(
            "adding package tail-{i:05}@2.0.0 sha={:012x}\n",
            i as u64 * 104729
        ));
    }
    let req = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        session_id: "visible-fact".to_string(),
        input: Some(serde_json::json!({"command": "npm install"})),
        result: ResultPayload {
            text: log,
            exit_code: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    let resp = eng.process(&req, "hook");
    if resp.action != ACTION_REPLACE {
        rep.add("visible:fact", false, "构建日志应被压缩，实际 pass");
    } else {
        let out = resp.output.clone().unwrap_or_default();
        let missing: Vec<&str> = [sha, sym, "sku_42", "schema.sql:214", "WARN deprecated"]
            .into_iter()
            .filter(|f| !out.contains(f))
            .collect();
        rep.add(
            "visible:fact",
            missing.is_empty(),
            if missing.is_empty() {
                "中段 SHA / 符号 / 中文告警 / file:line 均逐字可见".to_string()
            } else {
                format!("这些事实不可见: {missing:?}")
            },
        );
    }

    // 事实装不下时必须放行，而不是“压了但丢了”。
    let mut huge = String::new();
    for i in 0..4000 {
        huge.push_str(&format!(
            "2026-12-18 ERROR request {i} failed with code E{i:04} at handler/sub_{i}.rs:{i}\n"
        ));
    }
    let req2 = Request {
        v: VERSION,
        host: "selftest".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        session_id: "budget".to_string(),
        result: ResultPayload {
            text: huge,
            exit_code: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };
    let resp2 = eng.process(&req2, "hook");
    rep.add(
        "guard:fail-closed",
        resp2.action == ACTION_PASS,
        format!("事实索引装不下时选择 pass（实际 {}）", resp2.action),
    );
}

/// >512KB 走快速解析时的“原文完整性”语义：
/// 能放下就必须逐字可恢复；放不下就必须明示 NOT recoverable，且字节数如实。
fn run_fast_parse_case(rep: &mut Report, cfg: &Config) {
    let payload = |session: &str, text: &str| -> Vec<u8> {
        serde_json::json!({
            "v": 1,
            "host": "pinhole",
            "event": "post-tool",
            "tool": "Grep",
            "input": {"command": "rg -n handler"},
            "session_id": session,
            "result": {"text": text},
        })
        .to_string()
        .into_bytes()
    };
    let run = |session: &str, text: &str| -> tokenless_proto::Response {
        let body = payload(session, text);
        let res = hook::run(
            &Engine::new(cfg.clone()),
            "pinhole",
            "post-tool",
            "v1",
            &body,
        );
        serde_json::from_slice(&res.stdout).unwrap_or_default()
    };

    // 1) 1MB：快速解析必须保留完整原文，stash 才能逐字还原。
    let mut text1m = String::with_capacity((1 << 20) + 256);
    let mut i = 0usize;
    while text1m.len() < (1 << 20) {
        text1m.push_str(&format!(
            "src/mod_{:03}.rs:{}: fn handler_{i}() -> Result<Response>\n",
            i % 200,
            i % 90 + 1
        ));
        i += 1;
    }
    let resp = run("fast-1mb", &text1m);
    let meta = resp.meta.clone().unwrap_or_default();
    let stashed = Engine::new(cfg.clone())
        .stash
        .as_ref()
        .and_then(|s| s.get(&meta.stash).ok())
        .map(|(t, _)| t)
        .unwrap_or_default();
    rep.add(
        "fast-parse:1MB-retrieve",
        resp.action == ACTION_REPLACE && !meta.stash.is_empty() && stashed == text1m,
        format!(
            "1MB 原文必须逐字可恢复（stash={}B / original={}B）",
            stashed.len(),
            text1m.len()
        ),
    );
    let out1m = resp.output.clone().unwrap_or_default();
    rep.add(
        "fast-parse:1MB-bytes",
        meta.bytes_total == text1m.len() && !out1m.contains("NOT recoverable"),
        format!(
            "1MB bytes_total 应为真实字节 {}（实际 {}）",
            text1m.len(),
            meta.bytes_total
        ),
    );

    // 2) 5MB：超过快速解析上限 → 中段真丢，必须写 NOT recoverable 且不落 stash。
    let mut text5m = String::with_capacity((5 << 20) + 256);
    let mut i = 0usize;
    while text5m.len() < 5 << 20 {
        text5m.push_str(&format!(
            "src/mod_{:03}.rs:{}: fn handler_{i}() -> Result<Response>\n",
            i % 200,
            i % 90 + 1
        ));
        i += 1;
    }
    let resp5 = run("fast-5mb", &text5m);
    let meta5 = resp5.meta.clone().unwrap_or_default();
    let out5 = resp5.output.clone().unwrap_or_default();
    let drift = (meta5.bytes_total as i64 - text5m.len() as i64).abs();
    rep.add(
        "fast-parse:5MB-not-recoverable",
        resp5.action == ACTION_REPLACE
            && out5.contains("NOT recoverable")
            && meta5.stash.is_empty()
            && drift < 1024,
        format!(
            "5MB 应标注 NOT recoverable 且 bytes_total≈真实字节（stash='{}' bytes={} drift={}）",
            meta5.stash, meta5.bytes_total, drift
        ),
    );

    // 3) 20MB：读取/解析不能超 50ms 预算，结论与 5MB 一致。
    let mut text20m = String::with_capacity((20 << 20) + 256);
    while text20m.len() < 20 << 20 {
        text20m.push_str("src/mod_000.rs:1: fn handler() -> Result<Response>\n");
    }
    // 只测“读取 + 解析”：关掉内核压缩，别把 1MB 压缩/守卫算进解析预算。
    let mut parse_cfg = cfg.clone();
    parse_cfg.general.enabled = false;
    let body20 = payload("fast-20mb", &text20m);
    let t0 = Instant::now();
    let parsed = hook::run(
        &Engine::new(parse_cfg),
        "pinhole",
        "post-tool",
        "v1",
        &body20,
    );
    let parse_ms = t0.elapsed().as_micros() as f64 / 1000.0;
    rep.add(
        "fast-parse:20MB-budget",
        parse_ms <= 50.0 && !parsed.stdout.is_empty(),
        format!("20MB 读取+解析 {parse_ms:.1}ms（预算 ≤50ms）"),
    );
    let resp20 = run("fast-20mb", &text20m);
    let meta20 = resp20.meta.clone().unwrap_or_default();
    let out20 = resp20.output.clone().unwrap_or_default();
    let drift20 = (meta20.bytes_total as i64 - text20m.len() as i64).abs();
    rep.add(
        "fast-parse:20MB",
        out20.contains("NOT recoverable") && meta20.stash.is_empty() && drift20 < 1024,
        format!(
            "20MB 应标注 NOT recoverable 且字节数如实（bytes={} drift={}）",
            meta20.bytes_total, drift20
        ),
    );

    // 4) 未知协议版本：即使 >512KB 走快速解析，也必须 pass，不能写死 v:1 继续压。
    let mut body_v2: serde_json::Value = serde_json::from_slice(&payload("v2", &text1m))
        .unwrap_or_else(|_| serde_json::json!({}));
    body_v2["v"] = serde_json::json!(2);
    let v2 = hook::run(
        &Engine::new(cfg.clone()),
        "pinhole",
        "post-tool",
        "v1",
        serde_json::to_vec(&body_v2).unwrap_or_default().as_slice(),
    );
    let v2_resp = serde_json::from_slice::<tokenless_proto::Response>(&v2.stdout).unwrap_or_default();
    rep.add(
        "fast-parse:unknown-version",
        v2_resp.action == ACTION_PASS && v2_resp.output.is_none(),
        format!("未知协议版本必须 pass（实际 {}）", v2_resp.action),
    );
}

fn run_mcp_case(rep: &mut Report, exe: &str) {
    if exe.is_empty() {
        rep.add("mcp", false, "无法定位自身可执行文件");
        return;
    }
    let mut c = match McpClient::spawn(exe) {
        Ok(c) => c,
        Err(e) => {
            rep.add("mcp", false, e);
            return;
        }
    };
    let step = |rep: &mut Report, name: &str, detail: &str| {
        rep.add(name, false, detail.to_string());
    };

    if let Err(e) = c.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "selftest", "version": "0"}}
    })) {
        step(rep, "mcp", &format!("initialize 写入失败: {e}"));
        return;
    }
    if let Err(e) = c.recv() {
        step(rep, "mcp", &format!("initialize 响应失败: {e}"));
        return;
    }
    let _ = c.send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    if let Err(e) = c.send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})) {
        step(rep, "mcp", &format!("tools/list 写入失败: {e}"));
        return;
    }
    let list = match c.recv() {
        Ok(v) => v,
        Err(e) => {
            step(rep, "mcp", &format!("tools/list 响应失败: {e}"));
            return;
        }
    };
    let digest = digest_tools(&list);
    rep.add(
        "mcp:tools-list",
        digest.contains("tokenless_retrieve"),
        digest,
    );
    // $ref 不能悬空：删展示字段可以，但 $defs/definitions 必须保留。
    let ref_ok = list["result"]["tools"]
        .as_array()
        .and_then(|ts| ts.iter().find(|t| t["name"] == "ref_tool"))
        .map(|t| {
            let schema = &t["inputSchema"];
            schema["properties"]["item"]["$ref"] == "#/$defs/Item"
                && schema["$defs"]["Item"]["type"] == "object"
        })
        .unwrap_or(false);
    rep.add("mcp:ref-schema", ref_ok, "$ref 与 $defs 必须同时保留");

    if let Err(e) = c.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "big_log", "arguments": {"mode": "full"}}
    })) {
        step(rep, "mcp", &format!("tools/call 写入失败: {e}"));
        return;
    }
    let call = match c.recv() {
        Ok(v) => v,
        Err(e) => {
            step(rep, "mcp", &format!("tools/call 响应失败: {e}"));
            return;
        }
    };
    let text = first_text(&call).unwrap_or_default();
    let Some(id) = find_stash_id(&text) else {
        rep.add(
            "mcp:result",
            false,
            format!("未找到恢复标记，前 120 字符：{:.120}", text),
        );
        return;
    };
    rep.add(
        "mcp:result",
        text.contains("[tokenless:"),
        format!("压缩后 {} 字符，摘录：{:.120}", text.len(), text),
    );

    if let Err(e) = c.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "tokenless_retrieve", "arguments": {"id": id}}
    })) {
        step(rep, "mcp:retrieve", &format!("写入失败: {e}"));
        return;
    }
    match c.recv() {
        Ok(v) => {
            let full = first_text(&v).unwrap_or_default();
            rep.add(
                "mcp:retrieve",
                full.contains("test_case_150") && full.len() > text.len() * 2,
                format!("取回 {} 字符，含被省略测试名", full.len()),
            );
        }
        Err(e) => step(rep, "mcp:retrieve", &format!("响应失败: {e}")),
    }

    if c.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "big_json", "arguments": {}}
    }))
    .is_err()
    {
        return;
    }
    if let Ok(v) = c.recv() {
        let json_text = first_text(&v).unwrap_or_default();
        let pure = json_text
            .split("\n[tokenless")
            .next()
            .unwrap_or("")
            .to_string();
        let valid = serde_json::from_str::<serde_json::Value>(&pure).is_ok();
        rep.add(
            "mcp:json",
            json_text.contains("_tokenless_omitted") && valid,
            format!("JSON 压缩后仍是合法 JSON（{} 字符）", json_text.len()),
        );
    }

    // isError=true 的错误结果必须原样透传，不能压缩改写。
    if c.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 6, "method": "tools/call",
        "params": {"name": "err_tool", "arguments": {}}
    }))
    .is_ok()
    {
        if let Ok(v) = c.recv() {
            let err_text = first_text(&v).unwrap_or_default();
            rep.add(
                "mcp:is-error",
                v["result"]["isError"] == true
                    && err_text.len() > 10_000
                    && !err_text.contains("[tokenless"),
                "isError=true 的结果必须原样透传",
            );
        }
    }

    // 交叉 framing：Content-Length 客户端 + NDJSON 上游（曾经会挂死）。
    match McpClClient::spawn(exe) {
        Ok(mut cl) => {
            let flow = (|| -> Result<String, String> {
                cl.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                               "clientInfo": {"name": "selftest-cl", "version": "0"}}
                }))?;
                cl.recv()?;
                cl.send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))?;
                cl.recv()?;
                cl.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": {"name": "big_log", "arguments": {"mode": "full"}}
                }))?;
                let v = cl.recv()?;
                Ok(first_text(&v).unwrap_or_default())
            })();
            match flow {
                Ok(text) => rep.add(
                    "mcp:cl-client-ndjson-upstream",
                    text.contains("[tokenless:"),
                    format!("CL 客户端 + NDJSON 上游正常往返（{} 字符）", text.len()),
                ),
                Err(e) => rep.add("mcp:cl-client-ndjson-upstream", false, e),
            }
        }
        Err(e) => rep.add("mcp:cl-client-ndjson-upstream", false, e),
    }
}

fn digest_tools(resp: &serde_json::Value) -> String {
    let tools = resp["result"]["tools"].as_array().cloned().unwrap_or_default();
    let mut parts = Vec::new();
    for t in tools {
        let name = t["name"].as_str().unwrap_or("");
        let desc = t["description"].as_str().unwrap_or("");
        parts.push(format!("{name}(desc={})", desc.len()));
    }
    parts.join(" ")
}

fn first_text(resp: &serde_json::Value) -> Option<String> {
    resp["result"]["content"]
        .as_array()?
        .iter()
        .find_map(|c| c["text"].as_str().map(|s| s.to_string()))
}

fn find_stash_id(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("tokenless:") {
        let tail = &rest[i + "tokenless:".len()..];
        let candidate: String = tail.chars().take(8).collect();
        if candidate.len() == 8 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(candidate);
        }
        rest = tail;
    }
    None
}

// ---- CLI retrieve 字节一致 ----

fn run_cli_retrieve_case(rep: &mut Report, exe: &str) {
    if exe.is_empty() {
        rep.add("retrieve:exact", false, "无法定位自身可执行文件");
        return;
    }
    let eng = Engine::new(Config::default());
    let Some(store) = &eng.stash else {
        rep.add("retrieve:exact", false, "stash 未启用");
        return;
    };
    let text = "retrieve-exact 中文 ✓ 末行没有换行";
    let Ok(entry) = store.put(text, "log", "Bash", "selftest", "retrieve") else {
        rep.add("retrieve:exact", false, "stash 写入失败");
        return;
    };
    match Command::new(exe).args(["retrieve", &entry.id]).output() {
        Ok(out) => rep.add(
            "retrieve:exact",
            out.stdout == text.as_bytes(),
            format!("CLI retrieve 必须逐字返回（{} 字节）", out.stdout.len()),
        ),
        Err(e) => rep.add("retrieve:exact", false, e.to_string()),
    }
}

// ---- 安装器 ----

fn run_install_case(rep: &mut Report, tmp: &std::path::Path) {
    let target = tmp.join("host-settings.json");
    let base = InstallOptions {
        host: "claude-code".to_string(),
        binary: "tokenless".to_string(),
        config_path: target.to_string_lossy().to_string(),
        ..Default::default()
    };
    let dry = InstallOptions {
        dry_run: true,
        ..base.clone()
    };
    match install::install(&dry) {
        Ok(res) => rep.add(
            "install:dry-run",
            res.changed && !target.exists(),
            "--dry-run 不得写文件",
        ),
        Err(e) => rep.add("install:dry-run", false, e),
    }
    match install::install(&base) {
        Ok(res) => {
            let body = fs::read_to_string(&target).unwrap_or_default();
            rep.add(
                "install:write",
                res.changed && body.contains("tokenless hook --host claude-code"),
                "应写入 PostToolUse hook",
            );
        }
        Err(e) => rep.add("install:write", false, e),
    }
    let uninstall = InstallOptions {
        host: "claude-code".to_string(),
        config_path: target.to_string_lossy().to_string(),
        ..Default::default()
    };
    match install::uninstall(&uninstall) {
        Ok(_) => {
            let body = fs::read_to_string(&target).unwrap_or_default();
            rep.add(
                "install:uninstall",
                !body.contains("tokenless hook"),
                "卸载后不得残留 tokenless hook",
            );
        }
        Err(e) => rep.add("install:uninstall", false, e),
    }
}

// ---- 性能 ----

fn run_perf_case(rep: &mut Report) {
    if !assets::FIXTURES.iter().any(|f| f.class == CLASS_TEST) {
        rep.add("perf", false, "缺少性能样本");
        return;
    }
    let size = 1usize << 20;
    // 用“真实形态”的 1MB pytest：3000 条用例名 + 中段错误 + 尾部汇总。
    // 只拿小 fixture 反复拼接会低估测试名/进度的规模，测不出真实 p99。
    let mut text = String::with_capacity(size + 1024);
    text.push_str("============================= test session starts ==============================\n");
    for i in 0..3000 {
        text.push_str(&format!(
            "tests/test_mod.py::test_case_{i:05} PASSED [{:3}%]\n",
            i / 30
        ));
    }
    text.push_str("E   RuntimeError: migration failed at db/schema.sql:214 ticket #9001\n");
    text.push_str("========================= 1 failed, 2999 passed in 12.3s ========================\n");
    while text.len() < size {
        text.push_str("tests/test_mod.py::test_pad_case PASSED [ 99%]\n");
    }
    // 按字符边界截到 1MB，避免把多字节字符切成两半。
    let mut cut = size;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    let o = Options {
        level: 2,
        max_lines: 200,
        max_items: 32,
        dedupe: true,
        ..Default::default()
    };
    let _ = compress(CLASS_TEST, &text, &o); // 预热
    const N: usize = 30;
    let mut lat: Vec<f64> = Vec::with_capacity(N);
    for _ in 0..N {
        let t0 = Instant::now();
        let _ = compress(CLASS_TEST, &text, &o);
        lat.push(t0.elapsed().as_micros() as f64 / 1000.0);
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    rep.latency_p50_ms = lat[N / 2];
    rep.latency_p99_ms = lat[N * 99 / 100];
    rep.perf_input_bytes = text.len();
    rep.add(
        "perf:1MB",
        rep.latency_p99_ms <= 15.0,
        format!(
            "1MB 输入内核 p50={:.2}ms p99={:.2}ms（预算 p99 ≤ 15ms）",
            rep.latency_p50_ms, rep.latency_p99_ms
        ),
    );

    // 整链（含 stash 落盘、统计写入）给一个更宽的预算：设计文档要求硬超时 50ms，
    // 这里要求 p99 ≤ 25ms，留出磁盘抖动余量。
    let eng = Engine::new(Config::default());
    let mut chain: Vec<f64> = Vec::with_capacity(12);
    for i in 0..12 {
        let req = Request {
            v: VERSION,
            host: "selftest".to_string(),
            event: "post-tool".to_string(),
            tool: "Bash".to_string(),
            session_id: format!("perf-{i}"),
            input: Some(serde_json::json!({"command": format!("pytest -q #{i}")})),
            result: ResultPayload {
                text: text.clone(),
                exit_code: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let t0 = Instant::now();
        let _ = eng.process(&req, "hook");
        chain.push(t0.elapsed().as_micros() as f64 / 1000.0);
    }
    chain.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let chain_p99 = chain[chain.len() - 1];
    rep.add(
        "perf:1MB-chain",
        chain_p99 <= 25.0,
        format!(
            "含 stash 落盘/统计 p50={:.2}ms p99={:.2}ms（预算 p99 ≤ 25ms，硬超时 50ms）",
            chain[chain.len() / 2],
            chain_p99
        ),
    );

    // 1MB 检索列表：事实索引必须逐条保留符号+行号，索引本身就有几百 KB，
    // 因此这里单独测，门槛仍是内核 p99 ≤ 15ms。
    let mut hits = String::with_capacity(size + 1024);
    let mut i = 0usize;
    while hits.len() < size {
        hits.push_str(&format!(
            "src/mod_{:03}.rs:{}: fn handler_{i}() -> Result<Response>\n",
            i % 200,
            i % 90 + 1
        ));
        i += 1;
    }
    let o2 = Options {
        level: 2,
        max_lines: 200,
        max_items: 32,
        dedupe: true,
        ..Default::default()
    };
    let _ = compress(CLASS_SEARCH_LIST, &hits, &o2);
    let mut lat2: Vec<f64> = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let _ = compress(CLASS_SEARCH_LIST, &hits, &o2);
        lat2.push(t0.elapsed().as_micros() as f64 / 1000.0);
    }
    lat2.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    rep.add(
        "perf:1MB-search",
        lat2[lat2.len() - 1] <= 15.0,
        format!(
            "1MB 检索列表内核 p50={:.2}ms p99={:.2}ms（预算 p99 ≤ 15ms）",
            lat2[lat2.len() / 2],
            lat2[lat2.len() - 1]
        ),
    );
}

/// 把报告渲染成人类可读文本。
pub fn format(rep: &Report) -> String {
    let mut s = format!(
        "tokenless selftest: {} passed, {} failed ({:.1}ms)\n",
        rep.passed, rep.failed, rep.duration_ms
    );
    for c in &rep.cases {
        s.push_str(&format!(
            "  [{}] {:<26} {}\n",
            if c.ok { "PASS" } else { "FAIL" },
            c.name,
            c.detail
        ));
    }
    if !rep.savings.is_empty() {
        s.push_str("\n压缩效果（按样本）:\n");
        s.push_str(&format!(
            "  {:<40} {:<12} {:<8} {:>10} {:>10} {:>8}\n",
            "fixture", "class", "action", "before", "after", "saved"
        ));
        let mut before = 0usize;
        let mut after = 0usize;
        for x in &rep.savings {
            s.push_str(&format!(
                "  {:<40} {:<12} {:<8} {:>10} {:>10} {:>7.1}%\n",
                x.fixture,
                x.class,
                x.action,
                x.tokens_before,
                x.tokens_after,
                x.saved_pct
            ));
            before += x.tokens_before;
            after += x.tokens_after;
        }
        if before > 0 {
            s.push_str(&format!(
                "  {:<40} {:<12} {:<8} {:>10} {:>10} {:>7.1}%\n",
                "TOTAL",
                "",
                "",
                before,
                after,
                tokens::savings_pct(before, after)
            ));
        }
    }
    s
}
