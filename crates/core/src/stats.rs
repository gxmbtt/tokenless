//! 本地统计（JSONL 追加）与会话级重跑检测。
//!
//! 只写本地文件，无网络、无遥测；文件权限 0600。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::timeutil::{format_rfc3339, now_unix};
use crate::tokens::{round1, round2};

/// 一次处理记录。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub ts: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub event: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class: String,
    #[serde(default)]
    pub level: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(default)]
    pub action: String,
    #[serde(default, rename = "tb")]
    pub tokens_before: usize,
    #[serde(default, rename = "ta")]
    pub tokens_after: usize,
    #[serde(default, rename = "pct")]
    pub saved_pct: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub guard: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stash: String,
    #[serde(default, rename = "ms")]
    pub latency_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lines: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tag: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shadow: bool,
    /// 输入是否被 1MB 硬闸门截断（统计口径：tb/ta 只针对实际处理的部分）。
    #[serde(default, rename = "trunc", skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// 原始输入字节数（截断时用于说明规模）。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 统计文件。
#[derive(Debug, Clone)]
pub struct Store {
    pub path: PathBuf,
    pub session_dir: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf, session_dir: PathBuf) -> Self {
        Self { path, session_dir }
    }

    /// 追加一条记录。
    pub fn append(&self, mut r: Record) -> std::io::Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if r.ts.is_empty() {
            r.ts = format_rfc3339(now_unix());
        }
        let mut line = serde_json::to_vec(&r).unwrap_or_default();
        line.push(b'\n');
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        file.write_all(&line)
    }

    /// 读取全部记录（跳过损坏行）。
    pub fn records(&self) -> std::io::Result<Vec<Record>> {
        let body = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&body);
        let mut out = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(r) = serde_json::from_str::<Record>(line) {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// 判断同一会话内该命令是否在最近 window 条记录中被替换过。
    pub fn seen_recently(&self, session: &str, cmd_hash: &str, window: usize) -> bool {
        if self.session_dir.as_os_str().is_empty() || session.is_empty() || window == 0 {
            return false;
        }
        let Ok(state) = self.read_session(session) else {
            return false;
        };
        let n = state.entries.len();
        let start = n.saturating_sub(window);
        state.entries[start..]
            .iter()
            .any(|e| e.cmd == cmd_hash && e.replaced)
    }

    /// 记录一次命令执行（最多保留 20 条）。
    pub fn note_command(&self, session: &str, cmd_hash: &str, replaced: bool) {
        if self.session_dir.as_os_str().is_empty() || session.is_empty() || cmd_hash.is_empty() {
            return;
        }
        let mut state = self.read_session(session).unwrap_or_default();
        state.entries.push(SessEntry {
            cmd: cmd_hash.to_string(),
            ts: now_unix(),
            replaced,
        });
        if state.entries.len() > 20 {
            let drop = state.entries.len() - 20;
            state.entries.drain(..drop);
        }
        let _ = self.write_session(session, &state);
    }

    fn session_file(&self, session: &str) -> PathBuf {
        let sum = Sha256::digest(session.as_bytes());
        self.session_dir.join(format!("{}.json", hex16(&sum[..8])))
    }

    fn read_session(&self, session: &str) -> std::io::Result<SessState> {
        let body = fs::read(self.session_file(session))?;
        serde_json::from_slice(&body).map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn write_session(&self, session: &str, state: &SessState) -> std::io::Result<()> {
        fs::create_dir_all(&self.session_dir)?;
        let body = serde_json::to_vec(state).unwrap_or_default();
        let target = self.session_file(session);
        let dir = target.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(format!(
            ".sess-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis()
        ));
        {
            let mut file = fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            file.write_all(&body)?;
        }
        fs::rename(&tmp, &target)
    }
}

fn hex16(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessEntry {
    #[serde(default)]
    cmd: String,
    #[serde(default)]
    ts: i64,
    #[serde(default)]
    replaced: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessState {
    #[serde(default)]
    entries: Vec<SessEntry>,
}

/// 按类别聚合的统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClassStat {
    pub count: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub saved: i64,
    pub saved_pct: f64,
}

/// 按宿主聚合的统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostStat {
    pub count: usize,
    pub saved: i64,
}

/// 总览。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    pub count: usize,
    pub replaced: usize,
    pub passed: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub saved: i64,
    pub saved_pct: f64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    pub latency_p99_ms: f64,
    pub by_class: BTreeMap<String, ClassStat>,
    pub by_host: BTreeMap<String, HostStat>,
}

/// 汇总记录。`tag` 非空时只统计该 tag。
pub fn summarize(records: &[Record], tag: &str) -> Summary {
    let mut sum = Summary::default();
    let mut lat: Vec<f64> = Vec::new();
    for r in records {
        if !tag.is_empty() && r.tag != tag {
            continue;
        }
        sum.count += 1;
        if r.action == "replace" {
            sum.replaced += 1;
        } else {
            sum.passed += 1;
        }
        // 延迟统计要把 pass 也算进来：pass 往往是“压缩跑到一半才放弃”，
        // 漏掉它会让 summary 只看得到成功路径，掩盖最坏延迟。
        lat.push(r.latency_ms);
        if r.action == "pass" && !r.shadow {
            // pass 记录不参与节省计算，仅计数。
            continue;
        }
        let before = r.tokens_before;
        let after = r.tokens_after;
        sum.tokens_before += before;
        sum.tokens_after += after;
        let cs = sum.by_class.entry(r.class.clone()).or_default();
        cs.count += 1;
        cs.tokens_before += before;
        cs.tokens_after += after;
        cs.saved += before as i64 - after as i64;
        let hs = sum.by_host.entry(r.host.clone()).or_default();
        hs.count += 1;
        hs.saved += before as i64 - after as i64;
    }
    sum.saved = sum.tokens_before as i64 - sum.tokens_after as i64;
    if sum.tokens_before > 0 {
        sum.saved_pct = round1(sum.saved as f64 / sum.tokens_before as f64 * 100.0);
    }
    for cs in sum.by_class.values_mut() {
        if cs.tokens_before > 0 {
            cs.saved_pct = round1(cs.saved as f64 / cs.tokens_before as f64 * 100.0);
        }
    }
    if !lat.is_empty() {
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        sum.latency_p50_ms = round2(percentile(&lat, 50.0));
        sum.latency_p95_ms = round2(percentile(&lat, 95.0));
        sum.latency_p99_ms = round2(percentile(&lat, 99.0));
    }
    sum
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let mut idx = (p / 100.0 * sorted.len() as f64) as usize;
    if idx >= sorted.len() {
        idx = sorted.len() - 1;
    }
    sorted[idx]
}

/// 计算命令指纹（去空白 + sha256 前 16 位）。
pub fn cmd_hash(cmd: &str) -> String {
    let normalized = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let sum = Sha256::digest(normalized.as_bytes());
    hex16(&sum[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_counts_replacements_only() {
        let recs = vec![
            Record {
                action: "replace".into(),
                class: "test".into(),
                host: "claude-code".into(),
                tokens_before: 1000,
                tokens_after: 200,
                saved_pct: 80.0,
                latency_ms: 2.0,
                ..Default::default()
            },
            Record {
                action: "pass".into(),
                class: "unknown".into(),
                tokens_before: 500,
                tokens_after: 500,
                latency_ms: 1.0,
                ..Default::default()
            },
        ];
        let s = summarize(&recs, "");
        assert_eq!(s.count, 2);
        assert_eq!(s.replaced, 1);
        assert_eq!(s.passed, 1);
        assert_eq!(s.tokens_before, 1000);
        assert_eq!(s.saved, 800);
        assert!((s.saved_pct - 80.0).abs() < 0.01);
    }

    #[test]
    fn cmd_hash_is_stable() {
        assert_eq!(cmd_hash("pytest   -q"), cmd_hash("pytest -q"));
        assert_eq!(cmd_hash("pytest -q").len(), 16);
    }
}
