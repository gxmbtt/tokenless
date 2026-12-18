//! Tokenless Hook Protocol v1 的请求/响应类型。
//!
//! 约定（设计文档 5.2）：
//! - 未知字段忽略；未知版本 v 直接 pass；
//! - action ∈ {pass, replace, rewrite_input}；
//! - 任何异常都输出 pass，进程退出码始终为 0。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERSION: u32 = 1;

pub const ACTION_PASS: &str = "pass";
pub const ACTION_REPLACE: &str = "replace";
pub const ACTION_REWRITE_INPUT: &str = "rewrite_input";

fn default_version() -> u32 {
    VERSION
}

/// 会话级预算。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default)]
    pub session_tokens_used: u64,
    #[serde(default)]
    pub context_limit: u64,
}

/// 归一化后的工具结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResultPayload {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub truncated: bool,
    /// 原始输出的真实字节数（宿主/快速解析已在本层截断时用，用于如实报告）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_bytes: Option<usize>,
    /// 宿主/快速解析是否已丢弃输出中段：此时 `text` 不是完整原文，
    /// 内核不能拿它做 stash/retrieve，也不能宣称“可恢复”。
    #[serde(default, skip_serializing_if = "is_false")]
    pub payload_truncated: bool,
}

impl ResultPayload {
    /// 合并 stdout/stderr 的借用版本：只有真的需要拼接时才分配。
    pub fn combined_view(&self) -> std::borrow::Cow<'_, str> {
        if !self.text.is_empty() && self.stdout.is_empty() && self.stderr.is_empty() {
            return std::borrow::Cow::Borrowed(&self.text);
        }
        std::borrow::Cow::Owned(self.combined())
    }

    /// 合并 stdout/stderr，保留退出码语义。
    pub fn combined(&self) -> String {
        if !self.text.is_empty() && self.stdout.is_empty() && self.stderr.is_empty() {
            return self.text.clone();
        }
        let mut out = self.stdout.clone();
        if !self.stderr.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&self.stderr);
        }
        if out.is_empty() {
            out = self.text.clone();
        }
        out
    }
}

/// 内核唯一输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default = "default_version")]
    pub v: u32,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub result: ResultPayload,
    #[serde(default)]
    pub caps: Vec<String>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub args: Option<Value>,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            v: VERSION,
            host: String::new(),
            event: String::new(),
            session_id: String::new(),
            tool: String::new(),
            cwd: String::new(),
            input: None,
            result: ResultPayload::default(),
            caps: Vec::new(),
            budget: Budget::default(),
            mode: String::new(),
            args: None,
        }
    }
}

impl Request {
    pub fn new(host: &str, event: &str, tool: &str, text: String) -> Self {
        Self {
            v: VERSION,
            host: host.to_string(),
            event: event.to_string(),
            tool: tool.to_string(),
            result: ResultPayload {
                text,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// 响应中可观测的压缩元信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub level: u8,
    #[serde(default)]
    pub tokens_before: usize,
    #[serde(default)]
    pub tokens_after: usize,
    #[serde(default)]
    pub saved_pct: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stash: String,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub guard: String,
    #[serde(default)]
    pub removed_lines: usize,
    #[serde(default)]
    pub kept_lines: usize,
    #[serde(default)]
    pub total_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub shadow: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes_total: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 内核唯一输出。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Response {
    #[serde(default = "default_version")]
    pub v: u32,
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<String>,
}

impl Response {
    pub fn pass() -> Self {
        Self {
            v: VERSION,
            action: ACTION_PASS.to_string(),
            ..Default::default()
        }
    }

    pub fn is_replace(&self) -> bool {
        self.action == ACTION_REPLACE && self.output.as_deref().is_some_and(|o| !o.is_empty())
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| br#"{"v":1,"action":"pass"}"#.to_vec())
    }
}

/// 解析请求；未知版本返回 None（调用方应 pass）。
pub fn parse(bytes: &[u8]) -> Option<Request> {
    let req: Request = serde_json::from_slice(bytes).ok()?;
    if req.v != VERSION {
        return None;
    }
    Some(req)
}
