//! 不变量守卫：错误行、标识符、JSON 合法性与 UTF-8 安全。
//!
//! 校验对象是“真正会被模型看到的内容 + 恢复标记里的 facts”，而不是内核内部
//! 暂存的信息 —— 否则等于自欺欺人。

use serde_json::Value;

use crate::types::*;
use crate::util::*;

/// 守卫校验结果。
#[derive(Debug, Clone)]
pub struct GuardResult {
    pub ok: bool,
    pub reason: String,
    pub text: String,
    pub facts: Facts,
}

fn guard_fail(reason: &str) -> GuardResult {
    GuardResult {
        ok: false,
        reason: reason.to_string(),
        text: String::new(),
        facts: Facts::default(),
    }
}

/// 校验不变量。返回的 `text` 可能已补回被丢弃的错误行。
pub fn guard(class: &str, original: &str, compressed: &str, facts: Facts, _level: u8) -> GuardResult {
    if compressed.trim().is_empty() {
        return guard_fail("empty_output");
    }
    if class == CLASS_JSON
        && serde_json::from_str::<Value>(original).is_ok()
        && serde_json::from_str::<Value>(compressed).is_err()
    {
        return guard_fail("invalid_json");
    }
    let mut res = GuardResult {
        ok: true,
        reason: "pass".to_string(),
        text: compressed.to_string(),
        facts,
    };

    let hay = format!("{}\n{}", compressed, render_facts(&res.facts));
    let mut missing: Vec<String> = Vec::with_capacity(8);
    let mut seen: Vec<String> = Vec::new();
    for line in scan_lines(original) {
        // 进度行与“逐条用例通过”行不可能是错误行：先零正则排除。
        if looks_like_progress(line) || is_pass_test_line(line) {
            continue;
        }
        if !is_important_re(line) {
            continue;
        }
        let key = coverage_key(&line);
        if key.is_empty() || seen.iter().any(|s| s == &key) {
            continue;
        }
        if hay.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        missing.push(key);
    }
    if missing.len() > 20 {
        return guard_fail("error_lines_dropped");
    }
    if !missing.is_empty() {
        let mut text = String::from(compressed);
        text.push_str("\n[tokenless] preserved errors:\n");
        for m in &missing {
            text.push_str(m);
            text.push('\n');
            res.facts.add_error(m);
        }
        res.text = text.trim_end_matches('\n').to_string();
    }

    // 标识符：原文里出现、压缩后正文里没有的，必须进 facts。
    //
    // 例外：当压缩结果里带有显式省略标记（`… omitted …` / `_tokenless_omitted` /
    // `# tokenless:`）时，省略是“明示且可逆”的（stash 里能取回），不再要求逐个
    // 标识符都出现在 facts 里 —— 否则 200 条 JSON 记录会直接判定失败，
    // 让最该省的地方反而放行。没有省略标记却丢标识符，才是真正的静默信息丢失。
    let explicit_omission = compressed.contains('…')
        || compressed.contains("_tokenless_omitted")
        || compressed.contains("# tokenless:");
    if !explicit_omission {
        let facts_text = render_facts(&res.facts);
        let mut missing_ids = 0usize;
        for id in unique_identifiers(original) {
            if id.is_empty() || res.text.contains(&id) || facts_text.contains(&id) {
                continue;
            }
            missing_ids += 1;
            if missing_ids > 12 {
                return guard_fail("identifiers_dropped");
            }
            res.facts.add_id(&id);
        }
    }
    res
}

fn coverage_key(line: &str) -> String {
    let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&joined, 120)
}

/// 错误行校验的扫描窗口。
///
/// 小输入（≤256KB，绝大多数工具输出）整段逐行校验；大输入只看头尾各 64KB。
/// 原因：1MB 级输入上逐行正则会把拦截延迟推过 p99 预算，而大输入的错误行
/// 已经被分类压缩阶段收集进 facts 并写入恢复标记；这里再对头尾做一次独立校验，
/// 覆盖“尾部摘要 + 头部报错”这两种真实分布。
const DEEP_SCAN_LIMIT: usize = 256 * 1024;
const EDGE_SCAN: usize = 64 * 1024;

fn scan_lines(original: &str) -> Box<dyn Iterator<Item = &str> + '_> {
    if original.len() <= DEEP_SCAN_LIMIT {
        return Box::new(original.lines());
    }
    let head = prefix(original, EDGE_SCAN);
    let tail = suffix(original, EDGE_SCAN);
    Box::new(head.lines().chain(tail.lines()))
}

fn prefix(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn suffix(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut start = s.len() - n;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn unique_identifiers(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(16);
    for id in extract_ids(s) {
        if out.iter().any(|e| e == &id) {
            continue;
        }
        out.push(id);
        if out.len() >= 300 {
            break;
        }
    }
    out
}

/// 生成恢复标记里的 facts 行。内容有上限，避免标记自身变成噪音。
pub fn render_facts(f: &Facts) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(6);
    if !f.counts.is_empty() {
        for (k, n) in &f.counts {
            if *n > 0 {
                parts.push(format!("{k}={n}"));
            }
        }
    }
    if !f.files.is_empty() {
        let mut files: Vec<String> = f.files.clone();
        if files.len() > 4 {
            files.truncate(4);
            files.push("…".to_string());
        }
        parts.push(format!("files={}", files.join(", ")));
    }
    if !f.identifiers.is_empty() {
        let mut ids: Vec<String> = f.identifiers.clone();
        if ids.len() > 5 {
            ids.truncate(5);
            ids.push("…".to_string());
        }
        parts.push(format!("ids={}", ids.join(",")));
    }
    if !f.errors.is_empty() {
        let errs: Vec<String> = f
            .errors
            .iter()
            .take(2)
            .map(|e| truncate_chars(e, 70))
            .collect();
        parts.push(format!("errors={}", errs.join(" | ")));
    }
    if parts.is_empty() {
        return String::new();
    }
    truncate_chars(&format!("facts: {}", parts.join(" · ")), 260)
}

/// facts 行的 token 估算（用于“标记成本”门控）。
pub fn estimate_facts(f: &Facts) -> usize {
    crate::tokens::estimate(&render_facts(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_error_lines() {
        let original = format!(
            "start\n{}\nERROR failed to connect db\nend\n",
            "INFO ok\n".repeat(300)
        );
        let compressed = "start\nend\n";
        let res = guard(CLASS_LOG, &original, compressed, Facts::default(), 2);
        assert!(res.ok);
        assert!(res.text.contains("ERROR failed to connect db"));
    }

    #[test]
    fn rejects_invalid_json() {
        let res = guard(CLASS_JSON, r#"{"a":1}"#, "not json", Facts::default(), 2);
        assert!(!res.ok);
        assert_eq!(res.reason, "invalid_json");
    }
}
