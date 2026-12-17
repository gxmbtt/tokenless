// Package core 是 tokenless 的内核：分类 → 策略 → 分级压缩 → 守卫 → 净收益门控。
//
// 设计原则：确定性（无网络、无模型、无随机）、失败即放行、只压缩当前这一条结果。
package core

import "time"

// 支持的输出类别。
const (
	ClassTest       = "test"
	ClassBuild      = "build"
	ClassSearchList = "search-list"
	ClassGitStatus  = "git-status"
	ClassGitLog     = "git-log"
	ClassGitDiff    = "git-diff"
	ClassJSON       = "json"
	ClassCSV        = "csv"
	ClassHTML       = "html"
	ClassLog        = "log"
	ClassUnknown    = "unknown"
)

// classDefaultLevel 是各类别在默认档下的压缩级别。
//
// 白名单依据设计文档 5.4：高收益低风险类别默认 L2（可逆省略），
// git status / git log 默认 L1（信息保持），未知类别不压缩。
func classDefaultLevel(class string) int {
	switch class {
	case ClassTest, ClassBuild, ClassSearchList, ClassJSON, ClassCSV, ClassGitDiff, ClassLog:
		return 2
	case ClassGitStatus, ClassGitLog:
		return 1
	case ClassHTML:
		return 1
	}
	return 0
}

// Options 是单次压缩参数。
type Options struct {
	Level          int
	MaxLines       int
	MaxItems       int
	Dedupe         bool
	HTMLToMarkdown bool
	ExitCode       *int
	HasStash       bool
	Deadline       time.Time
}

func (o Options) expired() bool {
	return !o.Deadline.IsZero() && time.Now().After(o.Deadline)
}

// Facts 记录“被压缩区域的要点”，用于恢复标记与守卫校验。
type Facts struct {
	Errors      []string
	Identifiers []string
	Files       []string
	Notes       []string
	Counts      map[string]int
}

// AddError 追加错误行（去重、上限 20）。
func (f *Facts) AddError(line string) {
	line = trimFact(line)
	if line == "" {
		return
	}
	for _, e := range f.Errors {
		if e == line {
			return
		}
	}
	if len(f.Errors) < 20 {
		f.Errors = append(f.Errors, line)
	}
}

// AddID 追加标识符（去重、上限 24）。
func (f *Facts) AddID(id string) {
	id = trimFact(id)
	if id == "" || len(id) > 80 {
		return
	}
	for _, e := range f.Identifiers {
		if e == id {
			return
		}
	}
	if len(f.Identifiers) < 24 {
		f.Identifiers = append(f.Identifiers, id)
	}
}

// AddFile 追加文件位置（去重、上限 16）。
func (f *Facts) AddFile(p string) {
	p = trimFact(p)
	if p == "" || len(p) > 160 {
		return
	}
	for _, e := range f.Files {
		if e == p {
			return
		}
	}
	if len(f.Files) < 16 {
		f.Files = append(f.Files, p)
	}
}

// Count 累加计数。
func (f *Facts) Count(key string, n int) {
	if f.Counts == nil {
		f.Counts = map[string]int{}
	}
	f.Counts[key] += n
}

// Result 是压缩后的文本与统计。
type Result struct {
	Text         string
	Facts        Facts
	TotalLines   int
	KeptLines    int
	RemovedLines int
	Truncated    bool
	Level        int
}
