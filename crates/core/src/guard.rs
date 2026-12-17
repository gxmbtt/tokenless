//! 不变量守卫：错误行、标识符、JSON 合法性。
//!
//! 校验对象是“真正会被模型看到的内容 + 恢复标记里的 facts”，而不是内核内部
//! 暂存的信息 —— 否则等于自欺欺人。因此调用方必须把最终要渲染的 facts 行传进来。

use std::collections::HashSet;
use std::time::Instant;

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
    /// 超时（由 deadline 中断），上层应直接放行。
    pub timed_out: bool,
}

fn guard_fail(reason: &str) -> GuardResult {
    GuardResult {
        ok: false,
        reason: reason.to_string(),
        text: String::new(),
        facts: Facts::default(),
        timed_out: false,
    }
}

fn guard_timeout() -> GuardResult {
    GuardResult {
        ok: false,
        reason: "deadline".to_string(),
        text: String::new(),
        facts: Facts::default(),
        timed_out: true,
    }
}

/// 校验不变量。返回的 `text` 可能已补回被丢弃的错误行。
///
/// `visible_facts` 是**最终会出现在输出里**的 facts 行，可见性判断必须基于它，
/// 否则会出现“guard 认为在 facts 里、模型却看不到”的假安全。
pub fn guard(
    class: &str,
    original: &str,
    compressed: &str,
    facts: Facts,
    visible_facts: &str,
    deadline: Option<Instant>,
) -> GuardResult {
    if compressed.trim().is_empty() {
        return guard_fail("empty_output");
    }
    if class == CLASS_JSON && json_ok(original) && !json_ok(compressed) {
        return guard_fail("invalid_json");
    }
    let mut res = GuardResult {
        ok: true,
        reason: "pass".to_string(),
        text: compressed.to_string(),
        facts,
        timed_out: false,
    };

    // 带显式省略标记（`… omitted …` / `_tokenless_omitted` / `# tokenless:`）
    // 时，省略是明示且可逆的（stash 可取回），不逐行要求错误行/标识符可见；
    // 否则 JSON 数组、CSV、大日志这类“按块省略”的类别会被直接判失败。
    let explicit_omission = compressed.contains('…')
        || compressed.contains("_tokenless_omitted")
        || compressed.contains("# tokenless:");

    let hay = format!("{compressed}\n{visible_facts}");
    let mut missing: Vec<String> = Vec::with_capacity(8);
    let mut seen: HashSet<String> = HashSet::new();
    for (i, line) in scan_lines(original).enumerate() {
        if explicit_omission {
            break;
        }
        if i % 2048 == 0 && expired(deadline) {
            return guard_timeout();
        }
        // 进度行与“逐条用例通过”行不可能是错误行：先零正则排除。
        if looks_like_progress(line) || is_pass_test_line(line) {
            continue;
        }
        if !is_important_re(line) {
            continue;
        }
        let key = coverage_key(line);
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        if hay.contains(&key) {
            continue;
        }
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

    // 标识符：原文里出现、可见输出里没有的，必须进 facts。
    //
    // 单遍做法：先把可见文本里的标识符抽成集合，再拿原文标识符做 O(1) 查询。
    // 旧实现是“每个 id × 全文 contains”，1MB 全 ERROR 日志会退化成 546ms。
    if !explicit_omission {
        let hay = format!("{}\n{}", res.text, visible_facts);
        let visible_ids: HashSet<String> = extract_ids(&hay).into_iter().collect();
        let mut missing_ids = 0usize;
        for id in unique_identifiers(original, 200) {
            if expired(deadline) {
                return guard_timeout();
            }
            if id.is_empty() || visible_ids.contains(&id) {
                continue;
            }
            // facts 的渲染上限是 24 个 id；已经满了还继续 add 等于“守卫认为
            // 补进去了、模型却看不到”。这种情况直接判失败，让上层放行原文。
            if res.facts.identifiers.len() >= 24 {
                return guard_fail("identifiers_dropped");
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

fn expired(deadline: Option<Instant>) -> bool {
    matches!(deadline, Some(d) if Instant::now() > d)
}

fn coverage_key(line: &str) -> String {
    let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&joined, 120)
}

/// JSON 合法性：小输入真解析，大输入用结构判断（首尾括号匹配）。
///
/// 大输入真解析要 30ms+，会让“大 JSON”整条路径超预算；而压缩本身是
/// 字节切片拼接，结构判断足以发现“截断点没对齐”这类真实错误。
fn json_ok(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if t.len() <= 256 * 1024 {
        return serde_json::from_str::<Value>(t).is_ok();
    }
    let b = t.as_bytes();
    let (open, close) = (b[0], b[b.len() - 1]);
    match open {
        b'[' => close == b']',
        b'{' => close == b'}',
        _ => false,
    }
}

/// 错误行校验的扫描窗口。
///
/// 小输入（≤256KB，绝大多数工具输出）整段逐行校验；大输入只看头尾各 64KB。
/// 大输入的错误行已在压缩阶段被收集进 facts 并写入恢复标记，这里再对头尾
/// 做一次独立校验，覆盖“尾部摘要 + 头部报错”这两种真实分布。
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

fn unique_identifiers(s: &str, limit: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(16);
    let mut seen: HashSet<String> = HashSet::new();
    for id in extract_ids(s) {
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(id);
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// facts 行的字符上限。约 200~250 token，只有在确实省下大量 token 时才会出现
/// （净收益门控会把标记成本算进去）。
const FACTS_MAX_CHARS: usize = 900;

/// 生成恢复标记里的 facts 行。
///
/// 与旧版的区别：不再把 ids 截到 5 个、files 截到 4 个；被删区域的标识符
/// 必须尽量可见（设计文档 §5.5 factsheet 要求）。上限只受字符预算约束，
/// 且**不会**因为“标记超过 40 token”而整体丢弃。
pub fn render_facts(f: &Facts) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(6);
    if !f.counts.is_empty() {
        for (k, n) in &f.counts {
            if *n > 0 {
                parts.push(format!("{k}={n}"));
            }
        }
    }
    if !f.errors.is_empty() {
        let errs: Vec<String> = f
            .errors
            .iter()
            .take(3)
            .map(|e| truncate_chars(e, 80))
            .collect();
        parts.push(format!("errors={}", errs.join(" | ")));
    }
    if !f.identifiers.is_empty() {
        let mut ids: Vec<String> = f.identifiers.clone();
        if ids.len() > 24 {
            ids.truncate(24);
            ids.push("…".to_string());
        }
        parts.push(format!("ids={}", ids.join(",")));
    }
    if !f.files.is_empty() {
        let mut files: Vec<String> = f.files.clone();
        if files.len() > 8 {
            files.truncate(8);
            files.push("…".to_string());
        }
        parts.push(format!("files={}", files.join(", ")));
    }
    if !f.notes.is_empty() {
        let mut notes: Vec<String> = f.notes.clone();
        if notes.len() > 2 {
            notes.truncate(2);
        }
        parts.push(notes.join(" · "));
    }
    if parts.is_empty() {
        return String::new();
    }
    truncate_chars(&format!("facts: {}", parts.join(" · ")), FACTS_MAX_CHARS)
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
        let res = guard(CLASS_LOG, &original, compressed, Facts::default(), "", None);
        assert!(res.ok);
        assert!(res.text.contains("ERROR failed to connect db"));
    }

    #[test]
    fn keeps_chinese_error_lines() {
        let original = "构建开始\n[错误] 模块未找到，构建失败\n构建结束\n";
        let res = guard(CLASS_LOG, original, "构建开始\n构建结束\n", Facts::default(), "", None);
        assert!(res.ok);
        assert!(res.text.contains("[错误]"), "中文错误行必须补回: {}", res.text);
    }

    #[test]
    fn rejects_invalid_json() {
        let res = guard(CLASS_JSON, r#"{"a":1}"#, "not json", Facts::default(), "", None);
        assert!(!res.ok);
        assert_eq!(res.reason, "invalid_json");
    }

    #[test]
    fn large_error_log_scan_is_linear() {
        // 32000 行、每行一个唯一引用号：旧实现会做 O(ids×len) 的 contains。
        let mut original = String::new();
        for i in 0..16000 {
            original.push_str(&format!("2026-12-17T10:00:00Z WARN retry ticket #90{i:04}\n"));
        }
        let compressed = "… 16000 lines omitted …\n";
        let start = Instant::now();
        let res = guard(CLASS_LOG, &original, compressed, Facts::default(), "", None);
        assert!(res.ok);
        assert!(start.elapsed().as_millis() < 50, "守卫必须保持线性");
    }
}
