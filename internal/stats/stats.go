// Package stats 负责本地统计（JSONL 追加）与会话级重跑检测。
//
// 只写本地文件，无网络、无遥测；文件权限 0600。
package stats

import (
	"bufio"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// Record 是一次处理记录。
type Record struct {
	TS           string  `json:"ts"`
	Host         string  `json:"host,omitempty"`
	Event        string  `json:"event,omitempty"`
	Tool         string  `json:"tool,omitempty"`
	Session      string  `json:"session,omitempty"`
	Class        string  `json:"class,omitempty"`
	Level        int     `json:"level"`
	Mode         string  `json:"mode,omitempty"`
	Action       string  `json:"action"`
	TokensBefore int     `json:"tb"`
	TokensAfter  int     `json:"ta"`
	SavedPct     float64 `json:"pct"`
	Guard        string  `json:"guard,omitempty"`
	Stash        string  `json:"stash,omitempty"`
	LatencyMs    float64 `json:"ms"`
	Lines        int     `json:"lines,omitempty"`
	Kept         int     `json:"kept,omitempty"`
	ExitCode     *int    `json:"exit,omitempty"`
	Tag          string  `json:"tag,omitempty"`
	Shadow       bool    `json:"shadow,omitempty"`
}

// Store 是统计文件。
type Store struct {
	Path       string
	SessionDir string
}

// Open 打开（或准备）统计文件。
func Open(path, sessionDir string) *Store {
	return &Store{Path: path, SessionDir: sessionDir}
}

// Append 追加一条记录。
func (s *Store) Append(r Record) error {
	if s == nil || s.Path == "" {
		return nil
	}
	if r.TS == "" {
		r.TS = time.Now().UTC().Format(time.RFC3339)
	}
	b, err := json.Marshal(r)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(s.Path), 0o700); err != nil {
		return err
	}
	f, err := os.OpenFile(s.Path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	defer f.Close()
	if _, err := f.Write(append(b, '\n')); err != nil {
		return err
	}
	return nil
}

// Records 读取全部记录（跳过损坏行）。
func (s *Store) Records() ([]Record, error) {
	if s == nil || s.Path == "" {
		return nil, nil
	}
	f, err := os.Open(s.Path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	defer f.Close()
	var out []Record
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 64*1024), 8*1024*1024)
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var r Record
		if err := json.Unmarshal([]byte(line), &r); err != nil {
			continue
		}
		out = append(out, r)
	}
	return out, sc.Err()
}

// ClassStat 是按类别聚合的统计。
type ClassStat struct {
	Count        int     `json:"count"`
	TokensBefore int     `json:"tokens_before"`
	TokensAfter  int     `json:"tokens_after"`
	Saved        int     `json:"saved"`
	SavedPct     float64 `json:"saved_pct"`
}

// HostStat 是按宿主聚合的统计。
type HostStat struct {
	Count int `json:"count"`
	Saved int `json:"saved"`
}

// Summary 是总览。
type Summary struct {
	Count        int                  `json:"count"`
	Replaced     int                  `json:"replaced"`
	Passed       int                  `json:"passed"`
	TokensBefore int                  `json:"tokens_before"`
	TokensAfter  int                  `json:"tokens_after"`
	Saved        int                  `json:"saved"`
	SavedPct     float64              `json:"saved_pct"`
	LatencyP50   float64              `json:"latency_p50_ms"`
	LatencyP95   float64              `json:"latency_p95_ms"`
	LatencyP99   float64              `json:"latency_p99_ms"`
	ByClass      map[string]ClassStat `json:"by_class"`
	ByHost       map[string]HostStat  `json:"by_host"`
}

// Summarize 汇总记录。tag 非空时只统计该 tag。
func Summarize(records []Record, tag string) Summary {
	sum := Summary{ByClass: map[string]ClassStat{}, ByHost: map[string]HostStat{}}
	var lat []float64
	for _, r := range records {
		if tag != "" && r.Tag != tag {
			continue
		}
		sum.Count++
		if r.Action == "replace" {
			sum.Replaced++
		} else {
			sum.Passed++
		}
		before, after := r.TokensBefore, r.TokensAfter
		if r.Action == "pass" && !r.Shadow {
			// pass 记录不参与节省计算，仅计数
			continue
		}
		sum.TokensBefore += before
		sum.TokensAfter += after
		cs := sum.ByClass[r.Class]
		cs.Count++
		cs.TokensBefore += before
		cs.TokensAfter += after
		cs.Saved += before - after
		sum.ByClass[r.Class] = cs
		hs := sum.ByHost[r.Host]
		hs.Count++
		hs.Saved += before - after
		sum.ByHost[r.Host] = hs
		lat = append(lat, r.LatencyMs)
	}
	sum.Saved = sum.TokensBefore - sum.TokensAfter
	if sum.TokensBefore > 0 {
		sum.SavedPct = round1(float64(sum.Saved) / float64(sum.TokensBefore) * 100)
	}
	for name, cs := range sum.ByClass {
		if cs.TokensBefore > 0 {
			cs.SavedPct = round1(float64(cs.Saved) / float64(cs.TokensBefore) * 100)
		}
		sum.ByClass[name] = cs
	}
	if len(lat) > 0 {
		sort.Float64s(lat)
		sum.LatencyP50 = round2(percentile(lat, 50))
		sum.LatencyP95 = round2(percentile(lat, 95))
		sum.LatencyP99 = round2(percentile(lat, 99))
	}
	return sum
}

func percentile(sorted []float64, p float64) float64 {
	if len(sorted) == 0 {
		return 0
	}
	idx := int(p / 100 * float64(len(sorted)))
	if idx >= len(sorted) {
		idx = len(sorted) - 1
	}
	return sorted[idx]
}

func round1(f float64) float64 { return float64(int(f*10+0.5)) / 10 }
func round2(f float64) float64 { return float64(int(f*100+0.5)) / 100 }

// --- 会话级重跑检测 ---

type sessEntry struct {
	Cmd      string `json:"cmd"`
	TS       int64  `json:"ts"`
	Replaced bool   `json:"replaced"`
}

type sessState struct {
	Entries []sessEntry `json:"entries"`
}

// CmdHash 计算命令指纹（去空白 + sha256 前 16 位）。
func CmdHash(cmd string) string {
	h := sha256.Sum256([]byte(strings.Join(strings.Fields(cmd), " ")))
	return hex.EncodeToString(h[:])[:16]
}

// SeenRecently 判断同一会话内该命令是否在最近 window 条记录中出现过。
func (s *Store) SeenRecently(session, cmdHash string, window int) bool {
	if s == nil || s.SessionDir == "" || session == "" || window <= 0 {
		return false
	}
	st, err := s.readSession(session)
	if err != nil {
		return false
	}
	n := len(st.Entries)
	start := n - window
	if start < 0 {
		start = 0
	}
	for _, e := range st.Entries[start:] {
		if e.Cmd == cmdHash && e.Replaced {
			return true
		}
	}
	return false
}

// NoteCommand 记录一次命令执行（最多保留 20 条）。
func (s *Store) NoteCommand(session, cmdHash string, replaced bool) error {
	if s == nil || s.SessionDir == "" || session == "" || cmdHash == "" {
		return nil
	}
	st, err := s.readSession(session)
	if err != nil {
		st = &sessState{}
	}
	st.Entries = append(st.Entries, sessEntry{Cmd: cmdHash, TS: time.Now().Unix(), Replaced: replaced})
	if len(st.Entries) > 20 {
		st.Entries = st.Entries[len(st.Entries)-20:]
	}
	return s.writeSession(session, st)
}

func (s *Store) sessionFile(session string) string {
	sum := sha256.Sum256([]byte(session))
	return filepath.Join(s.SessionDir, hex.EncodeToString(sum[:])[:16]+".json")
}

func (s *Store) readSession(session string) (*sessState, error) {
	b, err := os.ReadFile(s.sessionFile(session))
	if err != nil {
		return nil, err
	}
	var st sessState
	if err := json.Unmarshal(b, &st); err != nil {
		return nil, err
	}
	return &st, nil
}

func (s *Store) writeSession(session string, st *sessState) error {
	if err := os.MkdirAll(s.SessionDir, 0o700); err != nil {
		return err
	}
	b, err := json.Marshal(st)
	if err != nil {
		return err
	}
	path := s.sessionFile(session)
	tmp, err := os.CreateTemp(s.SessionDir, ".sess-*")
	if err != nil {
		return err
	}
	name := tmp.Name()
	defer os.Remove(name)
	if _, err := tmp.Write(b); err != nil {
		tmp.Close()
		return err
	}
	_ = tmp.Chmod(0o600)
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(name, path)
}
