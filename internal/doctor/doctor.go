// Package doctor 做能力探测与自检：宿主是否存在、能力是否可用、数据目录是否可写。
//
// 它不假设宿主版本：能力矩阵是“我们承诺的接入方式”，探测结果才是事实。
package doctor

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/tokenless/tokenless/internal/config"
	"github.com/tokenless/tokenless/internal/hosts"
	"github.com/tokenless/tokenless/internal/stash"
	"github.com/tokenless/tokenless/internal/stats"
	"github.com/tokenless/tokenless/internal/tokens"
)

// Check 是单项检查。
type Check struct {
	Name   string `json:"name"`
	Status string `json:"status"` // ok / warn / fail
	Detail string `json:"detail"`
}

// HostReport 是单宿主报告。
type HostReport struct {
	Name          string `json:"name"`
	Title         string `json:"title"`
	Detected      bool   `json:"detected"`
	Version       string `json:"version,omitempty"`
	ReplaceOutput bool   `json:"replace_output"`
	RewriteInput  bool   `json:"rewrite_input"`
	MCP           bool   `json:"mcp"`
	Strategy      string `json:"strategy"`
	Recommended   string `json:"recommended"`
	ConfigPath    string `json:"config_path,omitempty"`
	ConfigExists  bool   `json:"config_exists"`
	Limitations   string `json:"limitations,omitempty"`
}

// Report 是 doctor 输出。
type Report struct {
	Version      string         `json:"version"`
	ConfigPath   string         `json:"config_path"`
	ConfigFound  bool           `json:"config_found"`
	ConfigWarn   []string       `json:"config_warnings,omitempty"`
	DataDir      string         `json:"data_dir"`
	Checks       []Check        `json:"checks"`
	Hosts        []HostReport   `json:"hosts"`
	StatsRecords int            `json:"stats_records"`
	Stats        stats.Summary  `json:"stats"`
	Estimator    map[string]any `json:"estimator"`
}

// Run 生成报告。hostFilter 为空或 "all" 时输出全部宿主。
func Run(cfg *config.Config, version, hostFilter string, probe bool) (*Report, error) {
	rep := &Report{
		Version:     version,
		ConfigPath:  cfg.Path,
		ConfigWarn:  cfg.Warnings,
		DataDir:     config.Home(),
		Estimator:   map[string]any{},
		Stats:       stats.Summary{ByClass: map[string]stats.ClassStat{}, ByHost: map[string]stats.HostStat{}},
	}
	if _, err := os.Stat(cfg.Path); err == nil {
		rep.ConfigFound = true
	}

	rep.Checks = append(rep.Checks, Check{
		Name:   "config",
		Status: statusOf(rep.ConfigFound, "warn"),
		Detail: ternary(rep.ConfigFound, "已加载 "+cfg.Path, "未找到配置，使用默认值（"+cfg.Path+"）"),
	})

	// 数据目录可写
	rep.Checks = append(rep.Checks, checkWritable(rep.DataDir))

	// stash 往返
	rep.Checks = append(rep.Checks, checkStash(cfg))

	// stats 可读
	st := stats.Open(config.StatsPath(), config.SessionDir())
	records, err := st.Records()
	if err != nil {
		rep.Checks = append(rep.Checks, Check{Name: "stats", Status: "warn", Detail: "统计文件读取失败: " + err.Error()})
	} else {
		rep.StatsRecords = len(records)
		rep.Stats = stats.Summarize(records, "")
		rep.Checks = append(rep.Checks, Check{
			Name:   "stats",
			Status: "ok",
			Detail: fmt.Sprintf("%d 条记录，累计节省 %d tokens（%.1f%%）", len(records), rep.Stats.Saved, rep.Stats.SavedPct),
		})
	}

	// 估算器自检
	sample := "hello world: 42 tests passed in 1.20s"
	rep.Estimator["sample"] = sample
	rep.Estimator["tokens"] = tokens.Estimate(sample)

	// 网络：代码里没有任何出网路径
	rep.Checks = append(rep.Checks, Check{Name: "network", Status: "ok", Detail: "内核不发起网络请求，无遥测"})

	for _, h := range hosts.All {
		if hostFilter != "" && hostFilter != "all" && !strings.EqualFold(hostFilter, h.Name) {
			continue
		}
		h = hosts.Effective(cfg, h)
		hr := HostReport{
			Name:          h.Name,
			Title:         h.Title,
			Detected:      hosts.Detected(h),
			ReplaceOutput: h.ReplaceOutput,
			RewriteInput:  h.RewriteInput,
			MCP:           h.MCP,
			Strategy:      h.Strategy,
			ConfigPath:    h.ConfigPath,
			Limitations:   h.Notes,
		}
		if h.ConfigPath != "" {
			if _, err := os.Stat(hosts.Expand(h.ConfigPath)); err == nil {
				hr.ConfigExists = true
			}
		}
		switch {
		case h.ReplaceOutput:
			hr.Recommended = "PostToolUse 输出改写 + MCP 兜底"
		case h.MCP:
			hr.Recommended = "MCP 代理（tokenless mcp -- <upstream>）"
		default:
			hr.Recommended = "tokenless run -- <cmd>"
		}
		if probe && h.Bin != "" {
			hr.Version = probeVersion(h.Bin)
		}
		rep.Hosts = append(rep.Hosts, hr)
	}
	if hostFilter != "" && hostFilter != "all" && len(rep.Hosts) == 0 {
		return rep, fmt.Errorf("未知宿主 %q", hostFilter)
	}
	return rep, nil
}

func checkWritable(dir string) Check {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return Check{Name: "data_dir", Status: "fail", Detail: "无法创建 " + dir + ": " + err.Error()}
	}
	f, err := os.CreateTemp(dir, ".probe-*")
	if err != nil {
		return Check{Name: "data_dir", Status: "fail", Detail: "无法写入 " + dir + ": " + err.Error()}
	}
	name := f.Name()
	f.Close()
	os.Remove(name)
	return Check{Name: "data_dir", Status: "ok", Detail: dir + " 可写"}
}

func checkStash(cfg *config.Config) Check {
	if !cfg.Stash.Enabled {
		return Check{Name: "stash", Status: "warn", Detail: "stash 已关闭：只允许 L1 压缩（无 L2 可逆省略）"}
	}
	s := stash.New(config.StashDir(), time.Hour, 1<<20, nil)
	probe := "tokenless doctor stash roundtrip " + time.Now().Format(time.RFC3339Nano)
	entry, err := s.Put(probe, "probe", "doctor", "doctor", "")
	if err != nil {
		return Check{Name: "stash", Status: "fail", Detail: "写入失败: " + err.Error()}
	}
	got, _, err := s.Get(entry.ID)
	if err != nil {
		return Check{Name: "stash", Status: "fail", Detail: "读取失败: " + err.Error()}
	}
	if got != probe {
		return Check{Name: "stash", Status: "fail", Detail: "往返内容不一致"}
	}
	return Check{Name: "stash", Status: "ok", Detail: fmt.Sprintf("%s 可写，往返一致（id=%s）", filepath.Dir(config.StashDir()), entry.ID)}
}

func probeVersion(bin string) string {
	path, err := exec.LookPath(bin)
	if err != nil {
		return ""
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, path, "--version").CombinedOutput()
	if err != nil && len(out) == 0 {
		return ""
	}
	line := strings.TrimSpace(string(out))
	if i := strings.IndexByte(line, '\n'); i > 0 {
		line = line[:i]
	}
	if len(line) > 80 {
		line = line[:80]
	}
	return line
}

func statusOf(ok bool, failStatus string) string {
	if ok {
		return "ok"
	}
	return failStatus
}

func ternary(cond bool, a, b string) string {
	if cond {
		return a
	}
	return b
}
