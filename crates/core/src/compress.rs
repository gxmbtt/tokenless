//! 分级压缩：L1 只做信息保持（去重），L2 做可逆省略（带省略标记与事实表）。
//!
//! 全部是纯函数：不读写磁盘、不访问网络、不调用模型。

use serde_json::{Map, Value};

use crate::types::*;
use crate::util::*;

/// 按类别与级别压缩文本。
///
/// 每个阶段前都检查 deadline：一旦超过宿主预算（默认 50ms），立刻返回原文，
/// 由上层放行。这样“硬超时”是真的硬超时，而不是压缩跑完才判断。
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
    if o.expired() {
        return CompressResult {
            text: join_lines(&lines),
            total_lines: lines.len(),
            kept_lines: lines.len(),
            level: o.level,
            ..Default::default()
        };
    }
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
        // 大输入只扫“有界的重要行”：头尾各采样一批。
        // 逐条重要行都跑正则，在 4 万行搜索列表上会吃掉几十毫秒。
        scan_important(lines, imp, |l, f| {
            for m in extract_ids(l) {
                f.add_id(&m);
            }
            for fp in extract_file_lines(l) {
                f.add_file(&fp);
            }
        }, &mut f);
    }
    // 汇总计数只可能出现在汇总行上；同样限制扫描量。
    scan_important(lines, imp, |l, f| {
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
    }, &mut f);
    f
}

/// 有界扫描重要行：前 384 条 + 后 128 条。
///
/// 头部覆盖构建报错，尾部覆盖测试/构建汇总；中间大段重复内容本来就不是
/// 事实来源，全扫只会烧 CPU。
fn scan_important<F>(lines: &[String], imp: &[bool], mut visit: F, f: &mut Facts)
where
    F: FnMut(&str, &mut Facts),
{
    const HEAD: usize = 384;
    const TAIL: usize = 128;
    let mut seen = 0usize;
    for (i, l) in lines.iter().enumerate() {
        if !imp.get(i).copied().unwrap_or(false) {
            continue;
        }
        visit(l, f);
        seen += 1;
        if seen >= HEAD {
            break;
        }
    }
    let mut tail = 0usize;
    for (i, l) in lines.iter().enumerate().rev() {
        if !imp.get(i).copied().unwrap_or(false) {
            continue;
        }
        visit(l, f);
        tail += 1;
        if tail >= TAIL {
            break;
        }
    }
}

/// 被省略区域的事实统计（按行号索引，避免大输入上复制整段文本）。
///
/// 与 `harvest_dropped` 语义一致，但只在输入较小时做全量标识符扫描：
/// 1MB 级测试日志的“被省略区域”几乎全是进度/通过行，逐字节扫两遍正则
/// 是 p99 的主要成本，而这类行里没有需要保留的标识符。
fn harvest_dropped_lines(lines: &[String], idx: &[usize], f: &mut Facts, all_noise: bool) {
    if idx.is_empty() {
        return;
    }
    let picked: Vec<&String> = idx.iter().map(|i| &lines[*i]).collect();
    if !all_noise {
        for l in &picked {
            if !looks_like_progress(l) && !is_pass_test_line(l) && is_important_re(l) {
                f.add_error(l);
            }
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

/// 只统计被省略区域的要点（按行号索引，避免复制整段文本）。
///
/// 大块被省略内容只做头尾采样：中间几乎全是同类匹配行，全量跑两条正则
/// （尤其 file:line）在 1MB 上要几十毫秒。
fn harvest_dropped_idx(lines: &[String], idx: &[usize], f: &mut Facts) {
    if idx.is_empty() {
        return;
    }
    let total: usize = idx.iter().map(|i| lines[*i].len() + 1).sum();
    let mut sample: Vec<&str> = Vec::with_capacity(48);
    if total <= GENERIC_SCAN_LIMIT {
        sample.extend(idx.iter().map(|i| lines[*i].as_str()));
    } else {
        // 头 16 + 均匀 16 + 尾 16：只采样头尾会漏掉后段标识符。
        for i in idx.iter().take(16) {
            sample.push(lines[*i].as_str());
        }
        let step = (idx.len() / 16).max(1);
        for i in idx.iter().step_by(step).take(16) {
            sample.push(lines[*i].as_str());
        }
        for i in idx.iter().rev().take(16).rev() {
            sample.push(lines[*i].as_str());
        }
    }
    for l in &sample {
        if !looks_like_progress(l) && !is_pass_test_line(l) && is_important_re(l) {
            f.add_error(l);
        }
    }
    let joined = sample.join("\n");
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

// ---- 测试输出 ----

fn compress_test(lines: &[String], o: &Options) -> CompressResult {
    // 单遍标记：0=普通行，1=进度行，2=逐条通过行。后面选行、事实统计都复用这份标记，
    // 避免在 1MB 日志上反复跑同样的字节扫描。
    const NOISE_PROGRESS: u8 = 1;
    const NOISE_PASS: u8 = 2;
    let n = lines.len();
    let mut flags = vec![0u8; n];
    let mut imp = vec![false; n];
    let mut pass_count = 0usize;
    for (i, l) in lines.iter().enumerate() {
        if i % 4096 == 0 && o.expired() {
            return l1_result(lines, o);
        }
        if looks_like_progress(l) {
            flags[i] = NOISE_PROGRESS;
            continue;
        }
        if is_pass_test_line(l) {
            flags[i] = NOISE_PASS;
            pass_count += 1;
            continue;
        }
        imp[i] = is_important(l);
    }
    let drop_pass = pass_count > 20;
    let mut dropped_idx: Vec<usize> = Vec::new();
    for (i, _) in lines.iter().enumerate() {
        if flags[i] != 0 {
            dropped_idx.push(i);
        }
    }
    // 直接在全量行上选“头 + 重要行 + 尾”：全是通过行时也要留下文件头与汇总，
    // 不能因为“过滤后没有重要行”就整段放行（旧实现会因此 pass）。
    let (out, _kept) = if drop_pass {
        let Some(sel) = select_important(lines, &imp, 3, 8, 15, o.max_lines) else {
            return l1_result(lines, o);
        };
        sel
    } else {
        let mut filtered: Vec<String> = Vec::with_capacity(lines.len());
        for (i, l) in lines.iter().enumerate() {
            if flags[i] != NOISE_PROGRESS {
                filtered.push(l.clone());
            }
        }
        if o.dedupe {
            filtered = fold_adjacent(&filtered).0;
        }
        let imp_f = mark_important(&filtered);
        let Some(sel) = select_important(&filtered, &imp_f, 3, 8, 15, o.max_lines) else {
            return l1_result(lines, o);
        };
        sel
    };
    let mut facts = harvest_facts(lines, Some(&imp));
    if drop_pass {
        facts.count("passing_lines_omitted", pass_count as i64);
        if let Some(last) = lines
            .iter()
            .rev()
            .find(|l| is_pass_test_line(l))
            .and_then(|l| test_name(l))
        {
            facts.notes.push(format!("last_test={last}"));
        }
        // 逐条用例名不可能全量可见（3000 个名字比原文还贵），但要在 facts 里
        // 给出头/尾/均匀采样的可见摘要，模型不 retrieve 也知道跑了哪些用例。
        let names: Vec<String> = dropped_idx
            .iter()
            .filter(|i| flags[**i] == NOISE_PASS)
            .filter_map(|i| test_name(&lines[*i]))
            .collect();
        if !names.is_empty() {
            // 12 个均匀采样 + 头尾：约 200~300 字符，能在 900 字符 facts 预算内，
            // 让模型不 retrieve 也能看到“跑了哪些用例”的代表性样本。
            let mut sample: Vec<String> = Vec::new();
            for i in [0usize, 1] {
                if let Some(n) = names.get(i) {
                    sample.push(truncate_chars(n, 40));
                }
            }
            let step = (names.len() / 8).max(1);
            for i in (0..names.len()).step_by(step).take(8) {
                sample.push(truncate_chars(&names[i], 40));
            }
            for i in names.len().saturating_sub(2)..names.len() {
                sample.push(truncate_chars(&names[i], 40));
            }
            sample.dedup();
            facts.notes.push(format!("tests={}", sample.join(",")));
        }
    }
    harvest_dropped_lines(lines, &dropped_idx, &mut facts, true);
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

fn collapse_noise_runs(
    lines: &[String],
    imp: &[bool],
    min_run: usize,
) -> (Vec<String>, usize, Vec<usize>) {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut removed = 0usize;
    let mut dropped: Vec<usize> = Vec::new();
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
            dropped.extend(i..j);
        } else {
            out.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }
    (out, removed, dropped)
}

fn compress_build(lines: &[String], o: &Options) -> CompressResult {
    let out = if o.dedupe {
        fold_adjacent(lines).0
    } else {
        lines.to_vec()
    };
    let imp = mark_important(&out);
    let (mut collapsed, collapsed_count, dropped) = collapse_noise_runs(&out, &imp, 8);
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
        // 安装/下载日志里的 SHA、版本号常在被省略区域，采样进 facts。
        harvest_dropped_idx(&out, &dropped, &mut facts);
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
    if o.level < 2 {
        return l1_result(lines, o);
    }
    let raw = lines.join("\n");
    // 顶层数组走“线性切片截断”：保留原始字节（key 顺序、数字写法都不变），
    // 1MB JSON 只需几毫秒，且截断点一定对齐，输出仍是合法 JSON。
    if let Some(res) = truncate_json_array(&raw, o) {
        return res;
    }
    // 超大对象不解析：真解析 1MB 要 30ms+，会直接吃掉整个预算。
    if raw.len() > 512 * 1024 {
        return l1_result(lines, o);
    }
    let Ok(mut v) = serde_json::from_str::<Value>(&raw) else {
        return l1_result(lines, o);
    };
    let mut facts = Facts::default();
    let mut tr = JsonTruncator {
        max: o.max_items,
        facts: &mut facts,
    };
    v = tr.walk(&v, 0);
    match serde_json::to_string(&v) {
        Ok(text) => CompressResult {
            text,
            facts,
            level: 2,
            ..Default::default()
        },
        Err(_) => l1_result(lines, o),
    }
}

/// 顶层 JSON 数组的线性截断。
///
/// 返回 `None` 表示“不是数组 / 不需要截断 / 已超时”，由调用方决定后续路径。
fn truncate_json_array(raw: &str, o: &Options) -> Option<CompressResult> {
    let text = raw.trim();
    if !text.starts_with('[') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut starts: Vec<usize> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    let mut elem_start: Option<usize> = None;
    let mut closed = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if i % 8192 == 0 && o.expired() {
            return None;
        }
        let c = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if depth == 1
            && elem_start.is_none()
            && !c.is_ascii_whitespace()
            && c != b','
            && c != b']'
        {
            elem_start = Some(i);
        }
        match c {
            b'"' => in_str = true,
            b'[' | b'{' => depth += 1,
            b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = elem_start {
                        starts.push(s);
                        ends.push(i);
                    }
                    closed = true;
                    break;
                }
            }
            b',' if depth == 1 => {
                if let Some(s) = elem_start {
                    starts.push(s);
                    ends.push(i);
                }
                elem_start = None;
            }
            _ => {}
        }
        i += 1;
    }
    if !closed || starts.is_empty() || starts.len() <= o.max_items {
        return None;
    }
    let count = starts.len();
    let keep = o.max_items;
    let omitted = count - keep;
    let prefix = &text[..ends[keep - 1]];

    // 被省略区域的标识符要尽量可见：从“头 8 + 均匀 8 + 尾 8”条记录里取样，
    // 比只看头 32KB 更能覆盖后段；总量仍受 facts 的 24 个 id 上限约束。
    let mut picks: Vec<usize> = Vec::with_capacity(24);
    // 头 16 条（“第 33 条起”的探针都能看到）+ 均匀 4 + 尾 4。
    for r in keep..(keep + 16).min(count) {
        picks.push(r);
    }
    let step = ((count - keep) / 4).max(1);
    for r in (keep..count).step_by(step).take(4) {
        picks.push(r);
    }
    for r in count.saturating_sub(4).max(keep)..count {
        picks.push(r);
    }
    picks.sort_unstable();
    picks.dedup();
    let mut facts = Facts::default();
    'outer: for r in picks {
        for id in extract_ids(&text[starts[r]..ends[r]]) {
            facts.add_id(&id);
            if facts.identifiers.len() >= 24 {
                break 'outer;
            }
        }
    }
    facts.count("items_kept", keep as i64);
    facts.count("items_omitted", omitted as i64);

    Some(CompressResult {
        text: format!("{prefix},\n{{\"_tokenless_omitted\":{omitted}}}]"),
        facts,
        level: 2,
        ..Default::default()
    })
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

    // 同样按“头 8 + 均匀 8 + 尾 8”采样被省略行，而不是只取最前面 24 行。
    let mut facts = Facts::default();
    let mut picks: Vec<usize> = Vec::with_capacity(24);
    // 头 16 行（“第 16 行之后”的探针）+ 均匀 4 + 尾 4。
    for r in omitted_start..(omitted_start + 16).min(omitted_end) {
        picks.push(r);
    }
    let step = (omitted / 4).max(1);
    for r in (omitted_start..omitted_end).step_by(step).take(4) {
        picks.push(r);
    }
    for r in omitted_end.saturating_sub(4).max(omitted_start)..omitted_end {
        picks.push(r);
    }
    picks.sort_unstable();
    picks.dedup();
    for r in picks {
        let first = lines[r].split(',').next().unwrap_or("");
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
    let mut dropped: Vec<usize> = Vec::new();
    let mut matches_kept = 0usize;
    let mut matches_dropped = 0usize;
    let mut files_dropped = 0usize;
    for (gi, g) in groups.iter().enumerate() {
        if gi >= max_files {
            files_dropped += 1;
            matches_dropped += g.indexes.len();
            dropped.extend(g.indexes.iter().copied());
            continue;
        }
        for (k, idx) in g.indexes.iter().enumerate() {
            let last = k + 1 == g.indexes.len();
            if k < 3 || g.indexes.len() <= 4 || last || is_important_re(&lines[*idx]) {
                keep[*idx] = true;
                matches_kept += 1;
            } else {
                matches_dropped += 1;
                dropped.push(*idx);
            }
        }
        facts.add_file(&g.file);
    }
    harvest_dropped_idx(lines, &dropped, &mut facts);
    // 被省略的匹配行给几条可见样例（符号名通常在行内，不是 id）。
    if !dropped.is_empty() {
        let sample: Vec<String> = dropped
            .iter()
            .take(4)
            .map(|i| truncate_chars(lines[*i].trim(), 70))
            .collect();
        facts.notes.push(format!("omitted={}", sample.join(" | ")));
    }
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
