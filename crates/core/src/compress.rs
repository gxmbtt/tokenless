//! 分级压缩：L1 只做信息保持（去重），L2 做可逆省略（带省略标记与事实表）。
//!
//! 全部是纯函数：不读写磁盘、不访问网络、不调用模型。

use serde_json::{Map, Value};

use crate::types::*;
use crate::util::*;

/// 按类别与级别压缩文本。
pub fn compress(class: &str, text: &str, o: &Options) -> CompressResult {
    let lines = normalize_lines(text);
    let mut res = CompressResult {
        text: join_lines(&lines),
        total_lines: lines.len(),
        kept_lines: lines.len(),
        level: o.level,
        ..Default::default()
    };
    if lines.is_empty() || o.level == 0 || o.expired() {
        return res;
    }
    res = match class {
        CLASS_TEST => compress_test(&lines, o),
        CLASS_BUILD => compress_build(&lines, o),
        CLASS_SEARCH_LIST => compress_search(&lines, o),
        CLASS_GIT_DIFF => compress_diff(&lines, o),
        CLASS_GIT_STATUS => compress_git_status(&lines, o),
        CLASS_GIT_LOG => compress_git_log(&lines, o),
        CLASS_JSON => compress_json(&lines, o),
        CLASS_CSV => compress_csv(&lines, o),
        CLASS_HTML => compress_html(&lines, o),
        CLASS_LOG => compress_log(&lines, o),
        _ => l1_result(&lines, o),
    };
    if res.text.trim().is_empty() {
        res.text = join_lines(&lines);
    }
    res.total_lines = lines.len();
    res.kept_lines = count_kept(&res.text);
    res.removed_lines = res.total_lines.saturating_sub(res.kept_lines);
    if res.removed_lines > 0 {
        res.truncated = true;
    }
    if res.level == 0 {
        res.level = o.level;
    }
    res
}

fn l1_result(lines: &[String], o: &Options) -> CompressResult {
    let out = if o.dedupe {
        fold_adjacent(lines).0
    } else {
        lines.to_vec()
    };
    CompressResult {
        text: join_lines(&out),
        level: 1,
        ..Default::default()
    }
}

/// 全量标识符扫描的输入上限：超过后只扫重要行。
///
/// 1MB 级别输出上，正则全量扫描是 p99 的主要成本；而大输出里的标识符
/// 几乎都落在错误/汇总行上，逐行扫这些行既快又不丢关键信息。
const GENERIC_SCAN_LIMIT: usize = 256 * 1024;

/// 从原文抽取错误行、标识符与文件位置，供恢复标记与守卫使用。
///
/// `important` 可传入已算好的重要行标记，避免重复跑正则（1MB 热路径关键）。
fn harvest_facts(lines: &[String], important: Option<&[bool]>) -> Facts {
    let owned;
    let imp: &[bool] = match important {
        Some(v) => v,
        None => {
            owned = mark_important(lines);
            &owned
        }
    };
    let mut f = Facts::default();
    for (i, l) in lines.iter().enumerate() {
        // 重要行必然 is_important=true，所以只在其中检验“错误类”，减少正则调用。
        if imp.get(i).copied().unwrap_or(false) && is_important_re(l) {
            f.add_error(l);
        }
    }
    let total_len: usize = lines.iter().map(|l| l.len() + 1).sum();
    if total_len <= GENERIC_SCAN_LIMIT {
        let joined = lines.join("\n");
        for m in extract_ids(&joined) {
            f.add_id(&m);
        }
        for fp in extract_file_lines(&joined) {
            f.add_file(&fp);
        }
    } else {
        for (i, l) in lines.iter().enumerate() {
            if !imp.get(i).copied().unwrap_or(false) {
                continue;
            }
            for m in extract_ids(l) {
                f.add_id(&m);
            }
            for fp in extract_file_lines(l) {
                f.add_file(&fp);
            }
        }
    }
    // 汇总计数只可能出现在重要行上，逐行跑正远比全量扫描便宜。
    for (i, l) in lines.iter().enumerate() {
        if !imp.get(i).copied().unwrap_or(false) {
            continue;
        }
        for c in fail_count_regex().captures_iter(l) {
            if let Some(n) = c.get(1) {
                f.count("failed", atoi_safe(n.as_str()));
            }
        }
        for c in pass_count_regex().captures_iter(l) {
            if let Some(n) = c.get(1) {
                f.count("passed", atoi_safe(n.as_str()));
            }
        }
    }
    f
}

/// 被省略区域的事实统计（按行号索引，避免大输入上复制整段文本）。
///
/// 与 `harvest_dropped` 语义一致，但只在输入较小时做全量标识符扫描：
/// 1MB 级测试日志的“被省略区域”几乎全是进度/通过行，逐字节扫两遍正则
/// 是 p99 的主要成本，而这类行里没有需要保留的标识符。
fn harvest_dropped_lines(lines: &[String], idx: &[usize], f: &mut Facts) {
    if idx.is_empty() {
        return;
    }
    let picked: Vec<&String> = idx.iter().map(|i| &lines[*i]).collect();
    for l in &picked {
        if !looks_like_progress(l) && !is_pass_test_line(l) && is_important_re(l) {
            f.add_error(l);
        }
    }
    let total_len: usize = picked.iter().map(|l| l.len() + 1).sum();
    if total_len > GENERIC_SCAN_LIMIT {
        return;
    }
    let joined = picked
        .iter()
        .map(|l| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for m in extract_ids(&joined) {
        f.add_id(&m);
    }
    for fp in extract_file_lines(&joined) {
        f.add_file(&fp);
    }
}

/// 只统计被省略区域的要点。
fn harvest_dropped(dropped: &[String], f: &mut Facts) {
    if dropped.is_empty() {
        return;
    }
    // 被省略的区域本来就是逐条用例的通过行/进度行，用零正则判定即可。
    let imp = mark_important_test(dropped);
    for (i, l) in dropped.iter().enumerate() {
        if imp[i] && is_important_re(l) {
            f.add_error(l);
        }
    }
    let joined = dropped.join("\n");
    for m in extract_ids(&joined) {
        f.add_id(&m);
    }
    for fp in extract_file_lines(&joined) {
        f.add_file(&fp);
    }
}

fn fail_count_regex() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static CELL: OnceLock<regex::Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        regex::Regex::new(r"(?i)(\d+)\s+(?:failed|failures?|errors?)").expect("内置正则是合法的")
    })
}

fn pass_count_regex() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static CELL: OnceLock<regex::Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        regex::Regex::new(r"(?i)(\d+)\s+(?:passed|passing)").expect("内置正则是合法的")
    })
}

/// 测试日志的“重要行”判定：逐条用例的 PASSED 行与纯进度行不算重要。
///
/// 这两类行在测试日志里占绝大多数，先用零正则的字节扫描排除，
/// 避免 1MB 输入上跑上万次正则（这是 p99 的主要成本）。
fn mark_important_test(lines: &[String]) -> Vec<bool> {
    lines
        .iter()
        .map(|l| {
            if looks_like_progress(l) || is_pass_test_line(l) {
                false
            } else {
                is_important(l)
            }
        })
        .collect()
}

// ---- 测试输出 ----

fn compress_test(lines: &[String], o: &Options) -> CompressResult {
    let imp = mark_important_test(lines);
    let mut pass_count = 0usize;
    for l in lines {
        if is_pass_test_line(l) {
            pass_count += 1;
        }
    }
    let drop_pass = pass_count > 20;
    let mut filtered: Vec<String> = Vec::with_capacity(lines.len());
    let mut dropped_idx: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if looks_like_progress(l) {
            dropped_idx.push(i);
            continue;
        }
        if drop_pass && is_pass_test_line(l) {
            dropped_idx.push(i);
            continue;
        }
        filtered.push(l.clone());
    }
    if o.dedupe {
        filtered = fold_adjacent(&filtered).0;
    }
    let imp_f = mark_important(&filtered);
    let Some((out, _kept)) = select_important(&filtered, &imp_f, 3, 8, 15, o.max_lines) else {
        return l1_result(lines, o);
    };
    let mut facts = harvest_facts(lines, Some(&imp));
    if drop_pass {
        facts.count("passing_lines_omitted", pass_count as i64);
    }
    harvest_dropped_lines(lines, &dropped_idx, &mut facts);
    CompressResult {
        text: join_lines(&out),
        facts,
        level: 2,
        ..Default::default()
    }
}

// ---- 构建输出 ----

const BUILD_NOISE_PREFIXES: [&str; 20] = [
    "downloading ",
    "downloaded ",
    "fetching ",
    "installing ",
    "building ",
    "compiling ",
    "linking ",
    "adding ",
    "updating ",
    "resolving ",
    "collecting ",
    "creating virtualenv",
    "requirement already satisfied",
    "already downloaded",
    "using cached",
    "progress ",
    "npm http ",
    "npm warn deprecated",
    "go: downloading ",
    "go: finding ",
];

fn is_build_noise(line: &str) -> bool {
    let t = line.trim().to_lowercase();
    if BUILD_NOISE_PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    looks_like_progress(line)
}

fn collapse_noise_runs(lines: &[String], imp: &[bool], min_run: usize) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut removed = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if imp[i] || !is_build_noise(&lines[i]) {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        let mut j = i;
        while j < lines.len() && !imp[j] && is_build_noise(&lines[j]) {
            j += 1;
        }
        let n = j - i;
        if n >= min_run {
            out.push(format!(
                "… {} build log lines omitted ({} … {})",
                n,
                truncate_chars(lines[i].trim(), 40),
                truncate_chars(lines[j - 1].trim(), 40)
            ));
            removed += n;
        } else {
            out.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }
    (out, removed)
}

fn compress_build(lines: &[String], o: &Options) -> CompressResult {
    let out = if o.dedupe {
        fold_adjacent(lines).0
    } else {
        lines.to_vec()
    };
    let imp = mark_important(&out);
    let (mut collapsed, collapsed_count) = collapse_noise_runs(&out, &imp, 8);
    if o.dedupe {
        collapsed = fold_adjacent(&collapsed).0;
    }
    let imp2 = mark_important(&collapsed);
    let Some((sel, _kept)) = select_important(&collapsed, &imp2, 1, 10, 20, o.max_lines) else {
        return l1_result(lines, o);
    };
    let mut facts = harvest_facts(&out, Some(&imp));
    if collapsed_count > 0 {
        facts.count("noise_lines_omitted", collapsed_count as i64);
    }
    CompressResult {
        text: join_lines(&sel),
        facts,
        level: 2,
        ..Default::default()
    }
}

// ---- 日志输出 ----

fn compress_log(lines: &[String], o: &Options) -> CompressResult {
    let imp = mark_important(lines);
    let (mut folded, folded_count) = fold_templates(lines, &imp, 3);
    if o.dedupe {
        folded = fold_adjacent(&folded).0;
    }
    let imp2 = mark_important(&folded);
    let Some((sel, _kept)) = select_important(&folded, &imp2, 1, 15, 20, o.max_lines) else {
        return l1_result(lines, o);
    };
    let mut facts = harvest_facts(lines, Some(&imp));
    if folded_count > 0 {
        facts.count("duplicate_lines_folded", folded_count as i64);
    }
    CompressResult {
        text: join_lines(&sel),
        facts,
        level: 2,
        ..Default::default()
    }
}

// ---- HTML ----

fn compress_html(lines: &[String], o: &Options) -> CompressResult {
    if !o.html_to_markdown {
        // 默认只做 L1：HTML 转文本属于 L3，需要显式开启。
        return l1_result(lines, o);
    }
    let text = html_to_text(&lines.join("\n"));
    let inner = normalize_lines(&text);
    let imp = mark_important(&inner);
    let Some((sel, _kept)) = select_important(&inner, &imp, 1, 20, 20, o.max_lines) else {
        return l1_result(&inner, o);
    };
    CompressResult {
        text: join_lines(&sel),
        facts: harvest_facts(&inner, Some(&imp)),
        level: 3,
        ..Default::default()
    }
}

fn html_to_text(s: &str) -> String {
    let lower = s.to_lowercase();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() / 2);
    let mut skip_until = "";
    let mut i = 0usize;
    while i < bytes.len() {
        if !skip_until.is_empty() {
            match lower[i..].find(skip_until) {
                Some(j) => {
                    i += j + skip_until.len();
                    skip_until = "";
                    continue;
                }
                None => break,
            }
        }
        if bytes[i] == b'<' {
            let Some(j) = s[i..].find('>') else { break };
            let tag = s[i + 1..i + j].trim().to_lowercase();
            if tag.starts_with("script") {
                skip_until = "</script>";
            } else if tag.starts_with("style") {
                skip_until = "</style>";
            } else if tag.starts_with("br")
                || tag.starts_with("p")
                || tag.starts_with("/p")
                || tag.starts_with("div")
                || tag.starts_with("/div")
                || tag.starts_with("tr")
                || tag.starts_with("/tr")
                || tag.starts_with("li")
                || tag.starts_with("/li")
                || tag.starts_with("h1")
                || tag.starts_with("h2")
                || tag.starts_with("h3")
            {
                out.push('\n');
            } else if tag.starts_with("td") || tag.starts_with("th") {
                out.push(' ');
            }
            i += j + 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\u{0}');
        out.push(ch);
        i += ch.len_utf8();
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let mut compact = Vec::new();
    for line in split_lines(&out) {
        let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !joined.is_empty() {
            compact.push(joined);
        }
    }
    compact.join("\n")
}

// ---- JSON ----

struct JsonTruncator<'a> {
    max: usize,
    facts: &'a mut Facts,
}

impl JsonTruncator<'_> {
    fn walk(&mut self, v: &Value, depth: usize) -> Value {
        if depth > 5 {
            return v.clone();
        }
        match v {
            Value::Array(items) => {
                if items.len() <= self.max {
                    return Value::Array(items.iter().map(|i| self.walk(i, depth + 1)).collect());
                }
                let mut out: Vec<Value> = items[..self.max]
                    .iter()
                    .map(|i| self.walk(i, depth + 1))
                    .collect();
                for item in &items[self.max..] {
                    if let Ok(b) = serde_json::to_string(item) {
                        for id in extract_ids(&b) {
                            self.facts.add_id(&id);
                        }
                    }
                }
                let mut marker = Map::new();
                marker.insert(
                    "_tokenless_omitted".to_string(),
                    Value::from(items.len() - self.max),
                );
                out.push(Value::Object(marker));
                Value::Array(out)
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (k, item) in map {
                    out.insert(k.clone(), self.walk(item, depth + 1));
                }
                Value::Object(out)
            }
            _ => v.clone(),
        }
    }
}

fn compress_json(lines: &[String], o: &Options) -> CompressResult {
    let raw = lines.join("\n");
    let Ok(mut v) = serde_json::from_str::<Value>(&raw) else {
        return l1_result(lines, o);
    };
    let mut facts = Facts::default();
    if o.level >= 2 {
        let mut tr = JsonTruncator {
            max: o.max_items,
            facts: &mut facts,
        };
        v = tr.walk(&v, 0);
    }
    match serde_json::to_string(&v) {
        Ok(text) => CompressResult {
            text,
            facts,
            level: o.level,
            ..Default::default()
        },
        Err(_) => l1_result(lines, o),
    }
}

// ---- CSV ----

fn compress_csv(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 || lines.len() <= o.max_items + 5 {
        return l1_result(lines, o);
    }
    let header = lines[0].clone();
    let head = 15.min(lines.len() - 1);
    let tail = 3usize;
    if head + tail >= lines.len() {
        return l1_result(lines, o);
    }
    let omitted_start = 1 + head;
    let omitted_end = lines.len() - tail;
    let omitted = omitted_end.saturating_sub(omitted_start);
    if omitted == 0 {
        return l1_result(lines, o);
    }
    let mut out: Vec<String> = Vec::with_capacity(head + tail + 2);
    out.push(header);
    out.extend(lines[1..1 + head].iter().cloned());
    out.push(format!("# tokenless: {omitted} rows omitted"));
    out.extend(lines[omitted_end..].iter().cloned());

    let mut facts = Facts::default();
    for l in &lines[omitted_start..omitted_end] {
        let first = l.split(',').next().unwrap_or("");
        let first = first.trim().trim_matches('"');
        if !first.is_empty() && first.chars().count() <= 40 {
            facts.add_id(first);
        }
    }
    facts.count("rows_omitted", omitted as i64);
    CompressResult {
        text: join_lines(&out),
        facts,
        level: 2,
        ..Default::default()
    }
}

// ---- 搜索结果列表 ----

struct SearchGroup {
    file: String,
    indexes: Vec<usize>,
}

fn split_search_line(line: &str) -> Option<String> {
    if line.trim().is_empty() {
        return None;
    }
    if let Some(i) = line.find(':') {
        if i > 0 {
            let rest = &line[i + 1..];
            let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 && crate::classify::looks_like_path(&line[..i]) {
                return Some(line[..i].to_string());
            }
        }
    }
    if crate::classify::looks_like_path(line) && !line.contains(' ') {
        return Some(line.to_string());
    }
    None
}

fn compress_search(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 || lines.len() < 20 {
        return l1_result(lines, o);
    }
    let mut groups: Vec<SearchGroup> = Vec::new();
    let mut index: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut free: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        match split_search_line(l) {
            Some(file) => {
                let gi = match index.get(&file) {
                    Some(gi) => *gi,
                    None => {
                        groups.push(SearchGroup {
                            file: file.clone(),
                            indexes: Vec::new(),
                        });
                        index.insert(file.clone(), groups.len() - 1);
                        groups.len() - 1
                    }
                };
                groups[gi].indexes.push(i);
            }
            None => free.push(i),
        }
    }
    if groups.is_empty() {
        return l1_result(lines, o);
    }
    let max_files = 40usize;
    let mut keep = vec![false; lines.len()];
    for i in &free {
        keep[*i] = true;
    }
    let mut facts = Facts::default();
    let mut dropped: Vec<String> = Vec::new();
    let mut matches_kept = 0usize;
    let mut matches_dropped = 0usize;
    let mut files_dropped = 0usize;
    for (gi, g) in groups.iter().enumerate() {
        if gi >= max_files {
            files_dropped += 1;
            matches_dropped += g.indexes.len();
            for idx in &g.indexes {
                dropped.push(lines[*idx].clone());
            }
            continue;
        }
        for (k, idx) in g.indexes.iter().enumerate() {
            let last = k + 1 == g.indexes.len();
            if k < 2 || g.indexes.len() <= 3 || last || is_important_re(&lines[*idx]) {
                keep[*idx] = true;
                matches_kept += 1;
            } else {
                matches_dropped += 1;
                dropped.push(lines[*idx].clone());
            }
        }
        facts.add_file(&g.file);
    }
    harvest_dropped(&dropped, &mut facts);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut omitted_run = 0usize;
    for (i, l) in lines.iter().enumerate() {
        if keep[i] {
            if omitted_run > 0 {
                out.push(format!("… {omitted_run} matches omitted …"));
                omitted_run = 0;
            }
            out.push(l.clone());
        } else {
            omitted_run += 1;
        }
    }
    if omitted_run > 0 {
        out.push(format!("… {omitted_run} matches omitted …"));
    }
    if files_dropped > 0 {
        out.push(format!(
            "… {files_dropped} more files, {matches_dropped} matches omitted …"
        ));
    }
    if matches_kept == 0 {
        return l1_result(lines, o);
    }
    facts.count("matches_kept", matches_kept as i64);
    facts.count("matches_omitted", matches_dropped as i64);
    CompressResult {
        text: join_lines(&out),
        facts,
        level: 2,
        ..Default::default()
    }
}

// ---- git ----

fn compress_git_status(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 {
        return l1_result(lines, o);
    }
    let head = 5.min(lines.len());
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    out.extend(lines[..head].iter().cloned());
    let mut untracked: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut omitted = 0usize;
    for l in &lines[head..] {
        if let Some(rest) = l.strip_prefix("?? ") {
            let rest = rest.trim();
            let dir = match rest.find('/') {
                Some(i) if i > 0 => format!("{}/", &rest[..i]),
                _ => rest.to_string(),
            };
            if !untracked.contains_key(&dir) {
                order.push(dir.clone());
            }
            *untracked.entry(dir).or_insert(0) += 1;
            omitted += 1;
            continue;
        }
        out.push(l.clone());
    }
    for d in order {
        let n = untracked[&d];
        out.push(format!("?? {d} ({n} untracked)"));
    }
    if omitted > 0 {
        out.push(format!("… {omitted} untracked entries grouped by directory …"));
    }
    if out.len() >= lines.len() {
        return l1_result(lines, o);
    }
    CompressResult {
        text: join_lines(&out),
        facts: harvest_facts(lines, None),
        level: 2,
        ..Default::default()
    }
}

fn compress_git_log(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 {
        return l1_result(lines, o);
    }
    let commits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("commit "))
        .map(|(i, _)| i)
        .collect();
    if commits.len() <= 40 {
        return l1_result(lines, o);
    }
    let keep_commits = 25usize;
    let tail_commits = 5usize;
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut facts = Facts::default();
    out.extend(lines[..commits[keep_commits]].iter().cloned());
    let omitted = commits[commits.len() - tail_commits] - commits[keep_commits];
    for i in keep_commits..commits.len() - tail_commits {
        let sha = lines[commits[i]].trim_start_matches("commit ").trim();
        if let Some(first) = sha.split_whitespace().next() {
            facts.add_id(first);
        }
    }
    out.push(format!(
        "… {} commits omitted (SHAs in facts) …",
        commits.len() - keep_commits - tail_commits
    ));
    out.extend(lines[commits[commits.len() - tail_commits]..].iter().cloned());
    facts.count(
        "commits_omitted",
        (commits.len() - keep_commits - tail_commits) as i64,
    );
    facts.count("lines_omitted", omitted as i64);
    CompressResult {
        text: join_lines(&out),
        facts,
        level: 2,
        ..Default::default()
    }
}

fn flush_context(out: &mut Vec<String>, context: &mut Vec<String>, omitted: &mut usize) {
    if context.is_empty() {
        return;
    }
    if context.len() <= 8 {
        out.extend(context.drain(..));
        return;
    }
    out.extend(context[..3].iter().cloned());
    let cut = context.len() - 6;
    *omitted += cut;
    out.push(format!("… {cut} context lines omitted …"));
    out.extend(context[context.len() - 3..].iter().cloned());
    context.clear();
}

fn compress_diff(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 {
        return l1_result(lines, o);
    }
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut context: Vec<String> = Vec::with_capacity(32);
    let mut omitted = 0usize;
    for l in lines {
        let is_diff_line = l.starts_with("@@")
            || l.starts_with("diff ")
            || l.starts_with("index ")
            || l.starts_with("--- ")
            || l.starts_with("+++ ")
            || l.starts_with('\\')
            || l.starts_with('+')
            || l.starts_with('-');
        if is_diff_line {
            flush_context(&mut out, &mut context, &mut omitted);
            out.push(l.clone());
        } else {
            context.push(l.clone());
        }
    }
    flush_context(&mut out, &mut context, &mut omitted);
    if out.len() >= lines.len() {
        return l1_result(lines, o);
    }
    let mut facts = harvest_facts(lines, None);
    if omitted > 0 {
        facts.count("context_lines_omitted", omitted as i64);
    }
    CompressResult {
        text: join_lines(&out),
        facts,
        level: 2,
        ..Default::default()
    }
}
