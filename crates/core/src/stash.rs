//! 内容寻址的可逆存储。
//!
//! 约束（设计文档 5.5 / 9）：
//! - 内容寻址（sha256），单条上限默认 4MB，TTL 默认 24h，文件权限 0600；
//! - 命中敏感模式时先脱敏再落盘（此类条目无法逐字还原，`Entry.masked` 标记）；
//! - 读取只按 id 精确取，不做目录扫描。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::timeutil::{format_rfc3339, now_unix};

/// stash 元信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    pub created_at: String,
    #[serde(default)]
    pub created_unix: i64,
    pub bytes: usize,
    #[serde(default)]
    pub tokens: usize,
    #[serde(default)]
    pub masked: bool,
    #[serde(default)]
    pub pinned: bool,
}

/// stash 错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StashError {
    NotFound,
    Expired,
    TooLarge,
    BadId,
    Io,
}

impl std::fmt::Display for StashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            StashError::NotFound => "stash entry not found",
            StashError::Expired => "stash entry expired",
            StashError::TooLarge => "stash entry too large",
            StashError::BadId => "bad stash id",
            StashError::Io => "stash io error",
        };
        f.write_str(s)
    }
}

/// stash 存储实例。
pub struct Store {
    pub dir: PathBuf,
    pub ttl: i64,
    pub max_bytes: u64,
    /// 所有保护模式合成一条正则：8 条正则会在大输入上扫 8 遍。
    protect: Option<Regex>,
}

impl Store {
    /// 构造 Store。
    pub fn new(dir: PathBuf, ttl_secs: i64, max_bytes: u64, protect_patterns: &[String]) -> Self {
        let ttl = if ttl_secs <= 0 { 86_400 } else { ttl_secs };
        let max_bytes = if max_bytes == 0 { 4 << 20 } else { max_bytes };
        let mut names: Vec<String> = Vec::new();
        for p in protect_patterns {
            let p = p.trim();
            if !p.is_empty() {
                names.push(regex::escape(p));
            }
        }
        // 只脱敏“键 = 值”形态，避免把正文里的普通单词删掉。
        // 合成一条正则后，热路径只扫一遍。
        let protect = if names.is_empty() {
            None
        } else {
            Regex::new(&format!(
                r#"(?i)((?:{})\s*[:=]\s*)("?[^\s"]{{3,}}("?))"#,
                names.join("|")
            ))
            .ok()
        };
        Self {
            dir,
            ttl,
            max_bytes,
            protect,
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(&id[..2]).join(format!("{id}.gz"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(&id[..2]).join(format!("{id}.json"))
    }

    /// 写入原文并返回元信息。id 为内容哈希前 8 位。
    pub fn put(
        &self,
        text: &str,
        class: &str,
        tool: &str,
        host: &str,
        session: &str,
    ) -> Result<Entry, StashError> {
        if text.len() as u64 > self.max_bytes {
            return Err(StashError::TooLarge);
        }
        let mut masked = false;
        // 没有命中任何保护模式时直接借用原文：1MB 输出上能省掉一次整段拷贝。
        let mut payload: std::borrow::Cow<'_, str> = std::borrow::Cow::Borrowed(text);
        if let Some(re) = &self.protect {
            if re.is_match(text) {
                payload = re.replace_all(text, "${1}***");
                masked = true;
            }
        }
        let sum = Sha256::digest(payload.as_bytes());
        let id = hex8(&sum[..4]);
        let path = self.path(&id);
        if path.exists() {
            if let Ok(entry) = self.read_meta(&id) {
                return Ok(entry);
            }
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir).map_err(|_| StashError::Io)?;
        // 先写临时文件再改名，避免并发读到半截内容。
        let tmp = unique_tmp(dir, ".tmp-");
        {
            let file = fs::File::create(&tmp).map_err(|_| StashError::Io)?;
            restrict(&file);
            let mut encoder = GzEncoder::new(file, Compression::fast());
            encoder
                .write_all(payload.as_bytes())
                .map_err(|_| StashError::Io)?;
            encoder.finish().map_err(|_| StashError::Io)?;
        }
        fs::rename(&tmp, &path).map_err(|_| {
            let _ = fs::remove_file(&tmp);
            StashError::Io
        })?;
        let now = now_unix();
        let entry = Entry {
            id: id.clone(),
            class: class.to_string(),
            tool: tool.to_string(),
            host: host.to_string(),
            session: session.to_string(),
            created_at: format_rfc3339(now),
            created_unix: now,
            bytes: text.len(),
            tokens: 0,
            masked,
            pinned: false,
        };
        self.write_meta(&entry)?;
        Ok(entry)
    }

    /// 按 id 取回原文。
    pub fn get(&self, id: &str) -> Result<(String, Entry), StashError> {
        let id = id.trim();
        if !valid_id(id) {
            return Err(StashError::BadId);
        }
        let entry = self.read_meta(id).map_err(|_| StashError::NotFound)?;
        if self.ttl > 0 && now_unix() - entry.created_unix > self.ttl {
            return Err(StashError::Expired);
        }
        let file = fs::File::open(self.path(id)).map_err(|_| StashError::NotFound)?;
        let mut decoder = GzDecoder::new(file);
        let mut buf = Vec::new();
        Read::by_ref(&mut decoder)
            .take(self.max_bytes * 2)
            .read_to_end(&mut buf)
            .map_err(|_| StashError::Io)?;
        let text = String::from_utf8_lossy(&buf).to_string();
        Ok((text, entry))
    }

    /// 清理过期条目，返回删除数量。
    pub fn gc(&self) -> usize {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let cutoff = now_unix() - self.ttl;
        let mut removed = 0usize;
        for d in entries.flatten() {
            let sub = d.path();
            if !sub.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&sub) else {
                continue;
            };
            for f in files.flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if !name.ends_with(".json") {
                    continue;
                }
                let meta = match f.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                if modified < cutoff {
                    let id = name.trim_end_matches(".json").to_string();
                    let _ = fs::remove_file(f.path());
                    let _ = fs::remove_file(sub.join(format!("{id}.gz")));
                    removed += 1;
                }
            }
        }
        removed
    }

    fn write_meta(&self, e: &Entry) -> Result<(), StashError> {
        let body = serde_json::to_vec(e).map_err(|_| StashError::Io)?;
        let target = self.meta_path(&e.id);
        let dir = target.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir).map_err(|_| StashError::Io)?;
        let tmp = unique_tmp(dir, ".meta-");
        {
            let file = fs::File::create(&tmp).map_err(|_| StashError::Io)?;
            restrict(&file);
            let mut w = std::io::BufWriter::new(file);
            w.write_all(&body).map_err(|_| StashError::Io)?;
            w.flush().map_err(|_| StashError::Io)?;
        }
        fs::rename(&tmp, &target).map_err(|_| {
            let _ = fs::remove_file(&tmp);
            StashError::Io
        })
    }

    fn read_meta(&self, id: &str) -> Result<Entry, StashError> {
        let body = fs::read(self.meta_path(id)).map_err(|_| StashError::NotFound)?;
        serde_json::from_slice(&body).map_err(|_| StashError::Io)
    }
}

fn valid_id(id: &str) -> bool {
    let n = id.len();
    (8..=32).contains(&n) && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn hex8(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn unique_tmp(dir: &Path, prefix: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!(
        "{prefix}{}-{}-{}",
        std::process::id(),
        crate::timeutil::now_millis(),
        n
    ))
}

#[cfg(unix)]
fn restrict(file: &fs::File) {
    use std::os::unix::fs::PermissionsExt;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict(_file: &fs::File) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tl-stash-{}-{}",
            std::process::id(),
            crate::timeutil::now_millis()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_and_mask() {
        let dir = tmp_dir();
        let store = Store::new(dir.clone(), 3600, 1 << 20, &["password".to_string()]);
        let text = "普通内容 ✓\npassword = hunter2\n";
        let entry = store.put(text, "log", "Bash", "selftest", "s1").unwrap();
        assert!(entry.masked, "命中敏感键应标记 masked");
        let (got, meta) = store.get(&entry.id).unwrap();
        assert!(got.contains("password = ***"));
        assert!(got.contains("普通内容"));
        assert_eq!(meta.class, "log");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_id_rejected() {
        let dir = tmp_dir();
        let store = Store::new(dir.clone(), 3600, 1 << 20, &[]);
        assert_eq!(store.get("../etc/passwd").unwrap_err(), StashError::BadId);
        let _ = fs::remove_dir_all(&dir);
    }
}
