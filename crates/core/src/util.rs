//! 文本处理工具：ANSI 清洗、行归一化、重要行判定、模板折叠与标识符抽取。
//!
//! 这里的正则全部编译一次后复用（`OnceLock`），热路径不做额外分配。

use std::sync::OnceLock;

use regex::Regex;

/// 中文告警词：中文项目的日志里这些是最重要的信号。
///
/// 全部用手工扫描而不是逐行正则：1MB 日志上 `(?i)` 正则（尤其带中文分支时）
/// 实测超过 300ms，是 P1 性能问题的主因。
const IMPORTANT_CJK: &[&str] = &[
    "错误", "失败", "异常", "警告", "崩溃", "超时", "拒绝", "无法", "未找到", "找不到", "断言",
    "致命", "中止", "报错", "不通过", "未通过",
];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 单个单词是否是错误类关键词（大小写不敏感，按首字母分派）。
fn important_word(w: &[u8]) -> bool {
    let Some(first) = w.first() else { return false };
    match first.to_ascii_lowercase() {
        b'e' => {
            w.eq_ignore_ascii_case(b"error")
                || w.eq_ignore_ascii_case(b"err")
                || w.eq_ignore_ascii_case(b"exception")
        }
        b'f' => w.eq_ignore_ascii_case(b"fatal") || (w.len() >= 4 && w[..4].eq_ignore_ascii_case(b"fail")),
        b'p' => w.eq_ignore_ascii_case(b"panic"),
        b't' => w.eq_ignore_ascii_case(b"traceback") || w.eq_ignore_ascii_case(b"timeout"),
        b'w' => w.eq_ignore_ascii_case(b"warning") || w.eq_ignore_ascii_case(b"warn"),
        b'c' => w.eq_ignore_ascii_case(b"cannot"),
        b'd' => w.eq_ignore_ascii_case(b"denied"),
        b's' => w.eq_ignore_ascii_case(b"segmentation"),
        b'a' => w.len() >= 6 && w[..6].eq_ignore_ascii_case(b"assert"),
        _ => false,
    }
}

/// 单遍扫描 ASCII 单词，判定是否含错误关键词（含 `could not`、`exit code`）。
fn has_error_word(b: &[u8]) -> bool {
    let mut i = 0usize;
    let mut prev: Option<(usize, usize)> = None;
    while i < b.len() {
        if is_word_byte(b[i]) {
            let start = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            let w = &b[start..i];
            if important_word(w) {
                return true;
            }
            if let Some((ps, pe)) = prev {
                let p = &b[ps..pe];
                if (w.eq_ignore_ascii_case(b"not") && p.eq_ignore_ascii_case(b"could"))
                    || (w.eq_ignore_ascii_case(b"code") && p.eq_ignore_ascii_case(b"exit"))
                {
                    return true;
                }
            }
            prev = Some((start, i));
        } else {
            i += 1;
        }
    }
    false
}

fn has_digit(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_digit())
}

/// 汇总行（测试/构建结果）。
///
/// 同样只做一遍单词扫描：1MB 搜索列表有 4 万行，逐关键词 `windows` 扫描
/// 会退化为几十毫秒。
fn summary_hit(line: &str) -> bool {
    let b = line.as_bytes();
    let t = line.trim();
    if t == "PASS" || t == "FAIL" || (t.starts_with("ok ") && t.len() > 3) {
        return true;
    }
    let digit = has_digit(line);
    let mut i = 0usize;
    while i < b.len() {
        if is_word_byte(b[i]) {
            let start = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            let w = &b[start..i];
            let first = w[0].to_ascii_lowercase();
            if digit
                && w.len() >= 4
                && (w.eq_ignore_ascii_case(b"done") || w.eq_ignore_ascii_case(b"finished"))
            {
                return true;
            }
            // 先按（首字母, 长度）分派，再做大小写比较：绝大多数单词在长度这步就被排除。
            if digit {
                let hit = match (first, w.len()) {
                    (b'p', 6) => w.eq_ignore_ascii_case(b"passed"),
                    (b'p', 7) => w.eq_ignore_ascii_case(b"pending"),
                    (b'f', 6) => w.eq_ignore_ascii_case(b"failed"),
                    (b's', 7) => w.eq_ignore_ascii_case(b"skipped"),
                    (b'e', 5) => w.eq_ignore_ascii_case(b"error"),
                    (b't', 5) => w.eq_ignore_ascii_case(b"total"),
                    _ => false,
                };
                if hit {
                    return true;
                }
            }
            if first == b's' && w.len() >= 9 {
                if w.eq_ignore_ascii_case(b"succeeded") || w.eq_ignore_ascii_case(b"successfully") {
                    return true;
                }
            }
            let is_test_word = matches!(
                (first, w.len()),
                (b't', 4) | (b't', 5) | (b's', 5) | (b's', 6) | (b's', 8) | (b's', 9)
            );
            if is_test_word {
                let named = w.eq_ignore_ascii_case(b"test")
                    || w.eq_ignore_ascii_case(b"tests")
                    || w.eq_ignore_ascii_case(b"suite")
                    || w.eq_ignore_ascii_case(b"suites")
                    || w.eq_ignore_ascii_case(b"snapshot")
                    || w.eq_ignore_ascii_case(b"snapshots");
                if named {
                    // `tests:` / `snapshots :`
                    let rest = &b[i..];
                    if rest.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b':') {
                        return true;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    if line.is_ascii() {
        return false;
    }
    for kw in ["测试通过", "测试完成", "测试失败", "全部通过", "构建成功", "构建失败"] {
        if line.contains(kw) {
            return true;
        }
    }
    line.contains("个用例") || line.contains("个测试")
}

macro_rules! lazy_re {
    ($fn_name:ident, $cell:ident, $pat:expr) => {
        fn $fn_name() -> &'static Regex {
            static $cell: OnceLock<Regex> = OnceLock::new();
            $cell.get_or_init(|| Regex::new($pat).expect("内置正则是合法的"))
        }
    };
}

lazy_re!(
    ansi_re,
    ANSI_RE,
    "\x1b\\[[0-9;?]*[ -/]*[@-~]|\x1b\\][^\x07]*\x07|\x1b[@-_]"
);



fn id_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r"\b(?:[0-9a-f]{7,40}|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}|#\d{2,})\b",
        )
        .expect("内置正则是合法的")
    })
}

fn file_line_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?:^|[\s(])([A-Za-z0-9_./\-]+\.[A-Za-z0-9_]+:\d+(?::\d+)?)")
            .expect("内置正则是合法的")
    })
}

/// 判断一行是否是纯进度行（`100%`、`[ 12%]`、`....`、`.sxFE`）。
///
/// 手工扫描而非正则：1MB 日志里这类行最多，是热路径。
pub fn looks_like_progress(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let core = t
        .strip_prefix('[')
        .map(|s| s.strip_suffix(']').unwrap_or(s))
        .unwrap_or(t)
        .trim();
    if let Some(num) = core.strip_suffix('%') {
        let num = num.trim();
        return !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit());
    }
    // pytest / cargo 风格进度行：`tests/test_x.py ........ [ 45%]`
    if t.ends_with(']') && t.contains('%') && t.contains("...") {
        return true;
    }
    if t.len() >= 3 && t.bytes().all(|b| matches!(b, b'.' | b'o' | b'O')) {
        return true;
    }
    t.len() >= 4
        && t.bytes()
            .all(|b| matches!(b, b'.' | b's' | b'x' | b'F' | b'E'))
}

/// 判断一行是否是“逐条用例通过”的噪音行（`PASSED`、`✓ test_x`、`path::test_x PASSED`）。
///
/// 这类行数量最多、信息量最低，且不是错误；压缩时可以直接省略（可逆）。
pub fn is_pass_test_line(line: &str) -> bool {
    let t = line.trim_start();
    for p in ["PASS", "✓", "√"] {
        if let Some(rest) = t.strip_prefix(p) {
            if rest.starts_with([' ', '\t']) && !rest.trim().is_empty() {
                return true;
            }
        }
    }
    if line.contains("::") {
        for kw in ["PASSED", "PASS ", "ok ", "✓"] {
            if line.contains(kw) {
                return true;
            }
        }
    }
    false
}

/// 从“逐条用例通过”的行里取出用例名，供 facts 采样展示。
pub fn test_name(line: &str) -> Option<String> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(i) = t.find("::") {
        let name = t[i + 2..].split_whitespace().next().unwrap_or("");
        if !name.is_empty() {
            return Some(truncate_chars(name, 60));
        }
    }
    let mut it = t.split_whitespace();
    it.next();
    it.next().map(|s| truncate_chars(s, 60))
}

/// 去掉 ANSI 转义序列（CSI/SGR 与 OSC）。
pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    ansi_re().replace_all(s, "").into_owned()
}

/// 按行切分，同时归一化 CRLF / CR；空串返回空列表。
pub fn split_lines(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    if s.contains('\r') {
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        return normalized.split('\n').map(|l| l.to_string()).collect();
    }
    s.split('\n').map(|l| l.to_string()).collect()
}

/// 拼接行并去掉尾部空行。
pub fn join_lines(lines: &[String]) -> String {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines[..end].join("\n")
}

/// 归一化：去 ANSI、去行尾空白、连续空行压缩为一行。
pub fn normalize_lines(text: &str) -> Vec<String> {
    let raw = split_lines(&strip_ansi(text));
    let mut out = Vec::with_capacity(raw.len());
    let mut blank = 0usize;
    for line in raw {
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
            out.push(String::new());
            continue;
        }
        blank = 0;
        if trimmed.len() == line.len() {
            out.push(line);
        } else {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 命中“错误/失败/告警/断言”等必须保留的行。
pub fn is_important_re(line: &str) -> bool {
    let b = line.as_bytes();
    if has_error_word(b) {
        return true;
    }
    // pytest 错误行：`E   AssertionError ...` / `E   RuntimeError ...`
    if let Some(rest) = line.trim_start().strip_prefix('E') {
        if rest.starts_with("  ") {
            return true;
        }
    }
    // 纯 ASCII 行不可能含中文/全角符号：跳过多字节子串扫描（大日志热路径）。
    if line.is_ascii() {
        return false;
    }
    if line.contains('✗') || line.contains('×') || line.contains('●') {
        return true;
    }
    IMPORTANT_CJK.iter().any(|w| line.contains(w))
}

/// 命中测试/构建的汇总行。
pub fn is_summary_re(line: &str) -> bool {
    summary_hit(line)
}

/// 重要行 = 错误类 或 汇总类。
pub fn is_important(line: &str) -> bool {
    is_important_re(line) || is_summary_re(line)
}

/// 事实文本的截断与清洗（220 字符上限）。
pub fn trim_fact(s: &str) -> String {
    let cleaned = strip_ansi(s);
    let cleaned = cleaned.trim();
    truncate_chars(cleaned, 220)
}

/// 按字符边界截断，避免切断 UTF-8。
pub fn truncate_chars(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len().min(n * 4));
    let mut count = 0;
    for ch in s.chars() {
        if count >= n {
            out.push('…');
            return out;
        }
        out.push(ch);
        count += 1;
    }
    out
}

/// 折叠相邻完全相同的行，保留次数。返回新行与折叠次数。
pub fn fold_adjacent(lines: &[String]) -> (Vec<String>, usize) {
    if lines.is_empty() {
        return (Vec::new(), 0);
    }
    let mut out = Vec::with_capacity(lines.len());
    let mut folded = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        let mut j = i + 1;
        while j < lines.len() && lines[j] == lines[i] {
            j += 1;
        }
        let n = j - i;
        if n > 1 && !lines[i].trim().is_empty() {
            out.push(format!("{} [×{}]", lines[i], n));
            folded += n - 1;
        } else {
            out.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }
    (out, folded)
}

fn mark_range(keep: &mut [bool], lo: isize, hi: isize) {
    if keep.is_empty() {
        return;
    }
    let n = keep.len() as isize;
    let lo = lo.max(0);
    let hi = hi.min(n - 1);
    let mut i = lo;
    while i <= hi {
        keep[i as usize] = true;
        i += 1;
    }
}

/// 通用“重要行 + 头尾 + 省略标记”策略。
///
/// `max` 是期望保留的最大行数；超过 `max*2` 视为不划算，返回 `None` 让上层放行。
pub fn select_important(
    lines: &[String],
    important: &[bool],
    context: usize,
    head: usize,
    tail: usize,
    max: usize,
) -> Option<(Vec<String>, usize)> {
    let n = lines.len();
    let mut keep = vec![false; n];
    mark_range(&mut keep, 0, head as isize - 1);
    mark_range(&mut keep, n as isize - tail as isize, n as isize - 1);
    for (i, v) in important.iter().enumerate() {
        if *v {
            mark_range(&mut keep, i as isize - context as isize, i as isize + context as isize);
        }
    }
    // 相邻被丢弃的零散行直接保留，避免输出全是省略标记。
    let mut i = 0usize;
    while i < keep.len() {
        if keep[i] {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < keep.len() && !keep[j] {
            j += 1;
        }
        if j - i < 3 {
            for k in keep.iter_mut().take(j).skip(i) {
                *k = true;
            }
        }
        i = j;
    }
    let kept = keep.iter().filter(|v| **v).count();
    if max > 0 && kept > max * 2 {
        return None;
    }
    let mut text = String::new();
    let mut omitted = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if keep[idx] {
            if omitted > 0 {
                text.push_str(&format!("… {omitted} lines omitted …\n"));
                omitted = 0;
            }
            text.push_str(line);
            text.push('\n');
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        text.push_str(&format!("… {omitted} lines omitted …\n"));
    }
    let trimmed = text.trim_end_matches('\n').to_string();
    Some((split_lines(&trimmed), kept))
}

/// 归一化一行（时间戳、UUID、十六进制、数字、耗时），用于模板折叠。
///
/// 手工扫描而非正则，保证 1MB 日志下仍是毫秒级。
pub fn template(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() {
                let d = bytes[j];
                if d.is_ascii_digit()
                    || (b'a'..=b'f').contains(&d)
                    || (b'A'..=b'F').contains(&d)
                    || d == b'x'
                    || d == b'X'
                {
                    j += 1;
                } else {
                    break;
                }
            }
            out.push('#');
            i = j;
            continue;
        }
        // 保留原始 UTF-8：按字符推进。
        let ch = line[i..].chars().next().unwrap_or('\u{0}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 折叠连续同模板行（阈值 `min_run`），保留首行与次数。
pub fn fold_templates(lines: &[String], important: &[bool], min_run: usize) -> (Vec<String>, usize) {
    if lines.is_empty() {
        return (Vec::new(), 0);
    }
    let mut out = Vec::with_capacity(lines.len());
    let mut folded = 0usize;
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
            folded += n - 1;
        } else {
            out.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }
    (out, folded)
}

/// 逐行标记重要行。
pub fn mark_important(lines: &[String]) -> Vec<bool> {
    lines.iter().map(|l| is_important(l)).collect()
}

/// 抽取 SHA / UUID / 工单号等标识符。
pub fn extract_ids(s: &str) -> Vec<String> {
    id_re().find_iter(s).map(|m| m.as_str().to_string()).collect()
}

/// 抽取 `file:line` 形式的位置。
pub fn extract_file_lines(s: &str) -> Vec<String> {
    file_line_re()
        .captures_iter(s)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

/// 宽松的十进制解析（遇到非数字停止）。
pub fn atoi_safe(s: &str) -> i64 {
    let mut n: i64 = 0;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return n;
        }
        n = n * 10 + (b - b'0') as i64;
        if n > 1 << 30 {
            return 1 << 30;
        }
    }
    n
}

/// 文本里的行数（与 `bytes.Count('\n')` 语义一致，供 calibrate 使用）。
pub fn count_lines(bytes: &[u8]) -> usize {
    let mut n = bytes.iter().filter(|b| **b == b'\n').count();
    if !bytes.is_empty() && bytes[bytes.len() - 1] != b'\n' {
        n += 1;
    }
    n
}

/// 判断一行是否是我们自己插入的省略标记（不计入 kept 行数）。
pub fn is_omission_marker(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('…')
        || t.starts_with("[tokenless")
        || t.starts_with("# tokenless:")
        || t.starts_with("facts:")
}

/// 统计实际保留的内容行数（排除省略标记）。
pub fn count_kept(text: &str) -> usize {
    split_lines(text)
        .iter()
        .filter(|l| !is_omission_marker(l))
        .count()
}
