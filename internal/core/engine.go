package core

import (
	"fmt"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/tokenless/tokenless/internal/config"
	"github.com/tokenless/tokenless/internal/proto"
	"github.com/tokenless/tokenless/internal/stash"
	"github.com/tokenless/tokenless/internal/stats"
	"github.com/tokenless/tokenless/internal/tokens"
)

const (
	pctPlaceholder = "{{pct}}"
	idPlaceholder  = "00000000"
)

// Engine 是内核装配体。无网络、无模型调用；所有 IO 都在本地数据目录。
type Engine struct {
	Cfg   *config.Config
	Stash *stash.Store
	Stats *stats.Store
}

// New 按配置装配内核。
func New(cfg *config.Config) *Engine {
	if cfg == nil {
		cfg = config.Default()
	}
	e := &Engine{Cfg: cfg}
	if cfg.Stash.Enabled {
		e.Stash = stash.New(config.StashDir(),
			time.Duration(cfg.Stash.TTLHours)*time.Hour,
			cfg.Stash.MaxBytes,
			cfg.Policy.ProtectPatterns)
	}
	if cfg.Stats.Enabled {
		e.Stats = stats.Open(config.StatsPath(), config.SessionDir())
	}
	return e
}

// Process 是内核唯一入口。任何异常都返回 pass（fail-open）。
func (e *Engine) Process(req *proto.Request, mode string) (resp *proto.Response) {
	start := time.Now()
	defer func() {
		if r := recover(); r != nil {
			resp = proto.Pass()
		}
	}()
	if e == nil || e.Cfg == nil || req == nil {
		return proto.Pass()
	}
	if !e.Cfg.General.Enabled || config.DisabledByEnv() || req.Event != "post-tool" {
		return proto.Pass()
	}
	text := req.Result.Combined()
	if strings.TrimSpace(text) == "" || strings.IndexByte(text, 0) >= 0 {
		return proto.Pass()
	}
	cls := Classify(req.Tool, req.Input, text)
	if cls.Class == ClassFileRead || cls.Level == 0 || containsStr(e.Cfg.Policy.DisabledClasses, cls.Class) {
		return proto.Pass()
	}
	before := tokens.Estimate(text)
	if before < e.Cfg.Policy.PassThroughUnderTokens {
		return proto.Pass()
	}

	// 同命令重跑检测：上次压过、3 轮内又跑同一命令 → 本次放行，避免模型反复执行。
	cmdHash := ""
	if cls.Command != "" && req.SessionID != "" && e.Stats != nil {
		cmdHash = stats.CmdHash(cls.Command)
		if e.Stats.SeenRecently(req.SessionID, cmdHash, e.Cfg.Compress.RerunWindow) {
			return proto.Pass()
		}
	}

	deadline := start.Add(time.Duration(e.Cfg.FailOpen.TimeoutMs) * time.Millisecond)
	original := text
	truncatedInput := false
	if len(text) > e.Cfg.FailOpen.MaxInputBytes {
		text = headTail(text, e.Cfg.FailOpen.MaxInputBytes)
		truncatedInput = true
	}

	level := cls.Level
	if level > e.Cfg.Policy.LevelMax {
		level = e.Cfg.Policy.LevelMax
	}
	// 没有 stash 就没有可逆性，只允许 L1（信息保持）。
	if e.Stash == nil && level > 1 {
		level = 1
	}
	shadow := mode == "shadow" || e.Cfg.General.Shadow

	o := Options{
		Level:          level,
		MaxLines:       e.Cfg.Compress.MaxLines,
		MaxItems:       e.Cfg.Compress.MaxItems,
		Dedupe:         e.Cfg.Compress.Dedupe,
		HTMLToMarkdown: e.Cfg.Compress.HTMLToMarkdown,
		ExitCode:       req.Result.ExitCode,
		HasStash:       e.Stash != nil,
		Deadline:       deadline,
	}
	res := Compress(cls.Class, text, o)
	if time.Now().After(deadline) {
		return proto.Pass()
	}
	guard := Guard(cls.Class, text, res.Text, res.Facts, level)
	if truncatedInput {
		guard.Facts.Notes = append(guard.Facts.Notes, "input truncated")
	}
	if !guard.OK {
		e.record(req, mode, cls, level, before, before, "pass", guard.Reason, "", res, false, start)
		return proto.Pass()
	}
	content := guard.Text
	if content == "" || strings.TrimSpace(content) == strings.TrimSpace(text) {
		return proto.Pass()
	}
	if tokens.Estimate(content) >= before {
		return proto.Pass()
	}

	marker := buildMarker(idPlaceholder, cls.Class, req.Result.ExitCode, countKept(content), res.TotalLines, guard.Facts)
	after := tokens.Estimate(content + "\n" + marker)
	if !e.netWin(before, after) {
		e.noteCommand(req, cmdHash, false)
		return proto.Pass()
	}

	stashID := ""
	if e.Stash != nil {
		if entry, err := e.Stash.Put(original, cls.Class, req.Tool, req.Host, req.SessionID); err == nil {
			stashID = entry.ID
		}
	}
	if stashID == "" {
		marker = buildMarker("", cls.Class, req.Result.ExitCode, countKept(content), res.TotalLines, guard.Facts)
	} else {
		marker = strings.ReplaceAll(marker, idPlaceholder, stashID)
	}

	output := content + "\n" + marker
	after = tokens.Estimate(output)
	pct := tokens.SavingsPct(before, after)
	if !e.netWin(before, after) {
		e.noteCommand(req, cmdHash, false)
		return proto.Pass()
	}
	output = strings.ReplaceAll(output, pctPlaceholder, fmt.Sprintf("%.1f", pct))

	meta := &proto.Meta{
		Class:        cls.Class,
		Level:        level,
		TokensBefore: before,
		TokensAfter:  after,
		SavedPct:     pct,
		Stash:        stashID,
		LatencyMs:    elapsedMs(start),
		Guard:        "pass",
		RemovedLines: res.RemovedLines,
		KeptLines:    countKept(content),
		TotalLines:   res.TotalLines,
		ExitCode:     req.Result.ExitCode,
		Shadow:       shadow,
		Notes:        guard.Facts.Notes,
	}
	if shadow {
		e.record(req, mode, cls, level, before, after, "pass", "pass", stashID, res, true, start)
		return proto.Pass()
	}
	e.record(req, mode, cls, level, before, after, "replace", "pass", stashID, res, false, start)
	e.noteCommand(req, cmdHash, true)
	return &proto.Response{V: proto.Version, Action: proto.ActionReplace, Output: output, Meta: meta}
}

func (e *Engine) netWin(before, after int) bool {
	if before <= 0 {
		return false
	}
	saved := before - after
	return saved >= e.Cfg.Policy.NetWinMinTokens && tokens.SavingsPct(before, after) >= e.Cfg.Policy.MinSavedPct
}

func (e *Engine) noteCommand(req *proto.Request, cmdHash string, replaced bool) {
	if e.Stats == nil || req == nil || cmdHash == "" || req.SessionID == "" {
		return
	}
	_ = e.Stats.NoteCommand(req.SessionID, cmdHash, replaced)
}

func (e *Engine) record(req *proto.Request, mode string, cls Classification, level, before, after int, action, guard string, stashID string, res Result, shadow bool, start time.Time) {
	if e.Stats == nil || e.Cfg == nil || !e.Cfg.Stats.Enabled {
		return
	}
	modeName := mode
	if modeName == "" {
		modeName = "hook"
	}
	_ = e.Stats.Append(stats.Record{
		Host:         req.Host,
		Event:        req.Event,
		Tool:         req.Tool,
		Session:      req.SessionID,
		Class:        cls.Class,
		Level:        level,
		Mode:         modeName,
		Action:       action,
		TokensBefore: before,
		TokensAfter:  after,
		SavedPct:     tokens.SavingsPct(before, after),
		Guard:        guard,
		Stash:        stashID,
		LatencyMs:    elapsedMs(start),
		Lines:        res.TotalLines,
		Kept:         countKept(res.Text),
		ExitCode:     req.Result.ExitCode,
		Tag:          e.Cfg.General.Tag,
		Shadow:       shadow,
	})
}

func elapsedMs(start time.Time) float64 {
	return float64(time.Since(start).Microseconds()) / 1000.0
}

// buildMarker 生成恢复标记。标记计入压缩成本，且必须 ≤40 token（有错误时放宽）。
func buildMarker(id, class string, exit *int, kept, total int, f Facts) string {
	exitStr := "?"
	if exit != nil {
		exitStr = strconv.Itoa(*exit)
	}
	idPart := id
	if idPart == "" {
		idPart = "none"
	}
	line := fmt.Sprintf("[tokenless:%s] %s exit=%s %d/%d lines · saved=%s%% · full: tokenless retrieve %s",
		idPart, class, exitStr, kept, total, pctPlaceholder, idPart)
	if idPart == "none" {
		line = fmt.Sprintf("[tokenless] %s exit=%s %d/%d lines · saved=%s%% (stash disabled)",
			class, exitStr, kept, total, pctPlaceholder)
	}
	facts := renderFacts(f)
	if facts == "" {
		return line
	}
	withFacts := line + "\n" + facts
	if tokens.Estimate(withFacts) <= 40 || len(f.Errors) > 0 {
		return withFacts
	}
	return line
}

// headTail 保留头尾，中间截断；按 rune 边界切片，绝不切断 UTF-8。
func headTail(s string, limit int) string {
	if len(s) <= limit {
		return s
	}
	half := limit / 2
	headEnd := half
	for headEnd > 0 && !utf8.RuneStart(s[headEnd]) {
		headEnd--
	}
	tailStart := len(s) - half
	for tailStart < len(s) && !utf8.RuneStart(s[tailStart]) {
		tailStart++
	}
	return s[:headEnd] + "\n… [tokenless] input truncated …\n" + s[tailStart:]
}

func containsStr(list []string, s string) bool {
	for _, v := range list {
		if v == s {
			return true
		}
	}
	return false
}
