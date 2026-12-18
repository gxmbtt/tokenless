//! 不变量守卫：错误行、标识符、事实索引、JSON 合法性。
//!
//! 校验对象是“真正会被模型看到的内容 + 恢复标记里的事实”，而不是内核内部
//! 暂存的信息 —— 否则等于自欺欺人。因此守卫自己渲染 facts（与引擎使用同一
//! `render_facts`），再在**最终可见文本**上校验：
//!
//! * 错误/告警行：原文里出现过的重要行必须逐字可见，**不再因为存在省略标记就放行**；
//! * 标识符：原文字符串里的 SHA/UUID/工单号必须可见（缺失就补进索引）；
//! * 事实索引：索引里每条事实都必须在渲染结果里原样出现，否则判失败 -> 上层 pass。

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

/// 校验不变量。`facts` 可以带事实索引；缺失的事实会被**补进索引**并以最终
/// 渲染结果为准复核，补不进去（超预算）就判失败让上层放行原文。
pub fn guard(
    class: &str,
    original: &str,
    compressed: &str,
    facts: Facts,
    budget: usize,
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
    let mut ledger = Ledger::from_vec(std::mem::take(&mut res.facts.index), budget);

    // ---- 1. 错误/告警行 ----
    //
    // 行级校验只对“行式输出”有意义：JSON 的完整性由记录字段索引 + 合法性检查
    // 保证，逐行找 `"error"` 只会把正常字段误判成错误行。
    let mut coverage: HashSet<String> = HashSet::new();
    for line in compressed.lines() {
        coverage.insert(coverage_key(line));
    }
    // 错误行在压缩阶段已经登记到 facts.errors（省略区同样会登记），这里只补它；
    // 不再逐条清洗几百 KB 的事实索引——那是 1MB 检索列表上的最大单笔浪费。
    for e in &res.facts.errors {
        coverage.insert(coverage_key(e));
    }
    if class != CLASS_JSON {
        let mut checked = 0usize;
        let mut missing = 0usize;
        for line in scan_lines(original) {
            if checked >= MAX_LINE_CHECKS {
                break;
            }
            if checked % 1024 == 0 && expired(deadline) {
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
            if key.is_empty() {
                continue;
            }
            checked += 1;
            if coverage.contains(&key) {
                continue;
            }
            // 补进索引（最终可见），摘要只保留前 20 条。
            ledger.push(line);
            res.facts.add_error(line);
            missing += 1;
            if missing > MAX_ERROR_REPAIR {
                return guard_fail("error_lines_dropped");
            }
        }
    }

    // ---- 2. 标识符 ----
    //
    // 单遍做法：先把可见文本里的标识符抽成集合，再拿原文标识符做 O(1) 查询。
    // 旧实现是“每个 id × 全文 contains”，1MB 全 ERROR 日志会退化成 546ms。
    let mut visible: HashSet<String> = HashSet::new();
    scan_ids(compressed, |id| {
        visible.insert(id.to_string());
    });
    for item in ledger.items() {
        scan_ids(item, |id| {
            visible.insert(id.to_string());
        });
    }
    for id in &res.facts.identifiers {
        visible.insert(id.clone());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut repaired = 0usize;
    let mut stop = false;
    let mut visited = 0usize;
    scan_ids(original, |id| {
        if stop {
            return;
        }
        visited += 1;
        if visited % 2048 == 0 && expired(deadline) {
            stop = true;
            return;
        }
        if !seen.insert(id.to_string()) {
            return;
        }
        if visible.contains(id) {
            return;
        }
        ledger.push(id);
        res.facts.add_id(id);
        repaired += 1;
        if repaired > MAX_ID_REPAIR {
            stop = true;
        }
    });
    if repaired > MAX_ID_REPAIR {
        return guard_fail("identifiers_dropped");
    }
    if expired(deadline) && visited >= 2048 {
        return guard_timeout();
    }

    if ledger.overflow {
        return guard_fail("fact_budget");
    }
    res.facts.index = ledger.into_vec();

    // ---- 3. 最终可见性复核 ----
    //
    // 渲染结果就是引擎将要写进标记的内容；索引里每条事实都必须在里面原样出现，
    // 否则模型看不到 —— 直接失败，让上层放行原文。
    let rendered = render_facts(&res.facts);
    let shown = index_items(&rendered);
    for item in &res.facts.index {
        if !shown.contains(item.as_str()) {
            return guard_fail("index_not_visible");
        }
    }
    let hay = format!("{}\n{}", res.text, rendered);
    for e in &res.facts.errors {
        if !hay.contains(e.trim()) {
            return guard_fail("error_not_visible");
        }
    }
    res
}

/// 错误行补齐上限：超过说明这次压缩丢得太多，直接 pass。
const MAX_ERROR_REPAIR: usize = 20;
/// 标识符补齐上限。
const MAX_ID_REPAIR: usize = 200;
/// 行级校验的最大行数（超出部分由事实索引负责完整性）。
const MAX_LINE_CHECKS: usize = 512;

fn expired(deadline: Option<Instant>) -> bool {
    matches!(deadline, Some(d) if Instant::now() > d)
}

fn coverage_key(line: &str) -> String {
    let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&joined, 120)
}

/// 从渲染后的 facts 文本里解析出索引条目集合（与 `render_facts` 的格式配套）。
fn index_items(rendered: &str) -> HashSet<&str> {
    let mut out: HashSet<&str> = HashSet::new();
    let mut in_index = false;
    for line in rendered.lines() {
        let t = line.trim_start();
        let body = if let Some(rest) = t.strip_prefix("index: ") {
            in_index = true;
            rest
        } else if in_index && t.starts_with("| ") {
            &t[2..]
        } else {
            in_index = false;
            continue;
        };
        for part in body.split('|') {
            let p = part.trim();
            if !p.is_empty() {
                out.insert(p);
            }
        }
    }
    out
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

/// 行级校验的扫描窗口：小输入整段，大输入取头尾各 128KB。
///
/// 大输入的中段由压缩阶段的事实索引负责完整性；这里保留头尾两段做独立复核，
/// 覆盖“尾部摘要 + 头部报错”这两种真实分布。
const DEEP_SCAN_LIMIT: usize = 256 * 1024;
const EDGE_SCAN: usize = 128 * 1024;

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

/// facts 摘要行（counts / errors / ids / files / notes）的字符上限。
const FACTS_MAX_CHARS: usize = 900;

/// 生成恢复标记里的 facts。
///
/// 结构：
/// ```text
/// facts: failed=3 · passed=837 · errors=… · ids=… · files=…
/// index: id1 | id2 | …
/// | id3 | …            （续行，便于按行读取）
/// ```
/// 索引块是**完整**的（预算在压缩阶段就检查过），这里不做任何截断，
/// 否则“守卫认为在、模型看不到”的假安全又回来了。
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
            .take(5)
            .map(|e| truncate_chars(e, 80))
            .collect();
        parts.push(format!("errors={}", errs.join(" / ")));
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
    let mut out = String::new();
    if !parts.is_empty() {
        out.push_str(&truncate_chars(
            &format!("facts: {}", parts.join(" · ")),
            FACTS_MAX_CHARS,
        ));
    }
    if !f.index.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let mut line = String::from("index: ");
        let mut first = true;
        for item in &f.index {
            let need = item.len() + 3;
            if !first && line.len() + need > INDEX_LINE_CHARS {
                out.push_str(&line);
                out.push('\n');
                line = String::from("| ");
                first = true;
            }
            if !first {
                line.push_str(" | ");
            }
            line.push_str(item);
            first = false;
        }
        out.push_str(&line);
    }
    out
}

/// 索引每行的字符数（长行不利于模型按行定位，也不利于 diff）。
const INDEX_LINE_CHARS: usize = 1000;

/// facts 的 token 估算（用于“标记成本”门控）。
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
        let res = guard(CLASS_LOG, &original, compressed, Facts::default(), 8192, None);
        assert!(res.ok, "{}", res.reason);
        assert!(render_facts(&res.facts).contains("failed to connect db"));
    }

    #[test]
    fn keeps_error_lines_even_with_omission_marker() {
        // 带省略标记不再是“免检通行证”：错误行必须仍然可见。
        let original = "start\n… 500 lines omitted …\nERROR boom: disk full\nend\n";
        let compressed = "start\n… 500 lines omitted …\nend\n";
        let res = guard(CLASS_LOG, original, compressed, Facts::default(), 8192, None);
        assert!(res.ok, "{}", res.reason);
        assert!(render_facts(&res.facts).contains("disk full"));
    }

    #[test]
    fn keeps_chinese_error_lines() {
        let original = "构建开始\n[错误] 模块未找到，构建失败\n构建结束\n";
        let res = guard(CLASS_LOG, original, "构建开始\n构建结束\n", Facts::default(), 8192, None);
        assert!(res.ok);
        assert!(
            render_facts(&res.facts).contains("[错误]"),
            "中文错误行必须补回: {}",
            render_facts(&res.facts)
        );
    }

    #[test]
    fn rejects_invalid_json() {
        let res = guard(CLASS_JSON, r#"{"a":1}"#, "not json", Facts::default(), 8192, None);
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
        let res = guard(CLASS_LOG, &original, compressed, Facts::default(), 8192, None);
        // 16000 条唯一告警行既超出“补齐 20 条”的上限，也超出索引预算：
        // 必须**放行**而不是假装保留（reason 可能是两者之一）。
        assert!(!res.ok);
        assert!(
            matches!(res.reason.as_str(), "fact_budget" | "error_lines_dropped"),
            "unexpected reason: {}",
            res.reason
        );
        assert!(start.elapsed().as_millis() < 50, "守卫必须保持线性");
    }

    #[test]
    fn identifier_is_repaird_into_index() {
        let original = "build ok sha=deadbeef1234\nother\n";
        let res = guard(CLASS_LOG, original, "other\n", Facts::default(), 8192, None);
        assert!(res.ok, "{}", res.reason);
        assert!(render_facts(&res.facts).contains("deadbeef1234"));
    }

    #[test]
    fn index_is_rendered_verbatim() {
        let mut f = Facts::default();
        f.index = vec!["a1".to_string(), "b2".to_string()];
        let r = render_facts(&f);
        let set = index_items(&r);
        assert!(set.contains("a1") && set.contains("b2"));
    }
}
