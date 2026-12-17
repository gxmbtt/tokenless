//! 能力探测与自检：宿主是否存在、能力是否可用、数据目录是否可写。
//!
//! 它不假设宿主版本：能力矩阵是“我们承诺的接入方式”，探测结果才是事实。

use std::fs;
use std::time::{Duration, Instant};

use serde::Serialize;

use tokenless_core::config::{self, Config};
use tokenless_core::hosts;
use tokenless_core::stash::Store as StashStore;
use tokenless_core::stats::{self, Store as StatsStore, Summary};
use tokenless_core::tokens;

/// 单项检查。
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: String,
    pub detail: String,
}

/// 单宿主报告。
#[derive(Debug, Clone, Serialize)]
pub struct HostReport {
    pub name: String,
    pub title: String,
    pub detected: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub replace_output: bool,
    pub rewrite_input: bool,
    pub mcp: bool,
    pub strategy: String,
    pub recommended: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub config_path: String,
    pub config_exists: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub limitations: String,
}

/// doctor 输出。
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub version: String,
    pub config_path: String,
    pub config_found: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_warnings: Vec<String>,
    pub data_dir: String,
    pub checks: Vec<Check>,
    pub hosts: Vec<HostReport>,
    pub stats_records: usize,
    pub stats: Summary,
    pub estimator: serde_json::Value,
}

/// 生成报告。`host_filter` 为空或 `all` 时输出全部宿主。
pub fn run(
    cfg: &Config,
    version: &str,
    host_filter: &str,
    probe: bool,
) -> Result<Report, String> {
    let data_dir = config::home();
    let config_found = std::path::Path::new(&cfg.path).exists();
    let mut checks = Vec::new();
    checks.push(Check {
        name: "config".to_string(),
        status: if config_found { "ok" } else { "warn" }.to_string(),
        detail: if config_found {
            format!("已加载 {}", cfg.path)
        } else {
            format!("未找到配置，使用默认值（{}）", cfg.path)
        },
    });
    checks.push(check_writable(&data_dir));
    checks.push(check_stash(cfg));

    let mut stats_records = 0usize;
    let mut summary = Summary::default();
    let st = StatsStore::new(config::stats_path(), config::session_dir());
    match st.records() {
        Ok(records) => {
            stats_records = records.len();
            summary = stats::summarize(&records, "");
            checks.push(Check {
                name: "stats".to_string(),
                status: "ok".to_string(),
                detail: format!(
                    "{} 条记录，累计节省 {} tokens（{:.1}%）",
                    records.len(),
                    summary.saved,
                    summary.saved_pct
                ),
            });
        }
        Err(e) => checks.push(Check {
            name: "stats".to_string(),
            status: "warn".to_string(),
            detail: format!("统计文件读取失败: {e}"),
        }),
    }

    let sample = "hello world: 42 tests passed in 1.20s";
    let estimator = serde_json::json!({
        "sample": sample,
        "tokens": tokens::estimate(sample),
    });

    checks.push(Check {
        name: "network".to_string(),
        status: "ok".to_string(),
        detail: "内核不发起网络请求，无遥测".to_string(),
    });

    let mut host_reports = Vec::new();
    for h in hosts::HOSTS {
        if !host_filter.is_empty() && host_filter != "all" && !host_filter.eq_ignore_ascii_case(h.name)
        {
            continue;
        }
        let h = hosts::effective(cfg, h.clone());
        let detected = hosts::detected(&h);
        let config_exists = !h.config_path.is_empty() && hosts::expand(h.config_path).exists();
        let recommended = if h.replace_output {
            "PostToolUse 输出改写 + MCP 兜底"
        } else if h.mcp {
            "MCP 代理（tokenless mcp -- <upstream>）"
        } else {
            "tokenless run -- <cmd>"
        };
        let version_text = if probe && !h.bin.is_empty() {
            probe_version(h.bin)
        } else {
            String::new()
        };
        host_reports.push(HostReport {
            name: h.name.to_string(),
            title: h.title.to_string(),
            detected,
            version: version_text,
            replace_output: h.replace_output,
            rewrite_input: h.rewrite_input,
            mcp: h.mcp,
            strategy: h.strategy.to_string(),
            recommended: recommended.to_string(),
            config_path: h.config_path.to_string(),
            config_exists,
            limitations: h.notes.to_string(),
        });
    }
    if !host_filter.is_empty() && host_filter != "all" && host_reports.is_empty() {
        return Err(format!("未知宿主 {host_filter:?}"));
    }

    Ok(Report {
        version: version.to_string(),
        config_path: cfg.path.clone(),
        config_found,
        config_warnings: cfg.warnings.clone(),
        data_dir: data_dir.to_string_lossy().to_string(),
        checks,
        hosts: host_reports,
        stats_records,
        stats: summary,
        estimator,
    })
}

fn check_writable(dir: &std::path::Path) -> Check {
    if let Err(e) = fs::create_dir_all(dir) {
        return Check {
            name: "data_dir".to_string(),
            status: "fail".to_string(),
            detail: format!("无法创建 {}: {e}", dir.display()),
        };
    }
    let probe = dir.join(format!(".probe-{}-{}", std::process::id(), tokenless_core::timeutil::now_millis()));
    match fs::write(&probe, b"ok") {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Check {
                name: "data_dir".to_string(),
                status: "ok".to_string(),
                detail: format!("{} 可写", dir.display()),
            }
        }
        Err(e) => Check {
            name: "data_dir".to_string(),
            status: "fail".to_string(),
            detail: format!("无法写入 {}: {e}", dir.display()),
        },
    }
}

fn check_stash(cfg: &Config) -> Check {
    if !cfg.stash.enabled {
        return Check {
            name: "stash".to_string(),
            status: "warn".to_string(),
            detail: "stash 已关闭：只允许 L1 压缩（无 L2 可逆省略）".to_string(),
        };
    }
    let store = StashStore::new(config::stash_dir(), 3600, 1 << 20, &[]);
    let probe = format!(
        "tokenless doctor stash roundtrip {}",
        tokenless_core::timeutil::now_millis()
    );
    let entry = match store.put(&probe, "probe", "doctor", "doctor", "") {
        Ok(e) => e,
        Err(e) => {
            return Check {
                name: "stash".to_string(),
                status: "fail".to_string(),
                detail: format!("写入失败: {e}"),
            }
        }
    };
    match store.get(&entry.id) {
        Ok((got, _)) if got == probe => Check {
            name: "stash".to_string(),
            status: "ok".to_string(),
            detail: format!(
                "{} 可写，往返一致（id={}）",
                config::stash_dir().display(),
                entry.id
            ),
        },
        Ok(_) => Check {
            name: "stash".to_string(),
            status: "fail".to_string(),
            detail: "往返内容不一致".to_string(),
        },
        Err(e) => Check {
            name: "stash".to_string(),
            status: "fail".to_string(),
            detail: format!("读取失败: {e}"),
        },
    }
}

fn probe_version(bin: &str) -> String {
    let Some(path) = hosts::find_in_path(bin) else {
        return String::new();
    };
    let mut child = match std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return String::new(),
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return String::new();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return String::new(),
        }
    }
    let out = child.wait_with_output().ok();
    let text = out
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let line = text.trim().lines().next().unwrap_or("").to_string();
    line.chars().take(80).collect()
}

/// 渲染为人类可读文本。
pub fn format_text(rep: &Report) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "tokenless {}\nconfig: {} (found={})\ndata:   {}\n\n",
        rep.version, rep.config_path, rep.config_found, rep.data_dir
    ));
    for c in &rep.checks {
        s.push_str(&format!("[{:<4}] {:<10} {}\n", c.status, c.name, c.detail));
    }
    s.push('\n');
    s.push_str(&format!(
        "{:<12} {:<6} {:<10} {:<10} {:<8} {}\n",
        "host", "found", "replace", "rewrite", "mcp", "recommended"
    ));
    for h in &rep.hosts {
        s.push_str(&format!(
            "{:<12} {:<6} {:<10} {:<10} {:<8} {}\n",
            h.name,
            if h.detected { "yes" } else { "no" },
            h.replace_output,
            h.rewrite_input,
            h.mcp,
            h.recommended
        ));
        if !h.version.is_empty() {
            s.push_str(&format!("{:<12}        version: {}\n", "", h.version));
        }
    }
    if rep.stats_records > 0 {
        s.push_str(&format!(
            "\n本地统计: {} 条，节省 {} tokens（{:.1}%）\n",
            rep.stats_records, rep.stats.saved, rep.stats.saved_pct
        ));
    }
    s
}
