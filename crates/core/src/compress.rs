//! 分级压缩：L1 只做信息保持（去重），L2 做**事实保留型**可逆省略。
//!
//! 准确率优先的约束（见 docs/eval.md §4）：
//!
//! 1. 被省略区域里的**唯一事实**不能只存在于 stash 里，必须出现在最终可见输出
//!    或紧凑事实索引（`Facts::index`）中：错误/失败/告警行、用例名、`file:line`、
//!    标识符/SHA、JSON/CSV 关键字段、搜索符号；
//! 2. 事实索引有字符预算（`Options::index_budget`）。预算不够时**整体放行**，
//!    绝不截断索引——`pass` 永远无损，比“看起来压了其实丢了”正确；
//! 3. 全程线性：所有扫描都是单遍字节扫描，没有“输入超过 256KB 就换算法”的悬崖。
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
        total_lines: lines.len(),
        kept_lines: lines.len(),
        level: o.level,
        ..Default::default()
    };
    if lines.is_empty() || o.level == 0 || o.expired() {
        res.text = join_lines(&lines);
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

/// 把事实索引挂到结果上。
fn with_index(text: String, mut facts: Facts, l: Ledger, level: u8) -> CompressResult {
    facts.index_overflow = l.overflow;
    facts.index = l.into_vec();
    CompressResult {
        text,
        facts,
        level,
        ..Default::default()
    }
}

/// 从原文抽取错误行、标识符与文件位置，供 facts 摘要使用。
///
/// 只扫“有界的重要行”（头 384 + 尾 128）：完整性由 `FactIndex` 保证，
/// 这里只做摘要，所以不需要全量扫描，也就没有 256KB 附近的成本悬崖。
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
    scan_important(lines, imp, |l, f| {
        if is_important_re(l) {
            f.add_error(l);
        }
        scan_ids(l, |id| f.add_id(id));
        scan_file_lines(l, |p| f.add_file(p));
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

/// 把被省略行里的事实收进索引：错误/告警行整行、标识符/SHA、`file:line`。
///
/// 这是“唯一事实必须可见”的主力路径：只要某一行没进正文，它承载的事实
/// 就必须在这里出现，否则上层会因为索引溢出而放行原文。
fn omitted_facts(lines: &[String], dropped: &[usize], l: &mut Ledger, f: &mut Facts) {
    for i in dropped {
        if l.overflow {
            return;
        }
        let line = &lines[*i];
        if line.trim().is_empty() {
            continue;
        }
        if is_important_re(line) {
            l.push(line);
            f.add_error(line);
        }
        scan_ids(line, |id| l.push(id));
        scan_file_lines(line, |p| l.push(p));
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
    let Some(keep) = select_mask(lines, &imp, 3, 8, 15, o.max_lines) else {
        return l1_result(lines, o);
    };

    // 被省略区域的事实：用例名（区间编码）+ 标识符 + file:line + 错误行。
    let mut l = Ledger::new(o.index_budget);
    let mut names: Vec<&str> = Vec::with_capacity(pass_count.min(4096));
    let mut dropped: Vec<usize> = Vec::with_capacity(n / 2);
    for (i, line) in lines.iter().enumerate() {
        if keep[i] {
            continue;
        }
        dropped.push(i);
        if l.overflow {
            continue;
        }
        if flags[i] == NOISE_PASS {
            if let Some(nm) = test_name_ref(line) {
                names.push(nm);
            }
        } else if flags[i] == 0 && is_important_re(line) {
            l.push(line);
        }
        scan_ids(line, |id| l.push(id));
        scan_file_lines(line, |p| l.push(p));
    }
    // 逐条用例名不可能全量逐字可见（3000 个名字比原文还贵），但可以**无损**地
    // 编码成「前缀 + 数字区间」，模型照样知道每个用例名存在，也照样能定位。
    if !names.is_empty() {
        l.push_block(&encode_name_runs(&names, o.index_budget / 2));
    }

    let mut facts = harvest_facts(lines, Some(&imp));
    if pass_count > 20 {
        facts.count("passing_lines_omitted", pass_count as i64);
        if let Some(last) = lines
            .iter()
            .rev()
            .find(|l| is_pass_test_line(l))
            .and_then(|l| test_name_ref(l))
        {
            facts.notes.push(format!("last_test={}", truncate_chars(last, 60)));
        }
    }
    if !names.is_empty() {
        facts.count("test_names_indexed", names.len() as i64);
    }
    let text = join_lines(&render_selection(lines, &keep));
    with_index(text, facts, l, 2)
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
    "using cached",
    "progress ",
    "npm http ",
    "npm warn deprecated",
    "go: downloading ",
    "go: finding ",
    "go: extracting ",
    "yarn add ",
];

fn is_build_noise(line: &str) -> bool {
    let t = line.trim().to_lowercase();
    if BUILD_NOISE_PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    looks_like_progress(line)
}

fn compress_build(lines: &[String], o: &Options) -> CompressResult {
    let imp = mark_important(lines);
    let Some(mut keep) = select_mask(lines, &imp, 1, 10, 20, o.max_lines) else {
        return l1_result(lines, o);
    };
    // 长段安装/下载噪声强制省略；短段保留（避免输出全是省略标记）。
    let mut noise_omitted = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if imp[i] || !is_build_noise(&lines[i]) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < lines.len() && !imp[j] && is_build_noise(&lines[j]) {
            j += 1;
        }
        if j - i >= 8 {
            for k in i..j {
                if keep[k] {
                    keep[k] = false;
                }
            }
            noise_omitted += j - i;
        }
        i = j;
    }
    let mut dropped: Vec<usize> = Vec::new();
    for (i, kept) in keep.iter().enumerate() {
        if !kept {
            dropped.push(i);
        }
    }
    let mut facts = harvest_facts(lines, Some(&imp));
    if noise_omitted > 0 {
        facts.count("noise_lines_omitted", noise_omitted as i64);
    }
    let mut l = Ledger::new(o.index_budget);
    omitted_facts(lines, &dropped, &mut l, &mut facts);
    let text = join_lines(&render_selection(lines, &keep));
    with_index(text, facts, l, 2)
}

// ---- 日志输出 ----

fn compress_log(lines: &[String], o: &Options) -> CompressResult {
    let imp = mark_important(lines);
    let (folded, src, folded_away) = fold_templates_idx(lines, &imp, 3);
    let imp2 = mark_important(&folded);
    let Some(keep) = select_mask(&folded, &imp2, 1, 15, 20, o.max_lines) else {
        return l1_result(lines, o);
    };
    // 映射回原始行号：被折叠或被选行丢弃的原始行都要进事实索引。
    let mut keep_src = vec![false; lines.len()];
    for (k, s) in src.iter().enumerate() {
        if keep[k] {
            keep_src[*s] = true;
        }
    }
    for i in folded_away {
        keep_src[i] = false;
    }
    let mut dropped: Vec<usize> = Vec::new();
    for (i, kept) in keep_src.iter().enumerate() {
        if !kept {
            dropped.push(i);
        }
    }
    let mut facts = harvest_facts(lines, Some(&imp));
    let folded_count = lines.len().saturating_sub(folded.len());
    if folded_count > 0 {
        facts.count("duplicate_lines_folded", folded_count as i64);
    }
    let mut l = Ledger::new(o.index_budget);
    omitted_facts(lines, &dropped, &mut l, &mut facts);
    with_index(join_lines(&folded), facts, l, 2)
}

/// 折叠连续同模板行，并保留输出行到原始行号的映射（事实索引需要）。
pub fn fold_templates_idx(
    lines: &[String],
    important: &[bool],
    min_run: usize,
) -> (Vec<String>, Vec<usize>, Vec<usize>) {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut src: Vec<usize> = Vec::with_capacity(lines.len());
    let mut away: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let t = template(&lines[i]);
        let mut j = i + 1;
        while j < lines.len() && template(&lines[j]) == t && !important[j] {
            j += 1;
        }
        let n = j - i;
        if n >= min_run && !lines[i].trim().is_empty() {
            out.push(format!("{} [×{}]", lines[i], n));
            src.push(i);
            away.extend(i + 1..j);
        } else {
            for (k, l) in lines[i..j].iter().enumerate() {
                out.push(l.clone());
                src.push(i + k);
            }
        }
        i = j;
    }
    (out, src, away)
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
    ledger: &'a mut Ledger,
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
                    // 被省略记录的关键字段：逐字可见，而不是只能 retrieve。
                    json_pairs_into(&item.to_string(), self.ledger);
                    if let Ok(b) = serde_json::to_string(item) {
                        for id in extract_ids(&b) {
                            self.facts.add_id(&id);
                        }
                    }
                    if self.ledger.overflow {
                        break;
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
    let mut ledger = Ledger::new(o.index_budget);
    let mut tr = JsonTruncator {
        max: o.max_items,
        facts: &mut facts,
        ledger: &mut ledger,
    };
    v = tr.walk(&v, 0);
    match serde_json::to_string(&v) {
        Ok(text) => with_index(text, facts, ledger, 2),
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

    let mut facts = Facts::default();
    let mut ledger = Ledger::new(o.index_budget);
    for r in keep..count {
        if ledger.overflow || o.expired() {
            break;
        }
        let rec = &text[starts[r]..ends[r]];
        // 关键字段逐字可见（`id=33 sha=…`），重复取值自动去重。
        json_pairs_into(rec, &mut ledger);
        scan_ids(rec, |id| facts.add_id(id));
    }
    facts.count("items_kept", keep as i64);
    facts.count("items_omitted", omitted as i64);

    Some(with_index(
        format!("{prefix},\n{{\"_tokenless_omitted\":{omitted}}}]"),
        facts,
        ledger,
        2,
    ))
}

/// 扫描一条 JSON 记录里的标量字段，把 `key=value`（嵌套用 `a.b=`）推进事实索引。
///
/// 手写字节扫描（不解析成 `Value`）：1MB 数组里几千条记录逐条真解析要十几毫秒，
/// 而这里只需要“字段名 + 标量值”，线性扫一遍即可。数组元素与嵌套对象都要展开，
/// 否则 `tickets: ["#4800"]`、`meta.region` 这类关键事实会被静默丢掉。
fn json_pairs_into(s: &str, l: &mut Ledger) {
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut emitted = 0usize;
    json_walk(s, b, &mut i, "", 0, l, &mut emitted);
}

fn json_skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn json_walk(
    s: &str,
    b: &[u8],
    i: &mut usize,
    path: &str,
    depth: usize,
    l: &mut Ledger,
    emitted: &mut usize,
) {
    if depth > 4 || *emitted >= 12 || l.overflow {
        return;
    }
    json_skip_ws(b, i);
    if *i >= b.len() {
        return;
    }
    match b[*i] {
        b'{' => {
            *i += 1;
            loop {
                json_skip_ws(b, i);
                if *i >= b.len() || b[*i] == b'}' {
                    *i += 1;
                    return;
                }
                let Some((key, next)) = read_json_string(s, *i) else {
                    return;
                };
                *i = next;
                json_skip_ws(b, i);
                if *i >= b.len() || b[*i] != b':' {
                    return;
                }
                *i += 1;
                let child = if path.is_empty() {
                    key
                } else {
                    format!("{path}.{key}")
                };
                json_walk(s, b, i, &child, depth + 1, l, emitted);
                json_skip_ws(b, i);
                if *i < b.len() && b[*i] == b',' {
                    *i += 1;
                }
            }
        }
        b'[' => {
            *i += 1;
            loop {
                json_skip_ws(b, i);
                if *i >= b.len() || b[*i] == b']' {
                    *i += 1;
                    return;
                }
                json_walk(s, b, i, path, depth + 1, l, emitted);
                json_skip_ws(b, i);
                if *i < b.len() && b[*i] == b',' {
                    *i += 1;
                }
            }
        }
        b'"' => {
            let Some((val, next)) = read_json_string(s, *i) else {
                return;
            };
            *i = next;
            l.push(&format!("{}={}", path, truncate_chars(&val, 40)));
            *emitted += 1;
        }
        _ => {
            let start = *i;
            while *i < b.len() && !matches!(b[*i], b',' | b'}' | b']' | b' ' | b'\n' | b'\t') {
                *i += 1;
            }
            if *i > start && !path.is_empty() {
                l.push(&format!("{}={}", path, &s[start..*i]));
                *emitted += 1;
            }
        }
    }
}

/// 读一个 JSON 字符串字面量，返回（内容，结束偏移）。
fn read_json_string(s: &str, start: usize) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let mut i = start + 1;
    let mut out = String::new();
    let mut esc = false;
    while i < b.len() {
        let c = b[i];
        if esc {
            esc = false;
            match c {
                b'n' => out.push('\n'),
                b't' => out.push('\t'),
                _ => out.push(c as char),
            }
            i += 1;
            continue;
        }
        match c {
            b'\\' => esc = true,
            b'"' => return Some((out, i + 1)),
            _ => {
                let ch = s[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
        }
        i += 1;
    }
    None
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
    out.push(header.clone());
    out.extend(lines[1..1 + head].iter().cloned());
    out.push(format!("# tokenless: {omitted} rows omitted"));
    out.extend(lines[omitted_end..].iter().cloned());

    // 关键字段：主键列（第 1 列）+ 名字像 id/sha/hash/uuid 的列。
    let cols = csv_key_cols(&header);
    let mut ledger = Ledger::new(o.index_budget);
    let mut facts = Facts::default();
    for r in omitted_start..omitted_end {
        if ledger.overflow || o.expired() {
            break;
        }
        ledger.push(&csv_key_fields(&lines[r], &cols));
    }
    facts.count("rows_omitted", omitted as i64);
    with_index(join_lines(&out), facts, ledger, 2)
}

/// 从表头解析“关键列”：第 0 列 + 名字像标识符的列。
fn csv_key_cols(header: &str) -> Vec<usize> {
    let mut cols = vec![0usize];
    for (i, name) in header.split(',').enumerate() {
        if i == 0 {
            continue;
        }
        let n = name.trim().trim_matches('"').to_lowercase();
        let id_like = n == "id"
            || n == "sha"
            || n == "hash"
            || n == "uuid"
            || n == "key"
            || n == "token"
            || n == "code"
            || n == "ref"
            || n.ends_with("_id")
            || n.ends_with("_sha")
            || n.ends_with("_hash")
            || n.starts_with("id_");
        if id_like {
            cols.push(i);
        }
    }
    cols
}

fn csv_key_fields(row: &str, cols: &[usize]) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(cols.len());
    let mut idx = 0usize;
    let mut next_col = 0usize;
    let mut start = 0usize;
    // 单遍切列，只取需要的列。
    for (i, ch) in row.char_indices() {
        if ch != ',' {
            continue;
        }
        if next_col < cols.len() && cols[next_col] == idx {
            parts.push(row[start..i].trim().trim_matches('"'));
            next_col += 1;
        }
        idx += 1;
        start = i + 1;
    }
    if next_col < cols.len() && cols[next_col] == idx {
        parts.push(row[start..].trim().trim_matches('"'));
    }
    parts.join(",")
}

// ---- 搜索结果列表 ----

struct SearchGroup {
    file: String,
    indexes: Vec<usize>,
}

/// 拆出 `file:line[:col]: content` 的三段。
fn search_parts(line: &str) -> Option<(&str, &str, &str)> {
    if line.trim().is_empty() {
        return None;
    }
    let i = line.find(':')?;
    if i == 0 || !crate::classify::looks_like_path(&line[..i]) {
        return None;
    }
    let rest = &line[i + 1..];
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let line_no = &rest[..digits];
    let mut tail = &rest[digits..];
    // 可选 `:col`
    if let Some(stripped) = tail.strip_prefix(':') {
        let c = stripped.bytes().take_while(|b| b.is_ascii_digit()).count();
        if c > 0 {
            tail = &stripped[c..];
        }
    }
    Some((&line[..i], line_no, tail))
}

fn compress_search(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 || lines.len() < 20 {
        return l1_result(lines, o);
    }
    let mut groups: Vec<SearchGroup> = Vec::new();
    let mut index: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut free: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        match search_parts(l) {
            Some((file, _, _)) => {
                let gi = match index.get(file) {
                    Some(gi) => *gi,
                    None => {
                        groups.push(SearchGroup {
                            file: file.to_string(),
                            indexes: Vec::new(),
                        });
                        index.insert(file, groups.len() - 1);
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
    let mut ledger = Ledger::new(o.index_budget);
    let mut matches_kept = 0usize;
    let mut matches_dropped = 0usize;
    let mut files_dropped = 0usize;
    for (gi, g) in groups.iter().enumerate() {
        if gi >= max_files {
            files_dropped += 1;
            matches_dropped += g.indexes.len();
            continue;
        }
        for (k, idx) in g.indexes.iter().enumerate() {
            let last = k + 1 == g.indexes.len();
            if k < 3 || g.indexes.len() <= 4 || last || is_important_re(&lines[*idx]) {
                keep[*idx] = true;
                matches_kept += 1;
            } else {
                matches_dropped += 1;
            }
        }
        facts.add_file(&g.file);
    }
    // 被省略的匹配行：按文件分组进索引（`src/x.rs: 14:foo 15:bar …`）。
    // 同一文件的匹配共用一次文件路径；按文件而不是按行序分组。
    // 符号按「前缀 + 数字区间」紧凑编码（`handler_{0..7}@1,2,3`），
    // 1MB 检索列表的事实索引因此能小一个数量级。
    let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(8);
    let mut approx = 0usize;
    for g in &groups {
        for idx in &g.indexes {
            if ledger.overflow || o.expired() {
                break;
            }
            let line = &lines[*idx];
            if !keep[*idx] {
                if let Some((line_no, tail)) = search_line_tail(line) {
                    let sym = longest_symbol(tail).unwrap_or_else(|| tail.trim()).trim();
                    let cost = line_no.len() + sym.len().min(41) + 2;
                    if !pairs.is_empty() && (pairs.len() >= 8 || approx + cost > 150) {
                        emit_search_chunk(&mut ledger, &g.file, &pairs);
                        pairs.clear();
                        approx = 0;
                    }
                    pairs.push((line_no, sym));
                    approx += cost;
                }
                // 重要匹配行在选行阶段已经被强制保留（`keep`），这里只剩标识符。
                scan_ids(line, |id| ledger.push(id));
            }
        }
        if !pairs.is_empty() {
            emit_search_chunk(&mut ledger, &g.file, &pairs);
            pairs.clear();
            approx = 0;
        }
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
    with_index(join_lines(&out), facts, ledger, 2)
}

/// 把一组检索匹配编码成一条紧凑索引：`file: 12:foo 13,14:prefix{04..05}@15,16`。
///
/// 连续符号若共享前缀且结尾十进制数逐 1 递增，就压成 `前缀{起..止}`，
/// 行号用 `@` 后按顺序列出；不同规律的符号逐字保留，不丢信息。
fn emit_search_chunk(ledger: &mut Ledger, file: &str, pairs: &[(&str, &str)]) {
    if pairs.is_empty() {
        return;
    }
    let mut buf = String::with_capacity(180);
    buf.push_str(file);
    buf.push_str(": ");
    let mut first = true;
    let mut i = 0usize;
    while i < pairs.len() {
        let sym = pairs[i].1;
        if sym.len() <= 40 {
            if let Some((prefix, digits)) = split_trailing_digits(sym) {
                if !prefix.is_empty() {
                    let width = digits.len();
                    let mut j = i + 1;
                    let mut last = digits;
                    while j < pairs.len() {
                        let s2 = pairs[j].1;
                        if s2.len() > 40 {
                            break;
                        }
                        match split_trailing_digits(s2) {
                            Some((p2, d2))
                                if p2 == prefix && d2.len() == width && is_seq(digits, d2, j - i) =>
                            {
                                last = d2;
                                j += 1;
                            }
                            _ => break,
                        }
                    }
                    if j - i >= 3 {
                        if !first {
                            buf.push(';');
                        }
                        first = false;
                        buf.push_str(prefix);
                        buf.push('{');
                        buf.push_str(digits);
                        buf.push_str("..");
                        buf.push_str(last);
                        buf.push_str("}@");
                        for (k, (ln, _)) in pairs[i..j].iter().enumerate() {
                            if k > 0 {
                                buf.push(',');
                            }
                            buf.push_str(ln);
                        }
                        i = j;
                        continue;
                    }
                }
            }
        }
        // 公共前缀编码：同一文件里的符号大多同前缀（`handler_` / `test_`），
        // 前缀只写一次，其余部分按序排列，信息完全保留。
        if sym.len() <= 40 && sym.len() >= 4 {
            let mut p = sym;
            let mut j = i + 1;
            while j < pairs.len() {
                let s2 = pairs[j].1;
                if s2.len() > 40 {
                    break;
                }
                let c = common_prefix_len(p, s2);
                if c < 3 || s2.len() <= c {
                    break;
                }
                p = &p[..c];
                j += 1;
            }
            if j - i >= 3 && p.len() < sym.len() {
                if !first {
                    buf.push(';');
                }
                first = false;
                buf.push_str(p);
                buf.push('{');
                for (k, (_, s)) in pairs[i..j].iter().enumerate() {
                    if k > 0 {
                        buf.push(' ');
                    }
                    buf.push_str(&s[p.len()..]);
                }
                buf.push_str("}@");
                for (k, (ln, _)) in pairs[i..j].iter().enumerate() {
                    if k > 0 {
                        buf.push(',');
                    }
                    buf.push_str(ln);
                }
                i = j;
                continue;
            }
        }
        if !first {
            buf.push(';');
        }
        first = false;
        buf.push_str(pairs[i].0);
        buf.push(':');
        if sym.len() <= 40 {
            buf.push_str(sym);
        } else {
            for ch in sym.chars().take(40) {
                buf.push(ch);
            }
            buf.push('…');
        }
        i += 1;
    }
    ledger.push(&buf);
}

/// 两个字符串的公共前缀字节数（落在 UTF-8 边界上）。
fn common_prefix_len(a: &str, b: &str) -> usize {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut n = 0usize;
    while n < ab.len() && n < bb.len() && ab[n] == bb[n] {
        n += 1;
    }
    while n > 0 && !a.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// 取出 `行号` 与其后的内容（已知这一行是 `file:line: content` 形态时更省）。
fn search_line_tail(line: &str) -> Option<(&str, &str)> {
    let i = line.find(':')?;
    let rest = &line[i + 1..];
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let line_no = &rest[..digits];
    let mut tail = &rest[digits..];
    if let Some(stripped) = tail.strip_prefix(':') {
        let c = stripped.bytes().take_while(|b| b.is_ascii_digit()).count();
        if c > 0 {
            tail = &stripped[c..];
        }
    }
    Some((line_no, tail))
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
    let mut ledger = Ledger::new(o.index_budget);
    out.extend(lines[..commits[keep_commits]].iter().cloned());
    let omitted = commits[commits.len() - tail_commits] - commits[keep_commits];
    for i in keep_commits..commits.len() - tail_commits {
        let sha = lines[commits[i]].trim_start_matches("commit ").trim();
        if let Some(first) = sha.split_whitespace().next() {
            facts.add_id(first);
            ledger.push(first);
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
    with_index(join_lines(&out), facts, ledger, 2)
}

fn compress_diff(lines: &[String], o: &Options) -> CompressResult {
    if o.level < 2 {
        return l1_result(lines, o);
    }
    // 限制（有意为之）：diff 只省略**大段未改动上下文**（超过 8 行才裁到首尾各 3 行）。
    // `git diff` 默认 -U3，每个 hunk 的上下文本来就少，因此典型 diff 的节省率
    // 往往是 0%，走 pass 原样输出——这比删掉 +/- 语义行或改动内容安全。
    // 只有 `-U10` 以上、或大段连续未改动区域才会真正压缩。
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut context: Vec<String> = Vec::with_capacity(32);
    let mut context_src: Vec<usize> = Vec::with_capacity(32);
    let mut omitted = 0usize;
    let mut omitted_src: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let is_diff_line = l.starts_with("@@")
            || l.starts_with("diff ")
            || l.starts_with("index ")
            || l.starts_with("--- ")
            || l.starts_with("+++ ")
            || l.starts_with('\\')
            || l.starts_with('+')
            || l.starts_with('-');
        if is_diff_line {
            flush_context_src(&mut out, &mut context, &mut omitted, &mut context_src, &mut omitted_src);
            out.push(l.clone());
        } else {
            context.push(l.clone());
            context_src.push(i);
        }
    }
    flush_context_src(&mut out, &mut context, &mut omitted, &mut context_src, &mut omitted_src);
    if out.len() >= lines.len() {
        return l1_result(lines, o);
    }
    let mut facts = harvest_facts(lines, None);
    if omitted > 0 {
        facts.count("context_lines_omitted", omitted as i64);
    }
    let mut ledger = Ledger::new(o.index_budget);
    omitted_facts(lines, &omitted_src, &mut ledger, &mut facts);
    with_index(join_lines(&out), facts, ledger, 2)
}

/// 与 `flush_context` 相同，但同时记录被省略行的原始行号（事实索引要用）。
fn flush_context_src(
    out: &mut Vec<String>,
    context: &mut Vec<String>,
    omitted: &mut usize,
    src: &mut Vec<usize>,
    omitted_src: &mut Vec<usize>,
) {
    if context.is_empty() {
        return;
    }
    if context.len() <= 8 {
        out.extend(context.drain(..));
        src.clear();
        return;
    }
    out.extend(context[..3].iter().cloned());
    let cut = context.len() - 6;
    *omitted += cut;
    omitted_src.extend(src[3..3 + cut].iter().copied());
    out.push(format!("… {cut} context lines omitted …"));
    out.extend(context[context.len() - 3..].iter().cloned());
    context.clear();
    src.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// diff 只省略大段未改动上下文：`-U3` 的小 hunk 原样保留是**设计限制**。
    #[test]
    fn diff_omits_only_large_context_runs() {
        let mut lines: Vec<String> = Vec::new();
        for f in 0..3 {
            lines.push(format!("diff --git a/src/f{f}.rs b/src/f{f}.rs"));
            lines.push(format!("--- a/src/f{f}.rs"));
            lines.push(format!("+++ b/src/f{f}.rs"));
            lines.push("@@ -1,40 +1,41 @@".to_string());
            for i in 0..24 {
                if f == 0 && i == 10 {
                    // 被省略上下文里的 SHA 必须进事实索引（可见，不依赖 retrieve）。
                    lines.push(" let ctx = deadbeef12;".to_string());
                } else {
                    lines.push(format!(" let ctx_{f}_{i} = compute({i});"));
                }
            }
            lines.push(format!("+let added_{f} = 1;"));
            lines.push(format!("-let removed_{f} = legacy();"));
        }
        let text = lines.join("\n");
        let out = compress(CLASS_GIT_DIFF, &text, &Options::default());
        assert!(out.text.contains("context lines omitted"), "{}", out.text);
        assert!(out.text.contains("+let added_0"));
        assert!(out.text.contains("-let removed_0"));
        assert!(out.text.len() < text.len());
        assert!(
            out.facts.index.iter().any(|i| i.contains("deadbeef12")),
            "index={:?}",
            out.facts.index
        );
    }

    #[test]
    fn small_diff_hunks_stay_intact() {
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,3 +1,4 @@\n a\n b\n+new_line_7788\n c\n";
        let out = compress(CLASS_GIT_DIFF, text, &Options::default());
        assert_eq!(out.text.trim(), text.trim());
        assert!(out.facts.index.is_empty());
    }
}
