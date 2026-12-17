package core

import (
	"encoding/json"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"

	"github.com/tokenless/tokenless/internal/tokens"
)

// GuardResult 是守卫校验结果。
type GuardResult struct {
	OK     bool
	Reason string
	Text   string
	Facts  Facts
}

func guardFail(reason string) GuardResult {
	return GuardResult{OK: false, Reason: reason}
}

// Guard 校验不变量：错误行、标识符、JSON 合法性与 UTF-8 边界。
//
// 校验对象是“真正会被模型看到的内容 + 恢复标记里的 facts”，
// 而不是内核内部暂存的信息 —— 否则等于自欺欺人。
func Guard(class, original, compressed string, facts Facts, level int) GuardResult {
	if strings.TrimSpace(compressed) == "" {
		return guardFail("empty_output")
	}
	if !utf8.ValidString(compressed) {
		return guardFail("invalid_utf8")
	}
	if class == ClassJSON && json.Valid([]byte(original)) && !json.Valid([]byte(compressed)) {
		return guardFail("invalid_json")
	}
	res := GuardResult{OK: true, Reason: "pass", Text: compressed, Facts: facts}

	hay := compressed + "\n" + renderFacts(res.Facts)
	missing := make([]string, 0, 8)
	seen := map[string]bool{}
	for _, line := range splitLines(original) {
		if !importantRe.MatchString(line) {
			continue
		}
		key := coverageKey(line)
		if key == "" || seen[key] {
			continue
		}
		if strings.Contains(hay, key) {
			continue
		}
		seen[key] = true
		missing = append(missing, key)
	}
	if len(missing) > 20 {
		return guardFail("error_lines_dropped")
	}
	if len(missing) > 0 {
		var b strings.Builder
		b.WriteString(compressed)
		b.WriteString("\n[tokenless] preserved errors:\n")
		for _, m := range missing {
			b.WriteString(m)
			b.WriteByte('\n')
			res.Facts.AddError(m)
		}
		res.Text = strings.TrimRight(b.String(), "\n")
	}

	// 标识符：原文里出现、压缩后正文里没有的，必须进 facts。
	factsText := renderFacts(res.Facts)
	missingIDs := 0
	for _, id := range uniqueIdentifiers(original) {
		if id == "" || strings.Contains(compressed, id) || strings.Contains(factsText, id) {
			continue
		}
		missingIDs++
		if missingIDs > 12 {
			return guardFail("identifiers_dropped")
		}
		res.Facts.AddID(id)
	}
	return res
}

func coverageKey(line string) string {
	t := strings.Join(strings.Fields(line), " ")
	return truncateRunes(t, 120)
}

func uniqueIdentifiers(s string) []string {
	seen := map[string]bool{}
	out := make([]string, 0, 16)
	for _, id := range idRe.FindAllString(s, -1) {
		if seen[id] {
			continue
		}
		seen[id] = true
		out = append(out, id)
		if len(out) >= 300 {
			break
		}
	}
	return out
}

// renderFacts 生成恢复标记里的 facts 行。内容有上限，避免标记自身变成噪音。
func renderFacts(f Facts) string {
	parts := make([]string, 0, 6)
	if len(f.Counts) > 0 {
		keys := make([]string, 0, len(f.Counts))
		for k := range f.Counts {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			n := f.Counts[k]
			if n > 0 {
				parts = append(parts, k+"="+strconv.Itoa(n))
			}
		}
	}
	if len(f.Files) > 0 {
		files := append([]string(nil), f.Files...)
		if len(files) > 4 {
			files = append(files[:4], "…")
		}
		parts = append(parts, "files="+strings.Join(files, ", "))
	}
	if len(f.Identifiers) > 0 {
		ids := append([]string(nil), f.Identifiers...)
		if len(ids) > 5 {
			ids = append(ids[:5], "…")
		}
		parts = append(parts, "ids="+strings.Join(ids, ","))
	}
	if len(f.Errors) > 0 {
		errs := make([]string, 0, 3)
		for i, e := range f.Errors {
			if i >= 2 {
				break
			}
			errs = append(errs, truncateRunes(e, 70))
		}
		parts = append(parts, "errors="+strings.Join(errs, " | "))
	}
	if len(parts) == 0 {
		return ""
	}
	s := "facts: " + strings.Join(parts, " · ")
	return truncateRunes(s, 260)
}

func estimateFacts(f Facts) int { return tokens.Estimate(renderFacts(f)) }
