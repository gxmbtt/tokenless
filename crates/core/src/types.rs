//! 内核公共类型：类别、压缩参数、事实表与压缩结果。

use std::collections::BTreeMap;
use std::time::Instant;

use crate::util::trim_fact;

/// 支持的输出类别。
pub const CLASS_TEST: &str = "test";
pub const CLASS_BUILD: &str = "build";
pub const CLASS_SEARCH_LIST: &str = "search-list";
pub const CLASS_GIT_STATUS: &str = "git-status";
pub const CLASS_GIT_LOG: &str = "git-log";
pub const CLASS_GIT_DIFF: &str = "git-diff";
pub const CLASS_JSON: &str = "json";
pub const CLASS_CSV: &str = "csv";
pub const CLASS_HTML: &str = "html";
pub const CLASS_LOG: &str = "log";
pub const CLASS_UNKNOWN: &str = "unknown";
/// 文件正文读取：不压缩（设计文档 1.2）。
pub const CLASS_FILE_READ: &str = "file-read";

/// 各类别在默认档下的压缩级别。
///
/// 白名单依据设计文档 5.4：高收益低风险类别默认 L2（可逆省略），
/// git status / git log / html 默认 L1（信息保持），未知类别不压缩。
pub fn class_default_level(class: &str) -> u8 {
    match class {
        CLASS_TEST | CLASS_BUILD | CLASS_SEARCH_LIST | CLASS_JSON | CLASS_CSV | CLASS_GIT_DIFF
        | CLASS_LOG => 2,
        CLASS_GIT_STATUS | CLASS_GIT_LOG | CLASS_HTML => 1,
        _ => 0,
    }
}

/// 单次压缩参数。
#[derive(Debug, Clone)]
pub struct Options {
    pub level: u8,
    pub max_lines: usize,
    pub max_items: usize,
    pub dedupe: bool,
    pub html_to_markdown: bool,
    pub exit_code: Option<i32>,
    pub has_stash: bool,
    pub deadline: Option<Instant>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            level: 2,
            max_lines: 200,
            max_items: 32,
            dedupe: true,
            html_to_markdown: false,
            exit_code: None,
            has_stash: false,
            deadline: None,
        }
    }
}

impl Options {
    /// 是否已超过本次处理的截止时间（超时即放行）。
    pub fn expired(&self) -> bool {
        match self.deadline {
            Some(d) => Instant::now() > d,
            None => false,
        }
    }
}

/// 记录“被压缩区域的要点”，用于恢复标记与守卫校验。
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub errors: Vec<String>,
    pub identifiers: Vec<String>,
    pub files: Vec<String>,
    pub notes: Vec<String>,
    pub counts: BTreeMap<String, i64>,
}

impl Facts {
    /// 追加错误行（去重、上限 20）。
    pub fn add_error(&mut self, line: &str) {
        let line = trim_fact(line);
        if line.is_empty() {
            return;
        }
        if self.errors.iter().any(|e| e == &line) {
            return;
        }
        if self.errors.len() < 20 {
            self.errors.push(line);
        }
    }

    /// 追加标识符（去重、上限 24）。
    pub fn add_id(&mut self, id: &str) {
        let id = trim_fact(id);
        if id.is_empty() || id.chars().count() > 80 {
            return;
        }
        if self.identifiers.iter().any(|e| e == &id) {
            return;
        }
        if self.identifiers.len() < 24 {
            self.identifiers.push(id);
        }
    }

    /// 追加文件位置（去重、上限 16）。
    pub fn add_file(&mut self, p: &str) {
        let p = trim_fact(p);
        if p.is_empty() || p.chars().count() > 160 {
            return;
        }
        if self.files.iter().any(|e| e == &p) {
            return;
        }
        if self.files.len() < 16 {
            self.files.push(p);
        }
    }

    /// 累加计数。
    pub fn count(&mut self, key: &str, n: i64) {
        *self.counts.entry(key.to_string()).or_insert(0) += n;
    }
}

/// 压缩后的文本与统计。
#[derive(Debug, Clone, Default)]
pub struct CompressResult {
    pub text: String,
    pub facts: Facts,
    pub total_lines: usize,
    pub kept_lines: usize,
    pub removed_lines: usize,
    pub truncated: bool,
    pub level: u8,
}

impl CompressResult {
    /// 只带原文的 L1 结果（不压缩内容）。
    pub fn passthrough(text: String) -> Self {
        let total = text.lines().count();
        Self {
            text,
            total_lines: total,
            kept_lines: total,
            ..Default::default()
        }
    }
}
