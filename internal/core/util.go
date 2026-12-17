package core

import (
	"fmt"
	"regexp"
	"strings"
	"unicode/utf8"
)

// ansiRe 覆盖 CSI/SGR 与 OSC 序列。
var ansiRe = regexp.MustCompile("\x1b\\[[0-9;?]*[ -/]*[@-~]|\x1b\\][^\x07]*\x07|\x1b[@-_]")

// importantRe 命中“必须保留”的行：错误、失败、告警、断言等。
var importantRe = regexp.MustCompile(`(?i)(\berror\b|\berr\b|\bfailed\b|\bfailure\b|\bfatal\b|\bpanic\b|\bexception\b|\btraceback\b|\bassert\w*\b|\bwarning\b|\bwarn\b|\bcannot\b|\bcould not\b|\bdenied\b|\btimeout\b|\bsegmentation fault\b|\bexit code\b|\bFAIL(?:ED|URE)?\b|^\s*E\s{2,}|✗|×|●)`)

// summaryRe 命中测试/构建的汇总行。
var summaryRe = regexp.MustCompile(`(?i)(\d+\s+(passed|failed|skipped|pending|error)|\btests?\s*:|\bsuites?\s*:|\bsnapshots?\s*:|\bpass(ed)?\b.*\b\d+|\b(fail(ed|ures)?)\b.*\b\d+|^ok\s+\S+|^PASS$|^FAIL$|successfully|build succeeded|\bdone\b in \d|finished in \d|total\s+\d+)`)

// idRe 抽取 SHA / UUID / 工单号等标识符。
var idRe = regexp.MustCompile(`\b(?:[0-9a-f]{7,40}|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}|#\d{2,})\b`)

// fileLineRe 抽取 file:line。
var fileLineRe = regexp.MustCompile(`(?:^|[\s(])([A-Za-z0-9_./\-]+\.[A-Za-z0-9_]+:\d+(?::\d+)?)`)

// progressRe 命中纯进度行。
var progressRe = regexp.MustCompile(`^\s*(?:\d{1,3}%|\[\s*\d{1,3}%\]|[\\.oO]{3,}|[.sxFE]{4,})\s*$`)

func stripANSI(s string) string {
	if strings.IndexByte(s, 0x1b) < 0 {
		return s
	}
	return ansiRe.ReplaceAllString(s, "")
}

func splitLines(s string) []string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	s = strings.ReplaceAll(s, "\r", "\n")
	if s == "" {
		return nil
	}
	return strings.Split(s, "\n")
}

func joinLines(lines []string) string {
	// 去掉尾部空行，避免无意义空白。
	for len(lines) > 0 && strings.TrimSpace(lines[len(lines)-1]) == "" {
		lines = lines[:len(lines)-1]
	}
	if len(lines) == 0 {
		return ""
	}
	return strings.Join(lines, "\n")
}

func normalizeLines(text string) []string {
	raw := splitLines(stripANSI(text))
	out := make([]string, 0, len(raw))
	blank := 0
	for _, line := range raw {
		line = strings.TrimRight(line, " \t")
		if strings.TrimSpace(line) == "" {
			blank++
			if blank > 1 {
				continue
			}
			out = append(out, "")
			continue
		}
		blank = 0
		out = append(out, line)
	}
	return out
}

func isImportant(line string) bool {
	return importantRe.MatchString(line) || summaryRe.MatchString(line)
}

func trimFact(s string) string {
	s = strings.TrimSpace(stripANSI(s))
	const max = 220
	if utf8.RuneCountInString(s) > max {
		rs := []rune(s)
		s = string(rs[:max]) + "…"
	}
	return s
}

// foldAdjacent 折叠相邻完全相同的行，保留次数。返回新行与折叠次数。
func foldAdjacent(lines []string) ([]string, int) {
	if len(lines) == 0 {
		return lines, 0
	}
	out := make([]string, 0, len(lines))
	folded := 0
	i := 0
	for i < len(lines) {
		j := i + 1
		for j < len(lines) && lines[j] == lines[i] {
			j++
		}
		n := j - i
		if n > 1 && strings.TrimSpace(lines[i]) != "" {
			out = append(out, fmt.Sprintf("%s [×%d]", lines[i], n))
			folded += n - 1
		} else {
			for k := i; k < j; k++ {
				out = append(out, lines[k])
			}
		}
		i = j
	}
	return out, folded
}

// selectImportant 通用“重要行 + 头尾 + 省略标记”策略。
//
// max 是期望保留的最大行数（超过 max*2 视为不划算，返回 ok=false 让上层放行）。
func selectImportant(lines []string, important []bool, context, head, tail, max int) (out []string, kept int, ok bool) {
	keep := make([]bool, len(lines))
	mark := func(lo, hi int) {
		if lo < 0 {
			lo = 0
		}
		if hi >= len(lines) {
			hi = len(lines) - 1
		}
		for i := lo; i <= hi; i++ {
			keep[i] = true
		}
	}
	mark(0, head-1)
	mark(len(lines)-tail, len(lines)-1)
	for i, v := range important {
		if v {
			mark(i-context, i+context)
		}
	}
	// 相邻被丢弃的零散行直接保留，避免输出全是省略标记。
	for i := 0; i < len(keep); {
		if keep[i] {
			i++
			continue
		}
		j := i
		for j < len(keep) && !keep[j] {
			j++
		}
		if j-i < 3 {
			for k := i; k < j; k++ {
				keep[k] = true
			}
		}
		i = j
	}
	kept = 0
	for _, v := range keep {
		if v {
			kept++
		}
	}
	if max > 0 && kept > max*2 {
		return nil, kept, false
	}
	var b strings.Builder
	omitted := 0
	for i, line := range lines {
		if keep[i] {
			if omitted > 0 {
				b.WriteString(fmt.Sprintf("… %d lines omitted …\n", omitted))
				omitted = 0
			}
			b.WriteString(line)
			b.WriteByte('\n')
		} else {
			omitted++
		}
	}
	if omitted > 0 {
		b.WriteString(fmt.Sprintf("… %d lines omitted …\n", omitted))
	}
	return splitLines(strings.TrimSuffix(b.String(), "\n")), kept, true
}

// template 归一化一行（时间戳、UUID、十六进制、数字、耗时），用于模板折叠。
// 手工扫描而非正则，保证 1MB 日志下仍是毫秒级。
func template(line string) string {
	var b strings.Builder
	b.Grow(len(line))
	i := 0
	for i < len(line) {
		c := line[i]
		if c >= '0' && c <= '9' {
			j := i
			for j < len(line) {
				d := line[j]
				if d >= '0' && d <= '9' || d >= 'a' && d <= 'f' || d >= 'A' && d <= 'F' || d == 'x' || d == 'X' {
					j++
				} else {
					break
				}
			}
			b.WriteByte('#')
			i = j
			continue
		}
		b.WriteByte(c)
		i++
	}
	return b.String()
}

// foldTemplates 折叠连续同模板行（阈值 3），保留首行与次数。
func foldTemplates(lines []string, important []bool, minRun int) ([]string, int) {
	if len(lines) == 0 {
		return lines, 0
	}
	out := make([]string, 0, len(lines))
	folded := 0
	i := 0
	for i < len(lines) {
		t := template(lines[i])
		j := i + 1
		for j < len(lines) && template(lines[j]) == t && !important[j] {
			j++
		}
		n := j - i
		if n >= minRun && strings.TrimSpace(lines[i]) != "" {
			out = append(out, fmt.Sprintf("%s [×%d]", lines[i], n))
			folded += n - 1
		} else {
			out = append(out, lines[i:j]...)
		}
		i = j
	}
	return out, folded
}

func markImportant(lines []string) []bool {
	out := make([]bool, len(lines))
	for i, l := range lines {
		out[i] = isImportant(l)
	}
	return out
}

// truncateRunes 按字符边界截断，避免切断 UTF-8。
func truncateRunes(s string, n int) string {
	if n <= 0 || utf8.RuneCountInString(s) <= n {
		return s
	}
	rs := []rune(s)
	return string(rs[:n]) + "…"
}

func extractIDs(s string) []string {
	matches := idRe.FindAllString(s, -1)
	return matches
}

func extractFileLines(s string) []string {
	sub := fileLineRe.FindAllStringSubmatch(s, -1)
	out := make([]string, 0, len(sub))
	for _, m := range sub {
		if len(m) > 1 {
			out = append(out, m[1])
		}
	}
	return out
}

func atoiSafe(s string) int {
	n := 0
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return n
		}
		n = n*10 + int(s[i]-'0')
		if n > 1<<30 {
			return 1 << 30
		}
	}
	return n
}
