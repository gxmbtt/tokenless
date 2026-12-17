// Package proto 定义 Tokenless Hook Protocol v1 的请求/响应类型。
//
// 协议约定（与设计文档 5.2 一致）：
//   - 未知字段忽略；未知版本 v 直接 pass；
//   - action ∈ {pass, replace, rewrite_input}；
//   - 任何异常都输出 pass，退出码始终为 0。
package proto

import (
	"encoding/json"
	"errors"
)

const Version = 1

const (
	ActionPass        = "pass"
	ActionReplace     = "replace"
	ActionRewriteInput = "rewrite_input"
)

// ErrUnsupportedVersion 表示宿主上报的协议版本内核不认识。
var ErrUnsupportedVersion = errors.New("unsupported protocol version")

// Budget 会话级预算，供自适应策略使用。
type Budget struct {
	SessionTokensUsed int `json:"session_tokens_used,omitempty"`
	ContextLimit      int `json:"context_limit,omitempty"`
}

// Result 归一化后的工具结果。不同宿主字段不同，适配器负责填充。
type Result struct {
	Text      string `json:"text,omitempty"`
	Stdout    string `json:"stdout,omitempty"`
	Stderr    string `json:"stderr,omitempty"`
	ExitCode  *int   `json:"exit_code,omitempty"`
	IsError   bool   `json:"is_error,omitempty"`
	Truncated bool   `json:"truncated,omitempty"`
}

// Combined 合并 stdout/stderr，保留退出码语义。
func (r Result) Combined() string {
	if r.Text != "" && r.Stdout == "" && r.Stderr == "" {
		return r.Text
	}
	out := r.Stdout
	if r.Stderr != "" {
		if out != "" && !hasTrailingNewline(out) {
			out += "\n"
		}
		out += r.Stderr
	}
	if out == "" {
		out = r.Text
	}
	return out
}

func hasTrailingNewline(s string) bool {
	return len(s) > 0 && s[len(s)-1] == '\n'
}

// Request 是内核唯一输入。
type Request struct {
	V         int             `json:"v"`
	Host      string          `json:"host"`
	Event     string          `json:"event"`
	SessionID string          `json:"session_id,omitempty"`
	Tool      string          `json:"tool,omitempty"`
	Cwd       string          `json:"cwd,omitempty"`
	Input     json.RawMessage `json:"input,omitempty"`
	Result    Result          `json:"result"`
	Caps      []string        `json:"caps,omitempty"`
	Budget    Budget          `json:"budget,omitempty"`
	// Mode 为空时按默认策略；shadow 表示只计量不改写。
	Mode string `json:"mode,omitempty"`
	// Args 是 MCP 代理等场景下的附加参数（如工具参数）。
	Args map[string]any `json:"args,omitempty"`
}

// Meta 是响应中可观测的压缩元信息，同时用于 stats。
type Meta struct {
	Class        string  `json:"class"`
	Level        int     `json:"level"`
	TokensBefore int     `json:"tokens_before"`
	TokensAfter  int     `json:"tokens_after"`
	SavedPct     float64 `json:"saved_pct"`
	Stash        string  `json:"stash,omitempty"`
	LatencyMs    float64 `json:"latency_ms"`
	Guard        string  `json:"guard"`
	RemovedLines int     `json:"removed_lines,omitempty"`
	KeptLines    int     `json:"kept_lines,omitempty"`
	TotalLines   int     `json:"total_lines,omitempty"`
	ExitCode     *int    `json:"exit_code,omitempty"`
	Shadow       bool    `json:"shadow,omitempty"`
	Notes        []string `json:"notes,omitempty"`
}

// Response 是内核唯一输出。
type Response struct {
	V      int      `json:"v"`
	Action string   `json:"action"`
	Output string   `json:"output,omitempty"`
	Meta   *Meta    `json:"meta,omitempty"`
	Facts  []string `json:"facts,omitempty"`
}

// Parse 解析请求；未知版本返回 ErrUnsupportedVersion（调用方应 pass）。
func Parse(b []byte) (*Request, error) {
	var req Request
	if err := json.Unmarshal(b, &req); err != nil {
		return nil, err
	}
	if req.V != 0 && req.V != Version {
		return nil, ErrUnsupportedVersion
	}
	if req.V == 0 {
		req.V = Version
	}
	return &req, nil
}

// Pass 构造放行响应。
func Pass() *Response { return &Response{V: Version, Action: ActionPass} }

// Encode 序列化响应（不返回 error，失败时退化为 pass）。
func (r *Response) Encode() []byte {
	if r == nil {
		r = Pass()
	}
	b, err := json.Marshal(r)
	if err != nil {
		return []byte(`{"v":1,"action":"pass"}`)
	}
	return b
}
