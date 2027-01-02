//! tokenless 命令行入口。
//!
//! 设计原则：`hook` 子命令永远 exit 0 且失败即放行；其它子命令正常返回退出码。

mod assets;
mod doctor;
mod install;
mod selftest;

use std::io::{Read, Write};
use std::panic::AssertUnwindSafe;
use std::process::{Command, Stdio};

use serde_json::json;
use tokenless_core::config::{self, Config};
use tokenless_core::engine::Engine;
use tokenless_core::hook;
use tokenless_core::mcp;
use tokenless_core::stats;
use tokenless_core::tokens;
use tokenless_proto::{Request, ResultPayload, VERSION as PROTO_VERSION};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        std::process::exit(2);
    }
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let code = match cmd {
        "hook" => cmd_hook(rest),
        "run" => cmd_run(rest),
        "mcp" => cmd_mcp(rest),
        "retrieve" => cmd_retrieve(rest),
        "stats" => cmd_stats(rest),
        "doctor" => cmd_doctor(rest),
        "install" => cmd_install(rest),
        "uninstall" => cmd_uninstall(rest),
        "calibrate" => cmd_calibrate(rest),
        "selftest" => cmd_selftest(rest),
        "version" | "--version" | "-v" => {
            println!("tokenless {VERSION}");
            0
        }
        "help" | "--help" | "-h" => {
            usage();
            0
        }
        "__mcp_echo" => {
            let _ = mcp::serve_echo(std::io::stdin(), std::io::stdout());
            0
        }
        other => {
            eprintln!("tokenless: 未知命令 {other:?}\n");
            usage();
            2
        }
    };
    std::process::exit(code);
}

fn usage() {
    print!(
        r#"tokenless - 面向 AI coding agent 的工具输出压缩器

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
  tokenless selftest [--json] [--verbose]               # 端到端自测
  tokenless version

常用:
  tokenless doctor --host all --probe
  tokenless hook --host claude-code --event post-tool < payload.json
  tokenless mcp [--upstream-framing auto|ndjson|content-length] -- npx -y @modelcontextprotocol/server-filesystem /repo

配置: ~/.config/tokenless/config.toml（可用 --config 覆盖）
数据: ~/.local/share/tokenless（可用 --home 覆盖，含 stash/stats）
"#
    );
}

// ---- 参数解析（不引入 clap，保持单文件与零额外依赖） ----

#[derive(Debug, Default)]
struct Parsed {
    flags: Vec<(String, String)>,
    positional: Vec<String>,
    after_dash: Vec<String>,
}

impl Parsed {
    fn get(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == name)
    }

    fn str_or(&self, name: &str, def: &str) -> String {
        self.get(name).unwrap_or(def).to_string()
    }

    fn usize_or(&self, name: &str, def: usize) -> usize {
        self.get(name)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(def)
    }

    /// `--` 之后的参数；没有 `--` 时回退到位置参数（兼容 `mcp npx ...`）。
    fn command_after_dash(&self) -> Vec<String> {
        if self.after_dash.is_empty() {
            self.positional.clone()
        } else {
            self.after_dash.clone()
        }
    }
}

fn parse_args(args: &[String]) -> Parsed {
    let mut out = Parsed::default();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            out.after_dash = args[i + 1..].to_vec();
            return out;
        }
        if a.starts_with('-') && a.len() > 1 {
            let body = a.trim_start_matches('-');
            if let Some((k, v)) = body.split_once('=') {
                out.flags.push((k.to_string(), v.to_string()));
                i += 1;
                continue;
            }
            let next_is_value = args
                .get(i + 1)
                .map(|n| !n.starts_with('-') || n == "-")
                .unwrap_or(false);
            if next_is_value {
                out.flags.push((body.to_string(), args[i + 1].clone()));
                i += 2;
            } else {
                out.flags.push((body.to_string(), "true".to_string()));
                i += 1;
            }
            continue;
        }
        out.positional.push(a.clone());
        i += 1;
    }
    out
}

fn load_engine(cfg_path: &str, home: &str) -> (Engine, Config) {
    if !home.is_empty() {
        std::env::set_var("TOKENLESS_HOME", home);
    }
    let path = if cfg_path.is_empty() {
        std::env::var("TOKENLESS_CONFIG").unwrap_or_default()
    } else {
        cfg_path.to_string()
    };
    match config::load(&path) {
        Ok(cfg) => (Engine::new(cfg.clone()), cfg),
        Err(e) => {
            eprintln!("tokenless: 配置解析失败，回退默认值: {e}");
            let mut cfg = Config::default();
            cfg.path = path;
            (Engine::new(cfg.clone()), cfg)
        }
    }
}

fn print_json<T: serde::Serialize>(v: &T) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("tokenless: JSON 编码失败: {e}"),
    }
}

// ---- hook ----

fn cmd_hook(args: &[String]) -> i32 {
    let p = parse_args(args);
    let mut stdin = Vec::new();
    let _ = std::io::stdin().take(32 << 20).read_to_end(&mut stdin);

    let (eng, mut cfg) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    let mut eng = eng;
    // `--shadow` / `--dry-run` 必须重建内核：只改局部 cfg 不会影响已装配的 Engine，
    // 旧实现因此让 `--shadow` 变成 no-op（仍然改写输出）。
    let shadow_flag = p.has("shadow");
    let dry_run = p.has("dry-run");
    if shadow_flag {
        cfg.general.shadow = true;
    }
    if dry_run {
        cfg.stats.enabled = false;
        cfg.stash.enabled = false;
    }
    if shadow_flag || dry_run {
        eng = Engine::new(cfg.clone());
    }
    let host = p.str_or("host", "generic");
    let event = p.str_or("event", "post-tool");
    let protocol = p.str_or("protocol", "host");

    // hook 必须永远 exit 0：panic 也要放行。
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        hook::run(&eng, &host, &event, &protocol, &stdin)
    }));
    match result {
        Ok(res) => hook::write_result(res),
        Err(_) => eprintln!("tokenless: hook panic 已放行"),
    }
    0
}

// ---- run ----

fn cmd_run(args: &[String]) -> i32 {
    let p = parse_args(args);
    let cmd_args = p.command_after_dash();
    if cmd_args.is_empty() {
        eprintln!("用法: tokenless run -- <命令...>");
        return 2;
    }
    let (eng, _) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    let quiet = p.has("quiet");

    let mut command = if cmd_args.len() == 1 {
        shell_command(&cmd_args[0])
    } else {
        let mut c = Command::new(&cmd_args[0]);
        c.args(&cmd_args[1..]);
        c
    };
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tokenless run: {e}");
            return 127;
        }
    };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let status = child.wait();
    let mut stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if !stderr.is_empty() {
        if !stdout.is_empty() && !stdout.ends_with(b"\n") {
            stdout.push(b'\n');
        }
        stdout.extend_from_slice(&stderr);
    }
    let exit = match status {
        Ok(s) => s.code().unwrap_or(0),
        Err(e) => {
            eprintln!("tokenless run: {e}");
            return 127;
        }
    };
    let text = String::from_utf8_lossy(&stdout).to_string();
    let req = Request {
        v: PROTO_VERSION,
        host: "run".to_string(),
        event: "post-tool".to_string(),
        tool: "Bash".to_string(),
        input: Some(json!({ "command": cmd_args.join(" ") })),
        result: ResultPayload {
            text: text.clone(),
            exit_code: Some(exit),
            ..Default::default()
        },
        ..Default::default()
    };
    let resp = eng.process(&req, "run");
    if resp.is_replace() {
        let out = resp.output.clone().unwrap_or_default();
        print!("{out}");
        if !out.ends_with('\n') {
            println!();
        }
        if !quiet {
            if let Some(meta) = &resp.meta {
                eprintln!(
                    "tokenless: {} 节省 {:.1}%（{} → {} tokens）",
                    meta.class, meta.saved_pct, meta.tokens_before, meta.tokens_after
                );
            }
        }
    } else {
        print!("{text}");
    }
    let _ = std::io::stdout().flush();
    exit
}

/// 单条命令串交给系统 shell：Windows 是 `cmd /C`，其它平台是 `sh -c`。
fn shell_command(cmdline: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmdline);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmdline);
        c
    }
}

// ---- mcp ----

fn cmd_mcp(args: &[String]) -> i32 {
    let p = parse_args(args);
    let upstream = p.command_after_dash();
    if upstream.is_empty() {
        eprintln!("用法: tokenless mcp -- <上游 MCP 命令...>");
        return 2;
    }
    let (eng, _) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    let framing = match mcp::Framing::parse(&p.str_or("upstream-framing", "auto")) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    match mcp::run(eng, upstream, framing) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("tokenless mcp: {e}");
            1
        }
    }
}

// ---- retrieve ----

fn cmd_retrieve(args: &[String]) -> i32 {
    let p = parse_args(args);
    let Some(id) = p.positional.first().cloned() else {
        eprintln!("用法: tokenless retrieve <id>");
        return 2;
    };
    let (eng, _) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    let Some(store) = &eng.stash else {
        eprintln!("tokenless: stash 未启用");
        return 1;
    };
    match store.get(id.trim()) {
        Ok((text, entry)) => {
            if p.has("json") {
                print_json(&json!({"entry": entry, "bytes": text.len()}));
                return 0;
            }
            // 逐字取回：不额外补换行（旧实现会多 1 字节，和 MCP 路径不一致）。
            print!("{text}");
            let _ = std::io::stdout().flush();
            0
        }
        Err(e) => {
            eprintln!("tokenless: {e}");
            1
        }
    }
}

// ---- stats ----

fn cmd_stats(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("用法: tokenless stats summary|list|show|compare|gc|reset");
        return 2;
    }
    let sub = args[0].clone();
    let p = parse_args(&args[1..]);
    let (eng, cfg) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    if !cfg.stats.enabled {
        eprintln!("tokenless: stats 已关闭");
        return 1;
    }
    let store = stats::Store::new(config::stats_path(), config::session_dir());
    let records = match store.records() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tokenless: 读取统计失败: {e}");
            return 1;
        }
    };
    match sub.as_str() {
        "summary" => {
            let sum = stats::summarize(&records, &p.str_or("tag", ""));
            if p.has("json") {
                print_json(&sum);
            } else {
                print_summary(&sum);
            }
            0
        }
        "list" => {
            let limit = p.usize_or("n", 20);
            let start = records.len().saturating_sub(limit);
            let rows = &records[start..];
            if p.has("json") {
                print_json(&rows);
                return 0;
            }
            println!(
                "{:<20} {:<10} {:<12} {:<8} {:>8} {:>8} {:>7} {:>8}",
                "time", "host", "class", "action", "before", "after", "saved", "ms"
            );
            for r in rows {
                println!(
                    "{:<20} {:<10} {:<12} {:<8} {:>8} {:>8} {:>6.1}% {:>8.2}",
                    short_time(&r.ts),
                    r.host,
                    r.class,
                    r.action,
                    r.tokens_before,
                    r.tokens_after,
                    r.saved_pct,
                    r.latency_ms
                );
            }
            0
        }
        "show" => {
            let Some(id) = p.positional.first().cloned() else {
                eprintln!("用法: tokenless stats show <stash-id>");
                return 2;
            };
            let Some(stash) = &eng.stash else {
                eprintln!("tokenless: stash 未启用");
                return 1;
            };
            match stash.get(id.trim()) {
                Ok((text, entry)) => {
                    let chars: String = text.chars().take(800).collect();
                    let preview = if chars.chars().count() < text.chars().count() {
                        format!("{chars}\n…")
                    } else {
                        chars
                    };
                    if p.has("json") {
                        print_json(&json!({"entry": entry, "bytes": text.len(), "preview": preview}));
                        return 0;
                    }
                    println!(
                        "id={} class={} host={} tool={} bytes={} masked={} created={}\n\n{}\n",
                        entry.id, entry.class, entry.host, entry.tool, entry.bytes, entry.masked,
                        entry.created_at, preview
                    );
                    0
                }
                Err(e) => {
                    eprintln!("tokenless: {e}");
                    1
                }
            }
        }
        "compare" => {
            if p.positional.len() != 2 {
                eprintln!("用法: tokenless stats compare <sessionA> <sessionB>");
                return 2;
            }
            let a = stats::summarize(&filter_session(&records, &p.positional[0]), "");
            let b = stats::summarize(&filter_session(&records, &p.positional[1]), "");
            if p.has("json") {
                print_json(&json!({"a": a, "b": b}));
                return 0;
            }
            println!(
                "{:<12} {:>8} {:>10} {:>10} {:>8}",
                "session", "records", "before", "after", "saved"
            );
            println!(
                "{:<12} {:>8} {:>10} {:>10} {:>7.1}%",
                p.positional[0], a.count, a.tokens_before, a.tokens_after, a.saved_pct
            );
            println!(
                "{:<12} {:>8} {:>10} {:>10} {:>7.1}%",
                p.positional[1], b.count, b.tokens_before, b.tokens_after, b.saved_pct
            );
            0
        }
        "gc" => {
            let Some(stash) = &eng.stash else {
                eprintln!("tokenless: stash 未启用");
                return 1;
            };
            println!("清理 {} 条过期 stash", stash.gc());
            0
        }
        "reset" => {
            if !p.has("yes") {
                eprintln!("将删除全部本地统计；确认请加 --yes");
                return 2;
            }
            match std::fs::remove_file(config::stats_path()) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!("tokenless: {e}");
                    return 1;
                }
            }
            println!("已清空统计");
            0
        }
        other => {
            eprintln!("tokenless stats: 未知子命令 {other:?}");
            2
        }
    }
}

fn filter_session(records: &[stats::Record], session: &str) -> Vec<stats::Record> {
    records
        .iter()
        .filter(|r| r.session == session)
        .cloned()
        .collect()
}

fn short_time(ts: &str) -> String {
    if ts.len() >= 19 {
        let core = &ts[5..19];
        return core.replace('T', " ");
    }
    ts.to_string()
}

fn print_summary(s: &stats::Summary) {
    println!(
        "records={} replaced={} passed={}",
        s.count, s.replaced, s.passed
    );
    println!(
        "tokens: {} → {}（节省 {}，{:.1}%）",
        s.tokens_before, s.tokens_after, s.saved, s.saved_pct
    );
    println!(
        "latency: p50={:.2}ms p95={:.2}ms p99={:.2}ms\n",
        s.latency_p50_ms, s.latency_p95_ms, s.latency_p99_ms
    );
    if s.by_class.is_empty() {
        return;
    }
    println!(
        "{:<14} {:>6} {:>10} {:>10} {:>8}",
        "class", "count", "before", "after", "saved"
    );
    for (name, cs) in &s.by_class {
        println!(
            "{:<14} {:>6} {:>10} {:>10} {:>7.1}%",
            name, cs.count, cs.tokens_before, cs.tokens_after, cs.saved_pct
        );
    }
    if !s.by_host.is_empty() {
        println!();
        println!("{:<14} {:>6} {:>8}", "host", "count", "saved");
        for (name, hs) in &s.by_host {
            println!("{:<14} {:>6} {:>8}", name, hs.count, hs.saved);
        }
    }
}

// ---- doctor ----

fn cmd_doctor(args: &[String]) -> i32 {
    let p = parse_args(args);
    let (_, cfg) = load_engine(&p.str_or("config", ""), &p.str_or("home", ""));
    match doctor::run(&cfg, VERSION, &p.str_or("host", "all"), p.has("probe")) {
        Ok(rep) => {
            if p.has("json") {
                print_json(&rep);
            } else {
                print!("{}", doctor::format_text(&rep));
            }
            0
        }
        Err(e) => {
            eprintln!("tokenless: {e}");
            1
        }
    }
}

// ---- install / uninstall ----

fn install_options(p: &Parsed, with_upstream: bool) -> install::Options {
    install::Options {
        host: p.str_or("host", ""),
        binary: p.str_or("binary", "tokenless"),
        upstream: if with_upstream {
            p.str_or("upstream", "")
        } else {
            String::new()
        },
        config_path: p.str_or("config-path", ""),
        mcp_config_path: p.str_or("mcp-config-path", ""),
        dry_run: p.has("dry-run"),
        profile: p.str_or("profile", ""),
    }
}

fn cmd_install(args: &[String]) -> i32 {
    let p = parse_args(args);
    if p.str_or("host", "").is_empty() {
        eprintln!(
            "用法: tokenless install --host <host> [--dry-run] [--upstream \"...\"] [--config-path <文件>] [--mcp-config-path <文件>]"
        );
        return 2;
    }
    let opt = install_options(&p, true);
    match install::install(&opt) {
        Ok(res) => {
            if p.has("json") {
                print_json(&res);
                return 0;
            }
            println!("host: {}", res.host);
            if !res.path.is_empty() {
                println!("path: {}", res.path);
            }
            if !res.backup.is_empty() {
                println!("backup: {}", res.backup);
            }
            if res.changed {
                println!(
                    "状态: {}",
                    if opt.dry_run {
                        "dry-run（未写入）"
                    } else {
                        "已更新"
                    }
                );
            } else {
                println!("状态: 未变更");
            }
            if !res.preview.is_empty() {
                println!("\n写入内容:\n{}", res.preview);
            }
            for n in &res.notes {
                println!("{n}");
            }
            0
        }
        Err(e) => {
            eprintln!("tokenless: {e}");
            1
        }
    }
}

fn cmd_uninstall(args: &[String]) -> i32 {
    let p = parse_args(args);
    if p.str_or("host", "").is_empty() {
        eprintln!("用法: tokenless uninstall --host <host>");
        return 2;
    }
    let opt = install_options(&p, false);
    match install::uninstall(&opt) {
        Ok(res) => {
            if p.has("json") {
                print_json(&res);
                return 0;
            }
            println!("host: {}", res.host);
            if !res.path.is_empty() {
                println!("path: {}", res.path);
            }
            println!(
                "状态: {}",
                if res.changed {
                    "已移除 tokenless 配置"
                } else {
                    "未变更"
                }
            );
            for n in &res.notes {
                println!("{n}");
            }
            0
        }
        Err(e) => {
            eprintln!("tokenless: {e}");
            1
        }
    }
}

// ---- calibrate ----

#[derive(serde::Serialize)]
struct MeasureRow {
    source: String,
    bytes: usize,
    lines: usize,
    tokens: usize,
    chars_per_token: f64,
}

fn cmd_calibrate(args: &[String]) -> i32 {
    let p = parse_args(args);
    let mut rows: Vec<MeasureRow> = Vec::new();
    if p.positional.is_empty() {
        let mut stdin = Vec::new();
        let _ = std::io::stdin().take(32 << 20).read_to_end(&mut stdin);
        if stdin.is_empty() {
            eprintln!("用法: tokenless calibrate <文件...>（或从 stdin 读入）");
            return 2;
        }
        rows.push(measure("stdin", &stdin));
    }
    for f in &p.positional {
        match std::fs::read(f) {
            Ok(b) => rows.push(measure(f, &b)),
            Err(e) => {
                eprintln!("tokenless: {e}");
                return 1;
            }
        }
    }
    if p.has("json") {
        print_json(&rows);
        return 0;
    }
    println!(
        "{:<40} {:>10} {:>8} {:>10} {:>10}",
        "source", "bytes", "lines", "tokens", "chars/tok"
    );
    for r in &rows {
        println!(
            "{:<40} {:>10} {:>8} {:>10} {:>10.2}",
            r.source, r.bytes, r.lines, r.tokens, r.chars_per_token
        );
    }
    0
}

fn measure(source: &str, b: &[u8]) -> MeasureRow {
    let text = String::from_utf8_lossy(b);
    let t = tokens::estimate(&text);
    MeasureRow {
        source: source.to_string(),
        bytes: b.len(),
        lines: tokenless_core::util::count_lines(b),
        tokens: t,
        chars_per_token: if t > 0 { b.len() as f64 / t as f64 } else { 0.0 },
    }
}

// ---- selftest ----

fn cmd_selftest(args: &[String]) -> i32 {
    let p = parse_args(args);
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let rep = selftest::run(&exe);
    if p.has("json") {
        print_json(&rep);
    } else if p.has("verbose") {
        print!("{}", selftest::format(&rep));
    } else {
        println!(
            "tokenless selftest: {} passed, {} failed ({:.1}ms)",
            rep.passed, rep.failed, rep.duration_ms
        );
        for c in &rep.cases {
            if !c.ok {
                println!("  [FAIL] {:<26} {}", c.name, c.detail);
            }
        }
        if rep.failed == 0 {
            println!("  全部通过；样本总节省见 tokenless selftest --verbose");
        }
    }
    if rep.failed > 0 {
        1
    } else {
        0
    }
}
