// Package stash 实现内容寻址的可逆存储。
//
// 约束（设计文档 5.5 / 9）：
//   - 内容寻址（sha256），单条上限默认 4MB，TTL 默认 24h，文件权限 0600；
//   - 命中敏感模式时先脱敏再落盘（此类条目无法逐字还原，Entry.Masked 标记）；
//   - 读取只按 id 精确取，不做目录扫描。
package stash

import (
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

var (
	// ErrNotFound 表示 id 不存在。
	ErrNotFound = errors.New("stash entry not found")
	// ErrExpired 表示条目超过 TTL。
	ErrExpired = errors.New("stash entry expired")
	// ErrTooLarge 表示超过单条上限。
	ErrTooLarge = errors.New("stash entry too large")
	// ErrBadID 表示 id 非法（只接受 8~32 位 hex）。
	ErrBadID = errors.New("bad stash id")
)

var idRe = regexp.MustCompile(`^[0-9a-f]{8,32}$`)

// Entry 是 stash 元信息。
type Entry struct {
	ID        string    `json:"id"`
	Class     string    `json:"class,omitempty"`
	Tool      string    `json:"tool,omitempty"`
	Host      string    `json:"host,omitempty"`
	Session   string    `json:"session,omitempty"`
	CreatedAt time.Time `json:"created_at"`
	Bytes     int       `json:"bytes"`
	Tokens    int       `json:"tokens,omitempty"`
	Masked    bool      `json:"masked,omitempty"`
	Pinned    bool      `json:"pinned,omitempty"`
}

// Store 是 stash 存储实例。
type Store struct {
	Dir      string
	TTL      time.Duration
	MaxBytes int64
	// protect 用于敏感信息脱敏。
	protect []*regexp.Regexp
}

// New 构造 Store。
func New(dir string, ttl time.Duration, maxBytes int64, protectPatterns []string) *Store {
	if ttl <= 0 {
		ttl = 24 * time.Hour
	}
	if maxBytes <= 0 {
		maxBytes = 4 << 20
	}
	s := &Store{Dir: dir, TTL: ttl, MaxBytes: maxBytes}
	for _, p := range protectPatterns {
		p = strings.TrimSpace(p)
		if p == "" {
			continue
		}
		// 只脱敏“键 = 值”形态，避免把正文里的普通单词删掉。
		re, err := regexp.Compile(`(?i)(` + regexp.QuoteMeta(p) + `\s*[:=]\s*)("?[^\s"]{3,}("?))`)
		if err != nil {
			continue
		}
		s.protect = append(s.protect, re)
	}
	return s
}

// Put 写入原文并返回元信息。id 为内容哈希前 8 位。
func (s *Store) Put(text, class, tool, host, session string) (Entry, error) {
	if int64(len(text)) > s.MaxBytes {
		return Entry{}, ErrTooLarge
	}
	masked := false
	payload := text
	for _, re := range s.protect {
		if re.MatchString(payload) {
			payload = re.ReplaceAllString(payload, "${1}***")
			masked = true
		}
	}
	sum := sha256.Sum256([]byte(payload))
	id := hex.EncodeToString(sum[:])[:8]
	path := s.path(id)
	if _, err := os.Stat(path); err == nil {
		// 内容寻址：已存在即复用（仍会刷新 TTL 之外无需改写）。
		entry, eerr := s.readMeta(id)
		if eerr == nil {
			return entry, nil
		}
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return Entry{}, err
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), ".tmp-*")
	if err != nil {
		return Entry{}, err
	}
	tmpName := tmp.Name()
	defer os.Remove(tmpName)
	_ = tmp.Chmod(0o600)
	zw := gzip.NewWriter(tmp)
	if _, err := zw.Write([]byte(payload)); err != nil {
		tmp.Close()
		return Entry{}, err
	}
	if err := zw.Close(); err != nil {
		tmp.Close()
		return Entry{}, err
	}
	if err := tmp.Close(); err != nil {
		return Entry{}, err
	}
	if err := os.Rename(tmpName, path); err != nil {
		return Entry{}, err
	}
	entry := Entry{
		ID:        id,
		Class:     class,
		Tool:      tool,
		Host:      host,
		Session:   session,
		CreatedAt: time.Now().UTC(),
		Bytes:     len(text),
		Masked:    masked,
	}
	if err := s.writeMeta(entry); err != nil {
		return Entry{}, err
	}
	return entry, nil
}

// Get 按 id 取回原文。
func (s *Store) Get(id string) (string, Entry, error) {
	if !idRe.MatchString(id) {
		return "", Entry{}, ErrBadID
	}
	entry, err := s.readMeta(id)
	if err != nil {
		if os.IsNotExist(err) {
			return "", Entry{}, ErrNotFound
		}
		return "", Entry{}, err
	}
	if s.TTL > 0 && time.Since(entry.CreatedAt) > s.TTL {
		return "", entry, ErrExpired
	}
	f, err := os.Open(s.path(id))
	if err != nil {
		return "", entry, ErrNotFound
	}
	defer f.Close()
	zr, err := gzip.NewReader(f)
	if err != nil {
		return "", entry, err
	}
	defer zr.Close()
	b, err := io.ReadAll(io.LimitReader(zr, s.MaxBytes*2))
	if err != nil {
		return "", entry, err
	}
	return string(b), entry, nil
}

// GC 清理过期条目，返回删除数量。
func (s *Store) GC() (int, error) {
	root := s.Dir
	entries, err := os.ReadDir(root)
	if err != nil {
		if os.IsNotExist(err) {
			return 0, nil
		}
		return 0, err
	}
	removed := 0
	cutoff := time.Now().Add(-s.TTL)
	for _, d := range entries {
		if !d.IsDir() {
			continue
		}
		sub := filepath.Join(root, d.Name())
		files, err := os.ReadDir(sub)
		if err != nil {
			continue
		}
		for _, f := range files {
			if f.IsDir() || !strings.HasSuffix(f.Name(), ".json") {
				continue
			}
			p := filepath.Join(sub, f.Name())
			info, err := f.Info()
			if err != nil {
				continue
			}
			if info.ModTime().Before(cutoff) {
				id := strings.TrimSuffix(f.Name(), ".json")
				_ = os.Remove(p)
				_ = os.Remove(filepath.Join(sub, id+".gz"))
				removed++
			}
		}
	}
	return removed, nil
}

func (s *Store) path(id string) string {
	return filepath.Join(s.Dir, id[:2], id+".gz")
}

func (s *Store) metaPath(id string) string {
	return filepath.Join(s.Dir, id[:2], id+".json")
}

func (s *Store) writeMeta(e Entry) error {
	b, err := json.Marshal(e)
	if err != nil {
		return err
	}
	dir := filepath.Dir(s.metaPath(e.ID))
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".meta-*")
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
	return os.Rename(name, s.metaPath(e.ID))
}

func (s *Store) readMeta(id string) (Entry, error) {
	var e Entry
	b, err := os.ReadFile(s.metaPath(id))
	if err != nil {
		return e, err
	}
	if err := json.Unmarshal(b, &e); err != nil {
		return e, fmt.Errorf("corrupt stash meta: %w", err)
	}
	return e, nil
}
