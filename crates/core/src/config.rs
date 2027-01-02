//! 配置加载与路径约定。
//!
//! 配置默认是 TOML；以 `{` 开头时按 JSON 解析。未知键只记录 warning，不阻断运行。
//! 缺失配置文件即使用默认值。

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

/// 硬闸门与超时。
#[derive(Debug, Clone)]
pub struct FailOpen {
    pub enabled: bool,
    pub max_input_bytes: usize,
    pub timeout_ms: u64,
}

/// 压缩策略与净收益门控。
#[derive(Debug, Clone)]
pub struct Policy {
    pub level_max: u8,
    pub net_win_min_tokens: usize,
    pub min_saved_pct: f64,
    pub pass_through_under_tokens: usize,
    pub compress_file_reads: bool,
    pub protect_patterns: Vec<String>,
    pub disabled_classes: Vec<String>,
}

/// 变换参数。
#[derive(Debug, Clone)]
pub struct CompressCfg {
    pub max_lines: usize,
    pub max_items: usize,
    pub dedupe: bool,
    pub rerun_window: usize,
    pub html_to_markdown: bool,
}

/// 可逆存储。
#[derive(Debug, Clone)]
pub struct StashCfg {
    pub enabled: bool,
    pub ttl_hours: u64,
    pub max_bytes: u64,
}

/// 本地统计。
#[derive(Debug, Clone)]
pub struct StatsCfg {
    pub enabled: bool,
}

/// 全局开关。
#[derive(Debug, Clone)]
pub struct General {
    pub enabled: bool,
    pub shadow: bool,
    pub tag: String,
}

/// 单个宿主的能力覆盖。
#[derive(Debug, Clone, Default)]
pub struct HostCaps {
    pub replace_output: bool,
    pub rewrite_input: bool,
    pub mcp: bool,
}

/// 内核完整配置。
#[derive(Debug, Clone)]
pub struct Config {
    pub general: General,
    pub fail_open: FailOpen,
    pub policy: Policy,
    pub compress: CompressCfg,
    pub stash: StashCfg,
    pub stats: StatsCfg,
    pub hosts: BTreeMap<String, HostCaps>,
    /// 未知配置键，供 doctor 展示。
    pub warnings: Vec<String>,
    /// 实际加载的配置文件路径（可能不存在）。
    pub path: String,
}

impl Default for Config {
    /// 默认档 = 信息保持 + 可逆省略（L1/L2）。
    fn default() -> Self {
        // 宿主能力只有一份来源：hosts.rs 的注册表。默认配置直接沿用，
        // 避免 `replace_output` 之类的字段在两张表里各说各话。
        let mut hosts = BTreeMap::new();
        for h in crate::hosts::HOSTS {
            hosts.insert(
                h.name.to_string(),
                HostCaps {
                    replace_output: h.replace_output,
                    rewrite_input: h.rewrite_input,
                    mcp: h.mcp,
                },
            );
        }
        let mut cfg = Self {
            general: General {
                enabled: true,
                shadow: false,
                tag: String::new(),
            },
            fail_open: FailOpen {
                enabled: true,
                max_input_bytes: 1 << 20,
                timeout_ms: 50,
            },
            policy: Policy {
                level_max: 2,
                net_win_min_tokens: 24,
                min_saved_pct: 15.0,
                pass_through_under_tokens: 400,
                compress_file_reads: false,
                protect_patterns: vec![
                    "secret".to_string(),
                    "token".to_string(),
                    "password".to_string(),
                    "passwd".to_string(),
                    "AKIA".to_string(),
                    "BEGIN PRIVATE KEY".to_string(),
                    "api_key".to_string(),
                    "apikey".to_string(),
                ],
                disabled_classes: Vec::new(),
            },
            compress: CompressCfg {
                max_lines: 200,
                max_items: 32,
                dedupe: true,
                rerun_window: 3,
                html_to_markdown: false,
            },
            stash: StashCfg {
                enabled: true,
                ttl_hours: 24,
                max_bytes: 4 << 20,
            },
            stats: StatsCfg { enabled: true },
            hosts,
            warnings: Vec::new(),
            path: String::new(),
        };
        // 慢速环境（CI、Wine/模拟器、低配机器）可以放宽硬超时；默认仍是 50ms。
        // 只会放宽、不会收紧到 5ms 以下，避免误配成“永远 pass”。
        if let Ok(v) = env::var("TOKENLESS_TIMEOUT_MS") {
            if let Ok(ms) = v.trim().parse::<u64>() {
                cfg.fail_open.timeout_ms = ms.max(5);
            }
        }
        cfg
    }
}

/// 读取配置。`path` 为空时使用默认路径；文件不存在返回默认配置（非错误）。
pub fn load(path: &str) -> Result<Config, String> {
    let mut cfg = Config::default();
    let path = if path.trim().is_empty() {
        config_path()
    } else {
        PathBuf::from(path)
    };
    cfg.path = path.to_string_lossy().to_string();
    let body = match std::fs::read_to_string(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') {
        let parsed: JsonValue =
            serde_json::from_str(&body).map_err(|e| format!("{}: {e}", path.display()))?;
        cfg.apply(&json_to_toml(&parsed));
        return Ok(cfg);
    }
    let doc: TomlValue = toml::from_str(&body).map_err(|e| format!("{}: {e}", path.display()))?;
    cfg.apply(&doc);
    Ok(cfg)
}

fn json_to_toml(v: &JsonValue) -> TomlValue {
    match v {
        JsonValue::Null => TomlValue::String(String::new()),
        JsonValue::Bool(b) => TomlValue::Boolean(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                TomlValue::Integer(i)
            } else {
                TomlValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => TomlValue::String(s.clone()),
        JsonValue::Array(items) => TomlValue::Array(items.iter().map(json_to_toml).collect()),
        JsonValue::Object(map) => {
            let mut out = toml::map::Map::new();
            for (k, val) in map {
                out.insert(k.clone(), json_to_toml(val));
            }
            TomlValue::Table(out)
        }
    }
}

impl Config {
    fn apply(&mut self, doc: &TomlValue) {
        let Some(table) = doc.as_table() else {
            return;
        };
        for (section, value) in table {
            match section.as_str() {
                "general" => {
                    if let Some(kv) = value.as_table() {
                        self.general.enabled = g_bool(kv, "enabled", self.general.enabled);
                        self.general.shadow = g_bool(kv, "shadow", self.general.shadow);
                        self.general.tag = g_string(kv, "tag", &self.general.tag);
                    }
                }
                "fail_open" => {
                    if let Some(kv) = value.as_table() {
                        self.fail_open.enabled = g_bool(kv, "enabled", self.fail_open.enabled);
                        self.fail_open.max_input_bytes =
                            g_usize(kv, "max_input_bytes", self.fail_open.max_input_bytes);
                        self.fail_open.timeout_ms =
                            g_usize(kv, "timeout_ms", self.fail_open.timeout_ms as usize) as u64;
                    }
                }
                "policy" => {
                    if let Some(kv) = value.as_table() {
                        self.policy.level_max = g_usize(kv, "level_max", self.policy.level_max as usize)
                            as u8;
                        self.policy.net_win_min_tokens =
                            g_usize(kv, "net_win_min_tokens", self.policy.net_win_min_tokens);
                        self.policy.min_saved_pct =
                            g_float(kv, "min_saved_pct", self.policy.min_saved_pct);
                        self.policy.pass_through_under_tokens = g_usize(
                            kv,
                            "pass_through_under_tokens",
                            self.policy.pass_through_under_tokens,
                        );
                        self.policy.compress_file_reads =
                            g_bool(kv, "compress_file_reads", self.policy.compress_file_reads);
                        self.policy.protect_patterns =
                            g_strings(kv, "protect_patterns", &self.policy.protect_patterns);
                        self.policy.disabled_classes =
                            g_strings(kv, "disabled_classes", &self.policy.disabled_classes);
                    }
                }
                "compress" => {
                    if let Some(kv) = value.as_table() {
                        self.compress.max_lines = g_usize(kv, "max_lines", self.compress.max_lines);
                        self.compress.max_items = g_usize(kv, "max_items", self.compress.max_items);
                        self.compress.dedupe = g_bool(kv, "dedupe", self.compress.dedupe);
                        self.compress.rerun_window =
                            g_usize(kv, "rerun_window", self.compress.rerun_window);
                        self.compress.html_to_markdown =
                            g_bool(kv, "html_to_markdown", self.compress.html_to_markdown);
                    }
                }
                "stash" => {
                    if let Some(kv) = value.as_table() {
                        self.stash.enabled = g_bool(kv, "enabled", self.stash.enabled);
                        self.stash.ttl_hours =
                            g_usize(kv, "ttl_hours", self.stash.ttl_hours as usize) as u64;
                        self.stash.max_bytes =
                            g_usize(kv, "max_bytes", self.stash.max_bytes as usize) as u64;
                    }
                }
                "stats" => {
                    if let Some(kv) = value.as_table() {
                        self.stats.enabled = g_bool(kv, "enabled", self.stats.enabled);
                    }
                }
                "host" => {
                    // TOML 的 [host.claude-code] 会解析成嵌套表。
                    if let Some(t) = value.as_table() {
                        for (name, caps) in t {
                            let entry = self.hosts.entry(name.clone()).or_default();
                            if let Some(kv) = caps.as_table() {
                                entry.replace_output =
                                    g_bool(kv, "replace_output", entry.replace_output);
                                entry.rewrite_input =
                                    g_bool(kv, "rewrite_input", entry.rewrite_input);
                                entry.mcp = g_bool(kv, "mcp", entry.mcp);
                            }
                        }
                    }
                }
                other => self.warnings.push(format!("unknown section: {other}")),
            }
        }
        // 合法性收敛，避免配置把内核带进危险区间。
        self.fail_open.max_input_bytes = self.fail_open.max_input_bytes.max(4096);
        self.fail_open.timeout_ms = self.fail_open.timeout_ms.max(5);
        if self.policy.level_max > 4 {
            self.policy.level_max = 2;
        }
        self.compress.max_lines = self.compress.max_lines.max(20);
        self.compress.max_items = self.compress.max_items.max(4);
    }

    /// 该类别是否被配置禁用。
    pub fn class_disabled(&self, class: &str) -> bool {
        self.policy.disabled_classes.iter().any(|c| c == class)
    }
}

fn g_bool(t: &toml::map::Map<String, TomlValue>, key: &str, def: bool) -> bool {
    t.get(key).and_then(|v| v.as_bool()).unwrap_or(def)
}

fn g_string(t: &toml::map::Map<String, TomlValue>, key: &str, def: &str) -> String {
    t.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| def.to_string())
}

fn g_usize(t: &toml::map::Map<String, TomlValue>, key: &str, def: usize) -> usize {
    match t.get(key) {
        Some(TomlValue::Integer(i)) if *i >= 0 => *i as usize,
        Some(TomlValue::Float(f)) if *f >= 0.0 => *f as usize,
        _ => def,
    }
}

fn g_float(t: &toml::map::Map<String, TomlValue>, key: &str, def: f64) -> f64 {
    match t.get(key) {
        Some(TomlValue::Float(f)) => *f,
        Some(TomlValue::Integer(i)) => *i as f64,
        _ => def,
    }
}

fn g_strings(t: &toml::map::Map<String, TomlValue>, key: &str, def: &[String]) -> Vec<String> {
    match t.get(key) {
        Some(TomlValue::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => def.to_vec(),
    }
}

/// 数据目录（stash/stats 的根）。
pub fn home() -> PathBuf {
    if let Ok(v) = env::var("TOKENLESS_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if cfg!(windows) {
        if let Ok(v) = env::var("LOCALAPPDATA") {
            if !v.is_empty() {
                return PathBuf::from(v).join("tokenless");
            }
        }
    }
    if let Ok(v) = env::var("XDG_DATA_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v).join("tokenless");
        }
    }
    match user_home() {
        Some(h) => h.join(".local").join("share").join("tokenless"),
        None => env::temp_dir().join("tokenless"),
    }
}

fn user_home() -> Option<PathBuf> {
    if cfg!(windows) {
        env::var("USERPROFILE").ok().map(PathBuf::from)
    } else {
        env::var("HOME").ok().map(PathBuf::from)
    }
}

/// 默认配置文件路径。
pub fn config_path() -> PathBuf {
    if let Ok(v) = env::var("TOKENLESS_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(v) = env::var("XDG_CONFIG_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v).join("tokenless").join("config.toml");
        }
    }
    match user_home() {
        Some(h) => h.join(".config").join("tokenless").join("config.toml"),
        None => env::temp_dir().join("tokenless-config.toml"),
    }
}

/// 本地统计 JSONL 路径。
pub fn stats_path() -> PathBuf {
    home().join("stats.jsonl")
}

/// 可逆存储目录。
pub fn stash_dir() -> PathBuf {
    home().join("stash")
}

/// 会话状态目录（重跑检测）。
pub fn session_dir() -> PathBuf {
    home().join("sessions")
}

/// 运行时一键关闭（灰度/回滚用）。
pub fn disabled_by_env() -> bool {
    match env::var("TOKENLESS_DISABLE") {
        Ok(v) => matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.policy.level_max, 2);
        assert!(cfg.hosts["claude-code"].replace_output);
        assert!(!cfg.hosts["codex"].replace_output);
        // OpenClaw 只有 MCP 通道，不能替换输出（与 hosts.rs 的声明一致）。
        assert!(!cfg.hosts["openclaw"].replace_output);
    }

    #[test]
    fn host_defaults_match_registry() {
        let cfg = Config::default();
        for name in crate::hosts::names() {
            let h = crate::hosts::get(&name).expect("registry 里的宿主都要能取到");
            let e = crate::hosts::effective(&cfg, h.clone());
            assert_eq!(e.replace_output, h.replace_output, "host={name} replace_output");
            assert_eq!(e.rewrite_input, h.rewrite_input, "host={name} rewrite_input");
            assert_eq!(e.mcp, h.mcp, "host={name} mcp");
        }
    }

    #[test]
    fn parse_toml_override() {
        let dir = env::temp_dir().join(format!("tl-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        std::fs::write(
            &p,
            "[policy]\nlevel_max = 1\nmin_saved_pct = 30\nprotect_patterns = [\"secret\", \"token\"]\n\n[host.codex]\nreplace_output = true\n",
        )
        .unwrap();
        let cfg = load(&p.to_string_lossy()).unwrap();
        assert_eq!(cfg.policy.level_max, 1);
        assert_eq!(cfg.policy.min_saved_pct, 30.0);
        assert_eq!(cfg.policy.protect_patterns, vec!["secret", "token"]);
        assert!(cfg.hosts["codex"].replace_output);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
