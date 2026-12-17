package core

import (
	"fmt"
	"regexp"
	"strings"
)

// Compress 按类别与级别压缩文本。纯函数，不读写磁盘、不访问网络。
func Compress(class, text string, o Options) Result {
	lines := normalizeLines(text)
	res := Result{
		Text:       joinLines(lines),
		TotalLines: len(lines),
		KeptLines:  len(lines),
		Level:      o.Level,
	}
	if len(lines) == 0 || o.Level <= 0 || o.expired() {
		return res
	}
	switch class {
	case ClassTest:
		res = compressTest(lines, o)
	case ClassBuild:
		res = compressBuild(lines, o)
	case ClassSearchList:
		res = compressSearch(lines, o)
	case ClassGitDiff:
		res = compressDiff(lines, o)
	case ClassGitStatus:
		res = compressGitStatus(lines, o)
	case ClassGitLog:
		res = compressGitLog(lines, o)
	case ClassJSON:
		res = compressJSON(lines, o)
	case ClassCSV:
		res = compressCSV(lines, o)
	case ClassHTML:
		res = compressHTML(lines, o)
	case ClassLog:
		res = compressLog(lines, o)
	default:
		res = l1Result(lines, o)
	}
	if strings.TrimSpace(res.Text) == "" {
		res.Text = joinLines(lines)
	}
	res.TotalLines = len(lines)
	res.KeptLines = countKept(res.Text)
	res.RemovedLines = res.TotalLines - res.KeptLines
	if res.RemovedLines > 0 {
		res.Truncated = true
	}
	if res.Level == 0 {
		res.Level = o.Level
	}
	return res
}

func l1Result(lines []string, o Options) Result {
	out := lines
	if o.Dedupe {
		out, _ = foldAdjacent(out)
	}
	return Result{Text: joinLines(out), Level: 1}
}

func countKept(text string) int {
	n := 0
	for _, line := range splitLines(text) {
		if isOmissionMarker(line) {
			continue
		}
		n++
	}
	return n
}

func isOmissionMarker(line string) bool {
	t := strings.TrimSpace(line)
	return strings.HasPrefix(t, "…") ||
		strings.HasPrefix(t, "[tokenless") ||
		strings.HasPrefix(t, "# tokenless:") ||
		strings.HasPrefix(t, "facts:")
}

// harvestFacts 从原文抽取错误行、标识符与文件位置，供恢复标记与守卫使用。
func harvestFacts(lines []string) Facts {
	var f Facts
	for _, l := range lines {
		if importantRe.MatchString(l) {
			f.AddError(l)
		}
		for _, id := range extractIDs(l) {
			f.AddID(id)
		}
		for _, fp := range extractFileLines(l) {
			f.AddFile(fp)
		}
	}
	for _, l := range lines {
		if m := failCountRe.FindStringSubmatch(l); len(m) == 3 {
			f.Count("failed", atoiSafe(m[1]))
		}
		if m := passCountRe.FindStringSubmatch(l); len(m) == 3 {
			f.Count("passed", atoiSafe(m[1]))
		}
	}
	return f
}

// harvestDropped 只统计被省略区域的要点。
func harvestDropped(dropped []string, f *Facts) {
	for _, l := range dropped {
		if importantRe.MatchString(l) {
			f.AddError(l)
		}
		for _, id := range extractIDs(l) {
			f.AddID(id)
		}
		for _, fp := range extractFileLines(l) {
			f.AddFile(fp)
		}
	}
}

func fallbackLines(lines []string) []string { return lines }

// ---- 测试输出 ----

var (
	passLineRe  = regexp.MustCompile(`^\s*(PASS|✓|√)\s+\S`)
	failCountRe = regexp.MustCompile(`(?i)(\d+)\s+(?:failed|failures?|errors?)`)
	passCountRe = regexp.MustCompile(`(?i)(\d+)\s+(?:passed|passing)`)
)

func compressTest(lines []string, o Options) Result {
	imp := markImportant(lines)
	passCount := 0
	for i, l := range lines {
		if !imp[i] && passLineRe.MatchString(l) {
			passCount++
		}
	}
	dropPass := passCount > 20
	filtered := make([]string, 0, len(lines))
	dropped := make([]string, 0, 16)
	for _, l := range lines {
		if progressRe.MatchString(l) {
			dropped = append(dropped, l)
			continue
		}
		if dropPass && passLineRe.MatchString(l) && !importantRe.MatchString(l) {
			dropped = append(dropped, l)
			continue
		}
		filtered = append(filtered, l)
	}
	if o.Dedupe {
		filtered, _ = foldAdjacent(filtered)
	}
	impF := markImportant(filtered)
	out, _, ok := selectImportant(filtered, impF, 3, 8, 15, o.MaxLines)
	if !ok {
		return l1Result(lines, o)
	}
	facts := harvestFacts(lines)
	if dropPass {
		facts.Count("passing_lines_omitted", passCount)
	}
	harvestDropped(dropped, &facts)
	return Result{Text: joinLines(out), Facts: facts, Level: 2}
}

// ---- 构建输出 ----

var buildNoisePrefixes = []string{
	"downloading ", "downloaded ", "fetching ", "installing ", "building ", "compiling ",
	"linking ", "adding ", "updating ", "resolving ", "collecting ", "creating virtualenv",
	"requirement already satisfied", "already downloaded", "using cached", "progress ",
	"npm http ", "npm warn deprecated", "go: downloading ", "go: finding ",
}

func compressBuild(lines []string, o Options) Result {
	out := lines
	if o.Dedupe {
		out, _ = foldAdjacent(out)
	}
	imp := markImportant(out)
	collapsed, collapsedCount := collapseNoiseRuns(out, imp, 8)
	if o.Dedupe {
		collapsed, _ = foldAdjacent(collapsed)
	}
	imp2 := markImportant(collapsed)
	sel, _, ok := selectImportant(collapsed, imp2, 1, 10, 20, o.MaxLines)
	if !ok {
		return l1Result(lines, o)
	}
	facts := harvestFacts(out)
	if collapsedCount > 0 {
		facts.Count("noise_lines_omitted", collapsedCount)
	}
	return Result{Text: joinLines(sel), Facts: facts, Level: 2}
}

// collapseNoiseRuns 把连续 ≥minRun 的构建噪音行折叠成一行统计。
func collapseNoiseRuns(lines []string, imp []bool, minRun int) ([]string, int) {
	out := make([]string, 0, len(lines))
	removed := 0
	i := 0
	for i < len(lines) {
		if imp[i] || !isBuildNoise(lines[i]) {
			out = append(out, lines[i])
			i++
			continue
		}
		j := i
		for j < len(lines) && !imp[j] && isBuildNoise(lines[j]) {
			j++
		}
		n := j - i
		if n >= minRun {
			out = append(out, fmt.Sprintf("… %d build log lines omitted (%s … %s)",
				n, truncateRunes(strings.TrimSpace(lines[i]), 40), truncateRunes(strings.TrimSpace(lines[j-1]), 40)))
			removed += n
		} else {
			out = append(out, lines[i:j]...)
		}
		i = j
	}
	return out, removed
}

func isBuildNoise(line string) bool {
	t := strings.ToLower(strings.TrimSpace(line))
	for _, p := range buildNoisePrefixes {
		if strings.HasPrefix(t, p) {
			return true
		}
	}
	return progressRe.MatchString(line)
}

// ---- 日志输出 ----

func compressLog(lines []string, o Options) Result {
	imp := markImportant(lines)
	folded, foldedCount := foldTemplates(lines, imp, 3)
	if o.Dedupe {
		folded, _ = foldAdjacent(folded)
	}
	imp2 := markImportant(folded)
	sel, _, ok := selectImportant(folded, imp2, 1, 15, 20, o.MaxLines)
	if !ok {
		return l1Result(lines, o)
	}
	facts := harvestFacts(lines)
	if foldedCount > 0 {
		facts.Count("duplicate_lines_folded", foldedCount)
	}
	return Result{Text: joinLines(sel), Facts: facts, Level: 2}
}

// ---- HTML ----

var htmlEntityReplacer = strings.NewReplacer(
	"&amp;", "&", "&lt;", "<", "&gt;", ">", "&quot;", "\"", "&#39;", "'", "&nbsp;", " ",
)

func compressHTML(lines []string, o Options) Result {
	if !o.HTMLToMarkdown {
		// 默认只做 L1：HTML 转文本属于 L3，需要显式开启。
		return l1Result(lines, o)
	}
	text := htmlToText(strings.Join(lines, "\n"))
	inner := normalizeLines(text)
	imp := markImportant(inner)
	sel, _, ok := selectImportant(inner, imp, 1, 20, 20, o.MaxLines)
	if !ok {
		return l1Result(inner, o)
	}
	return Result{Text: joinLines(sel), Facts: harvestFacts(inner), Level: 3}
}

func htmlToText(s string) string {
	var b strings.Builder
	b.Grow(len(s) / 2)
	lower := strings.ToLower(s)
	skipUntil := ""
	for i := 0; i < len(s); {
		if skipUntil != "" {
			j := strings.Index(lower[i:], skipUntil)
			if j < 0 {
				break
			}
			i += j + len(skipUntil)
			skipUntil = ""
			continue
		}
		if s[i] == '<' {
			j := strings.IndexByte(s[i:], '>')
			if j < 0 {
				break
			}
			tag := strings.ToLower(strings.TrimSpace(s[i+1 : i+j]))
			switch {
			case strings.HasPrefix(tag, "script"):
				skipUntil = "</script>"
			case strings.HasPrefix(tag, "style"):
				skipUntil = "</style>"
			case strings.HasPrefix(tag, "br"), strings.HasPrefix(tag, "p"), strings.HasPrefix(tag, "/p"),
				strings.HasPrefix(tag, "div"), strings.HasPrefix(tag, "/div"), strings.HasPrefix(tag, "tr"),
				strings.HasPrefix(tag, "/tr"), strings.HasPrefix(tag, "li"), strings.HasPrefix(tag, "/li"),
				strings.HasPrefix(tag, "h1"), strings.HasPrefix(tag, "h2"), strings.HasPrefix(tag, "h3"):
				b.WriteByte('\n')
			case strings.HasPrefix(tag, "td"), strings.HasPrefix(tag, "th"):
				b.WriteByte(' ')
			}
			i += j + 1
			continue
		}
		b.WriteByte(s[i])
		i++
	}
	out := htmlEntityReplacer.Replace(b.String())
	outLines := splitLines(out)
	for i, l := range outLines {
		outLines[i] = strings.Join(strings.Fields(l), " ")
	}
	// 丢弃空行
	compact := outLines[:0]
	for _, l := range outLines {
		if l != "" {
			compact = append(compact, l)
		}
	}
	return strings.Join(compact, "\n")
}
