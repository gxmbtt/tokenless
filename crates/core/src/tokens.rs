//! 轻量、确定性的 token 估算。
//!
//! 不做 BPE 精确分词：热路径只需要“压缩前/后”的相对量，用于净收益门控。
//! 经验系数参考主流分词器在日志类文本上的平均表现（ASCII 约 3.7~4.2 char/token，
//! CJK 约 1 token/char），并刻意偏保守（宁可估高），避免“看起来省了其实没省”。

fn is_space_byte(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x4E00..=0x9FFF |   // 汉字
        0x3400..=0x4DBF |   // 扩展 A
        0x3040..=0x30FF |   // 假名
        0xAC00..=0xD7AF |   // 谚文
        0x3000..=0x303F |   // CJK 标点
        0xFF00..=0xFFEF     // 全角
    )
}

/// 返回文本的 token 估算值（非空时 ≥1）。
///
/// 用 1/8 token 为单位的整数累加（避免 1MB 热路径上的浮点开销）：
/// 空白 1/8、单词 1/4、标点 1/2、CJK 1、其它多字节 1/2。
pub fn estimate(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let bytes = s.as_bytes();
    let mut units: usize = 0;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c < 0x80 {
            if is_space_byte(c) {
                let mut j = i;
                while j < bytes.len() && is_space_byte(bytes[j]) {
                    j += 1;
                }
                units += j - i;
                i = j;
            } else if is_word_byte(c) {
                let mut j = i;
                while j < bytes.len() && is_word_byte(bytes[j]) {
                    j += 1;
                }
                units += (j - i) * 2;
                i = j;
            } else {
                let mut j = i;
                while j < bytes.len() && bytes[j] < 0x80 && !is_word_byte(bytes[j]) && !is_space_byte(bytes[j])
                {
                    j += 1;
                }
                units += (j - i) * 4;
                i = j;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\u{0}');
        units += if is_cjk(ch) { 8 } else { 4 };
        i += ch.len_utf8();
    }
    ((units + 7) / 8).max(1)
}

/// 计算节省百分比，保留一位小数。
pub fn savings_pct(before: usize, after: usize) -> f64 {
    if before == 0 {
        return 0.0;
    }
    let p = (before as f64 - after as f64) / before as f64 * 100.0;
    round1(p)
}

/// 四舍五入到 1 位小数。
pub fn round1(f: f64) -> f64 {
    (f * 10.0).round() / 10.0
}

/// 四舍五入到 2 位小数。
pub fn round2(f: f64) -> f64 {
    (f * 100.0).round() / 100.0
}
