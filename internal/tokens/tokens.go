// Package tokens 提供轻量、确定性的 token 估算。
//
// 不做 BPE 精确分词：热路径只需要“压缩前/后”的相对量，用于净收益门控。
// 经验系数参考主流分词器在日志类文本上的平均表现（ASCII 约 3.7~4.2 char/token，
// CJK 约 1 token/char），并刻意偏保守（宁可估高），避免“看起来省了其实没省”。
package tokens

import (
	"math"
	"unicode/utf8"
)

// Estimate 返回文本的 token 估算值（≥1）。
func Estimate(s string) int {
	if s == "" {
		return 0
	}
	f := 0.0
	i, n := 0, len(s)
	for i < n {
		c := s[i]
		if c < 0x80 {
			switch {
			case isSpaceByte(c):
				j := i
				for j < n && isSpaceByte(s[j]) {
					j++
				}
				f += float64(j-i) / 8.0
				i = j
			case isWordByte(c):
				j := i
				for j < n && isWordByte(s[j]) {
					j++
				}
				f += float64(j-i) / 4.0
				i = j
			default:
				j := i
				for j < n && s[j] < 0x80 && !isWordByte(s[j]) && !isSpaceByte(s[j]) {
					j++
				}
				f += float64(j-i) / 2.0
				i = j
			}
			continue
		}
		r, size := utf8.DecodeRuneInString(s[i:])
		if isCJK(r) {
			f++
		} else {
			f += 0.5
		}
		i += size
	}
	t := int(math.Ceil(f))
	if t < 1 {
		t = 1
	}
	return t
}

func isSpaceByte(c byte) bool {
	return c == ' ' || c == '\t' || c == '\n' || c == '\r'
}

func isWordByte(c byte) bool {
	return c >= '0' && c <= '9' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c == '_'
}

func isCJK(r rune) bool {
	switch {
	case r >= 0x4E00 && r <= 0x9FFF, // 汉字
		r >= 0x3400 && r <= 0x4DBF, // 扩展 A
		r >= 0x3040 && r <= 0x30FF, // 假名
		r >= 0xAC00 && r <= 0xD7AF, // 谚文
		r >= 0x3000 && r <= 0x303F, // CJK 标点
		r >= 0xFF00 && r <= 0xFFEF: // 全角
		return true
	}
	return false
}

// SavingsPct 计算节省百分比，保留一位小数。
func SavingsPct(before, after int) float64 {
	if before <= 0 {
		return 0
	}
	p := float64(before-after) / float64(before) * 100
	return math.Round(p*10) / 10
}
