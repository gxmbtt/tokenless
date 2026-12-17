package core

import (
	"encoding/json"
	"fmt"
	"strings"
)

// ---- JSON ----

type jsonTruncator struct {
	max   int
	facts *Facts
}

func (t *jsonTruncator) walk(v any, depth int) any {
	if depth > 5 {
		return v
	}
	switch val := v.(type) {
	case []any:
		if len(val) <= t.max {
			out := make([]any, len(val))
			for i, item := range val {
				out[i] = t.walk(item, depth+1)
			}
			return out
		}
		out := make([]any, 0, t.max+1)
		for i := 0; i < t.max; i++ {
			out = append(out, t.walk(val[i], depth+1))
		}
		t.collect(val[t.max:])
		out = append(out, map[string]any{"_tokenless_omitted": len(val) - t.max})
		return out
	case map[string]any:
		out := make(map[string]any, len(val))
		for k, item := range val {
			out[k] = t.walk(item, depth+1)
		}
		return out
	}
	return v
}

func (t *jsonTruncator) collect(items []any) {
	for _, item := range items {
		b, err := json.Marshal(item)
		if err != nil {
			continue
		}
		for _, id := range extractIDs(string(b)) {
			t.facts.AddID(id)
		}
	}
}

func compressJSON(lines []string, o Options) Result {
	raw := strings.Join(lines, "\n")
	if !json.Valid([]byte(raw)) {
		return l1Result(lines, o)
	}
	var v any
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	if err := dec.Decode(&v); err != nil {
		return l1Result(lines, o)
	}
	var facts Facts
	if o.Level >= 2 {
		tr := &jsonTruncator{max: o.MaxItems, facts: &facts}
		v = tr.walk(v, 0)
	}
	b, err := json.Marshal(v)
	if err != nil {
		return l1Result(lines, o)
	}
	return Result{Text: string(b), Facts: facts, Level: o.Level}
}

// ---- CSV ----

func compressCSV(lines []string, o Options) Result {
	if o.Level < 2 || len(lines) <= o.MaxItems+5 {
		return l1Result(lines, o)
	}
	header := lines[0]
	head := 15
	if head > len(lines)-1 {
		head = len(lines) - 1
	}
	tail := 3
	if head+tail >= len(lines) {
		return l1Result(lines, o)
	}
	omittedStart, omittedEnd := 1+head, len(lines)-tail
	omitted := omittedEnd - omittedStart
	if omitted <= 0 {
		return l1Result(lines, o)
	}
	out := make([]string, 0, head+tail+3)
	out = append(out, header)
	out = append(out, lines[1:1+head]...)
	out = append(out, fmt.Sprintf("# tokenless: %d rows omitted", omitted))
	out = append(out, lines[omittedEnd:]...)

	var facts Facts
	for _, l := range lines[omittedStart:omittedEnd] {
		first := strings.SplitN(l, ",", 2)[0]
		first = strings.Trim(strings.TrimSpace(first), `"`)
		if first != "" && len(first) <= 40 {
			facts.AddID(first)
		}
	}
	facts.Count("rows_omitted", omitted)
	return Result{Text: joinLines(out), Facts: facts, Level: 2}
}

// ---- 搜索结果列表 ----

type searchGroup struct {
	file    string
	indexes []int
}

func splitSearchLine(line string) (string, bool) {
	if strings.TrimSpace(line) == "" {
		return "", false
	}
	i := strings.IndexByte(line, ':')
	if i > 0 {
		rest := line[i+1:]
		digits := 0
		for digits < len(rest) && rest[digits] >= '0' && rest[digits] <= '9' {
			digits++
		}
		if digits > 0 && looksLikePath(line[:i]) {
			return line[:i], true
		}
	}
	if looksLikePath(line) && !strings.Contains(line, " ") {
		return line, true
	}
	return "", false
}

func compressSearch(lines []string, o Options) Result {
	if o.Level < 2 || len(lines) < 20 {
		return l1Result(lines, o)
	}
	var groups []*searchGroup
	index := map[string]*searchGroup{}
	var free []int // 无法识别的行，原样保留
	for i, l := range lines {
		file, ok := splitSearchLine(l)
		if !ok {
			free = append(free, i)
			continue
		}
		g, exists := index[file]
		if !exists {
			g = &searchGroup{file: file}
			index[file] = g
			groups = append(groups, g)
		}
		g.indexes = append(g.indexes, i)
	}
	if len(groups) == 0 {
		return l1Result(lines, o)
	}
	maxFiles := 40
	keep := make([]bool, len(lines))
	for _, i := range free {
		keep[i] = true
	}
	var facts Facts
	var dropped []string
	filesKept, matchesKept, matchesDropped, filesDropped := 0, 0, 0, 0
	for gi, g := range groups {
		if gi >= maxFiles {
			filesDropped++
			matchesDropped += len(g.indexes)
			dropped = append(dropped, linesAt(lines, g.indexes)...)
			continue
		}
		filesKept++
		for k, idx := range g.indexes {
			switch {
			case k < 2, len(g.indexes) <= 3, k == len(g.indexes)-1:
				keep[idx] = true
				matchesKept++
			case importantRe.MatchString(lines[idx]):
				keep[idx] = true
				matchesKept++
			default:
				matchesDropped++
				dropped = append(dropped, lines[idx])
			}
		}
		facts.AddFile(g.file)
	}
	harvestDropped(dropped, &facts)
	out := make([]string, 0, len(lines))
	omittedRun := 0
	flush := func() {
		if omittedRun > 0 {
			out = append(out, fmt.Sprintf("… %d matches omitted …", omittedRun))
			omittedRun = 0
		}
	}
	for i, l := range lines {
		if keep[i] {
			flush()
			out = append(out, l)
		} else {
			omittedRun++
		}
	}
	flush()
	if filesDropped > 0 {
		out = append(out, fmt.Sprintf("… %d more files, %d matches omitted …", filesDropped, matchesDropped))
	}
	if matchesKept == 0 {
		return l1Result(lines, o)
	}
	facts.Count("matches_kept", matchesKept)
	facts.Count("matches_omitted", matchesDropped)
	return Result{Text: joinLines(out), Facts: facts, Level: 2}
}

func linesAt(lines []string, idx []int) []string {
	out := make([]string, 0, len(idx))
	for _, i := range idx {
		out = append(out, lines[i])
	}
	return out
}

// ---- git ---- 

func compressGitStatus(lines []string, o Options) Result {
	if o.Level < 2 {
		return l1Result(lines, o)
	}
	head := 5
	if head > len(lines) {
		head = len(lines)
	}
	out := make([]string, 0, len(lines))
	out = append(out, lines[:head]...)
	untracked := map[string]int{}
	untrackedOrder := []string{}
	omitted := 0
	for _, l := range lines[head:] {
		if strings.HasPrefix(l, "?? ") {
			rest := strings.TrimSpace(strings.TrimPrefix(l, "?? "))
			dir := rest
			if i := strings.IndexByte(rest, '/'); i > 0 {
				dir = rest[:i] + "/"
			}
			if _, ok := untracked[dir]; !ok {
				untrackedOrder = append(untrackedOrder, dir)
			}
			untracked[dir]++
			omitted++
			continue
		}
		out = append(out, l)
	}
	for _, d := range untrackedOrder {
		out = append(out, fmt.Sprintf("?? %s (%d untracked)", d, untracked[d]))
	}
	if omitted > 0 {
		out = append(out, fmt.Sprintf("… %d untracked entries grouped by directory …", omitted))
	}
	if len(out) >= len(lines) {
		return l1Result(lines, o)
	}
	return Result{Text: joinLines(out), Facts: harvestFacts(lines), Level: 2}
}

func compressGitLog(lines []string, o Options) Result {
	if o.Level < 2 {
		return l1Result(lines, o)
	}
	var commits []int
	for i, l := range lines {
		if strings.HasPrefix(l, "commit ") {
			commits = append(commits, i)
		}
	}
	if len(commits) <= 40 {
		return l1Result(lines, o)
	}
	keepCommits := 25
	tailCommits := 5
	out := make([]string, 0, len(lines))
	var facts Facts
	out = append(out, lines[:commits[keepCommits]]...)
	omitted := commits[len(commits)-tailCommits] - commits[keepCommits]
	for i := keepCommits; i < len(commits)-tailCommits; i++ {
		sha := strings.TrimSpace(strings.TrimPrefix(lines[commits[i]], "commit "))
		facts.AddID(strings.Fields(sha)[0])
	}
	out = append(out, fmt.Sprintf("… %d commits omitted (SHAs in facts) …", len(commits)-keepCommits-tailCommits))
	out = append(out, lines[commits[len(commits)-tailCommits]:]...)
	facts.Count("commits_omitted", len(commits)-keepCommits-tailCommits)
	facts.Count("lines_omitted", omitted)
	return Result{Text: joinLines(out), Facts: facts, Level: 2}
}

func compressDiff(lines []string, o Options) Result {
	if o.Level < 2 {
		return l1Result(lines, o)
	}
	out := make([]string, 0, len(lines))
	context := make([]string, 0, 32)
	omitted := 0
	flush := func() {
		if len(context) == 0 {
			return
		}
		if len(context) <= 8 {
			out = append(out, context...)
		} else {
			out = append(out, context[:3]...)
			omitted += len(context) - 6
			out = append(out, fmt.Sprintf("… %d context lines omitted …", len(context)-6))
			out = append(out, context[len(context)-3:]...)
		}
		context = context[:0]
	}
	for _, l := range lines {
		switch {
		case strings.HasPrefix(l, "@@"), strings.HasPrefix(l, "diff "), strings.HasPrefix(l, "index "),
			strings.HasPrefix(l, "--- "), strings.HasPrefix(l, "+++ "), strings.HasPrefix(l, "\\"),
			strings.HasPrefix(l, "+"), strings.HasPrefix(l, "-"):
			flush()
			out = append(out, l)
		default:
			context = append(context, l)
		}
	}
	flush()
	if len(out) >= len(lines) {
		return l1Result(lines, o)
	}
	facts := harvestFacts(lines)
	if omitted > 0 {
		facts.Count("context_lines_omitted", omitted)
	}
	return Result{Text: joinLines(out), Facts: facts, Level: 2}
}
