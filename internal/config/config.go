// Package config 负责配置加载与路径约定。
//
// 配置格式为 TOML 的一个受限子集（section / key=value / 字符串 / 数字 / 布尔 / 字符串数组），
// 不引入第三方依赖；同样接受 JSON（以 '{' 开头时）。缺失配置文件即使用默认值。
package config

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

// FailOpen 硬闸门与超时。
type FailOpen struct {
	Enabled       bool
	MaxInputBytes int
	TimeoutMs     int
}

// Policy 压缩策略与净收益门控。
type Policy struct {
	LevelMax               int
	NetWinMinTokens        int
	MinSavedPct            float64
	PassThroughUnderTokens int
	CompressFileReads      bool
	ProtectPatterns        []string
	DisabledClasses        []string
}

// Compress 变换参数。
type Compress struct {
	MaxLines       int
	MaxItems       int
	Dedupe         bool
	RerunWindow    int
	HTMLToMarkdown bool
}

// Stash 可逆存储。
type Stash struct {
	Enabled  bool
	TTLHours int
	MaxBytes int64
}

// Stats 本地统计。
type Stats struct {
	Enabled bool
}

// General 全局开关。
type General struct {
	Enabled bool
	Shadow  bool
	Tag     string
}

// Host 单个宿主的能力与策略覆盖。
type Host struct {
	ReplaceOutput bool
	RewriteInput  bool
	MCP           bool
}

// Config 是内核完整配置。
type Config struct {
	General  General
	FailOpen FailOpen
	Policy   Policy
	Compress Compress
	Stash    Stash
	Stats    Stats
	Hosts    map[string]Host

	// Warnings 记录未知配置键，供 doctor 展示；不参与序列化。
	Warnings []string
	// Path 记录实际加载的配置文件路径（可能不存在）。
	Path string
}

// Default 返回默认配置。默认档 = 信息保持 + 可逆省略（L1/L2）。
func Default() *Config {
	return &Config{
		General: General{Enabled: true},
		FailOpen: FailOpen{
			Enabled:       true,
			MaxInputBytes: 1 << 20,
			TimeoutMs:     50,
		},
		Policy: Policy{
			LevelMax:               2,
			NetWinMinTokens:        24,
			MinSavedPct:            15,
			PassThroughUnderTokens: 400,
			CompressFileReads:      false,
			ProtectPatterns: []string{
				"secret", "token", "password", "passwd", "AKIA", "BEGIN PRIVATE KEY", "api_key", "apikey",
			},
		},
		Compress: Compress{
			MaxLines:    200,
			MaxItems:    32,
			Dedupe:      true,
			RerunWindow: 3,
		},
		Stash: Stash{Enabled: true, TTLHours: 24, MaxBytes: 4 << 20},
		Stats: Stats{Enabled: true},
		Hosts: map[string]Host{
			"claude-code": {ReplaceOutput: true, RewriteInput: false, MCP: true},
			"qoder":       {ReplaceOutput: true, RewriteInput: false, MCP: true},
			"dsh":         {ReplaceOutput: true, RewriteInput: false, MCP: true},
			"opencode":    {ReplaceOutput: true, RewriteInput: false, MCP: true},
			"codex":       {ReplaceOutput: false, RewriteInput: false, MCP: true},
			"zcode":       {ReplaceOutput: false, RewriteInput: false, MCP: true},
			"workbuddy":   {ReplaceOutput: false, RewriteInput: false, MCP: true},
			"openclaw":    {ReplaceOutput: true, RewriteInput: false, MCP: true},
			"qwencode":    {ReplaceOutput: false, RewriteInput: false, MCP: true},
			"generic":     {ReplaceOutput: true, RewriteInput: false, MCP: true},
		},
	}
}

// Load 读取配置。path 为空时使用 ConfigPath()。文件不存在返回默认配置（无错误）。
func Load(path string) (*Config, error) {
	cfg := Default()
	if path == "" {
		path = ConfigPath()
	}
	cfg.Path = path
	b, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg, nil
		}
		return cfg, err
	}
	trimmed := strings.TrimSpace(string(b))
	if strings.HasPrefix(trimmed, "{") {
		return cfg, cfg.applyJSON(b)
	}
	doc, perr := parseTOML(string(b))
	if perr != nil {
		return cfg, perr
	}
	cfg.apply(doc)
	return cfg, nil
}

func (c *Config) applyJSON(b []byte) error {
	// JSON 形态：{"policy":{"level_max":2}, ...}
	var doc map[string]map[string]any
	if err := json.Unmarshal(b, &doc); err != nil {
		return err
	}
	c.apply(doc)
	return nil
}

func (c *Config) apply(doc map[string]map[string]any) {
	for section, kv := range doc {
		switch section {
		case "general":
			c.General.Enabled = getBool(kv, "enabled", c.General.Enabled)
			c.General.Shadow = getBool(kv, "shadow", c.General.Shadow)
			c.General.Tag = getString(kv, "tag", c.General.Tag)
		case "fail_open":
			c.FailOpen.Enabled = getBool(kv, "enabled", c.FailOpen.Enabled)
			c.FailOpen.MaxInputBytes = getInt(kv, "max_input_bytes", c.FailOpen.MaxInputBytes)
			c.FailOpen.TimeoutMs = getInt(kv, "timeout_ms", c.FailOpen.TimeoutMs)
		case "policy":
			c.Policy.LevelMax = getInt(kv, "level_max", c.Policy.LevelMax)
			c.Policy.NetWinMinTokens = getInt(kv, "net_win_min_tokens", c.Policy.NetWinMinTokens)
			c.Policy.MinSavedPct = getFloat(kv, "min_saved_pct", c.Policy.MinSavedPct)
			c.Policy.PassThroughUnderTokens = getInt(kv, "pass_through_under_tokens", c.Policy.PassThroughUnderTokens)
			c.Policy.CompressFileReads = getBool(kv, "compress_file_reads", c.Policy.CompressFileReads)
			c.Policy.ProtectPatterns = getStrings(kv, "protect_patterns", c.Policy.ProtectPatterns)
			c.Policy.DisabledClasses = getStrings(kv, "disabled_classes", c.Policy.DisabledClasses)
		case "compress":
			c.Compress.MaxLines = getInt(kv, "max_lines", c.Compress.MaxLines)
			c.Compress.MaxItems = getInt(kv, "max_items", c.Compress.MaxItems)
			c.Compress.Dedupe = getBool(kv, "dedupe", c.Compress.Dedupe)
			c.Compress.RerunWindow = getInt(kv, "rerun_window", c.Compress.RerunWindow)
			c.Compress.HTMLToMarkdown = getBool(kv, "html_to_markdown", c.Compress.HTMLToMarkdown)
		case "stash":
			c.Stash.Enabled = getBool(kv, "enabled", c.Stash.Enabled)
			c.Stash.TTLHours = getInt(kv, "ttl_hours", c.Stash.TTLHours)
			c.Stash.MaxBytes = int64(getInt(kv, "max_bytes", int(c.Stash.MaxBytes)))
		case "stats":
			c.Stats.Enabled = getBool(kv, "enabled", c.Stats.Enabled)
		default:
			if name, ok := strings.CutPrefix(section, "host."); ok {
				h, exists := c.Hosts[name]
				if !exists {
					h = Host{}
				}
				h.ReplaceOutput = getBool(kv, "replace_output", h.ReplaceOutput)
				h.RewriteInput = getBool(kv, "rewrite_input", h.RewriteInput)
				h.MCP = getBool(kv, "mcp", h.MCP)
				c.Hosts[name] = h
				continue
			}
			c.Warnings = append(c.Warnings, "unknown section: "+section)
		}
	}
	// 合法性收敛，避免配置把内核带进危险区间。
	if c.FailOpen.MaxInputBytes < 4096 {
		c.FailOpen.MaxInputBytes = 4096
	}
	if c.FailOpen.TimeoutMs < 5 {
		c.FailOpen.TimeoutMs = 5
	}
	if c.Policy.LevelMax < 0 || c.Policy.LevelMax > 4 {
		c.Policy.LevelMax = 2
	}
	if c.Compress.MaxLines < 20 {
		c.Compress.MaxLines = 20
	}
	if c.Compress.MaxItems < 4 {
		c.Compress.MaxItems = 4
	}
}

func getBool(kv map[string]any, key string, def bool) bool {
	if v, ok := kv[key].(bool); ok {
		return v
	}
	return def
}

func getString(kv map[string]any, key, def string) string {
	if v, ok := kv[key].(string); ok {
		return v
	}
	return def
}

func getInt(kv map[string]any, key string, def int) int {
	switch v := kv[key].(type) {
	case int64:
		return int(v)
	case float64:
		return int(v)
	}
	return def
}

func getFloat(kv map[string]any, key string, def float64) float64 {
	switch v := kv[key].(type) {
	case float64:
		return v
	case int64:
		return float64(v)
	}
	return def
}

func getStrings(kv map[string]any, key string, def []string) []string {
	raw, ok := kv[key].([]any)
	if !ok {
		return def
	}
	out := make([]string, 0, len(raw))
	for _, item := range raw {
		if s, ok := item.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

// Home 返回数据目录（stash/stats 的根）。
func Home() string {
	if v := os.Getenv("TOKENLESS_HOME"); v != "" {
		return v
	}
	if runtime.GOOS == "windows" {
		if v := os.Getenv("LOCALAPPDATA"); v != "" {
			return filepath.Join(v, "tokenless")
		}
	}
	if v := os.Getenv("XDG_DATA_HOME"); v != "" {
		return filepath.Join(v, "tokenless")
	}
	hd, err := os.UserHomeDir()
	if err != nil {
		return filepath.Join(os.TempDir(), "tokenless")
	}
	return filepath.Join(hd, ".local", "share", "tokenless")
}

// ConfigPath 返回默认配置文件路径。
func ConfigPath() string {
	if v := os.Getenv("TOKENLESS_CONFIG"); v != "" {
		return v
	}
	if v := os.Getenv("XDG_CONFIG_HOME"); v != "" {
		return filepath.Join(v, "tokenless", "config.toml")
	}
	hd, err := os.UserHomeDir()
	if err != nil {
		return filepath.Join(os.TempDir(), "tokenless-config.toml")
	}
	return filepath.Join(hd, ".config", "tokenless", "config.toml")
}

// StatsPath 本地统计 JSONL 路径。
func StatsPath() string { return filepath.Join(Home(), "stats.jsonl") }

// StashDir 可逆存储目录。
func StashDir() string { return filepath.Join(Home(), "stash") }

// SessionDir 会话状态目录（重跑检测）。
func SessionDir() string { return filepath.Join(Home(), "sessions") }

// DisabledByEnv 支持运行时一键关闭（灰度/回滚用）。
func DisabledByEnv() bool {
	v := strings.ToLower(os.Getenv("TOKENLESS_DISABLE"))
	return v == "1" || v == "true" || v == "yes"
}
