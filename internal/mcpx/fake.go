package mcpx

import (
	"encoding/json"
	"fmt"
	"io"
	"strings"
)

// ServeEcho 是一个用于自测与回放的极简 MCP server：
// tools/list 返回超长描述/schema，tools/call 返回大体量日志或 JSON。
func ServeEcho(in io.Reader, out, stderr io.Writer) error {
	reader := newFrameReader(in)
	writer := &frameWriter{w: out}
	for {
		raw, err := reader.read()
		if err != nil {
			return nil
		}
		var msg struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.Unmarshal(raw, &msg); err != nil {
			continue
		}
		if len(msg.ID) == 0 {
			continue // notification
		}
		switch msg.Method {
		case "initialize":
			writeMsg(writer, map[string]any{
				"jsonrpc": "2.0",
				"id":      msg.ID,
				"result": map[string]any{
					"protocolVersion": "2025-06-18",
					"capabilities":    map[string]any{"tools": map[string]any{}},
					"serverInfo":      map[string]any{"name": "tokenless-echo", "version": "0.1.0"},
				},
			})
		case "tools/list":
			writeMsg(writer, map[string]any{
				"jsonrpc": "2.0",
				"id":      msg.ID,
				"result": map[string]any{"tools": []any{
					map[string]any{
						"name":        "big_log",
						"title":       "Big Log Fixture (very long title)",
						"description": echoLongDescription(),
						"inputSchema": map[string]any{
							"$schema":              "http://json-schema.org/draft-07/schema#",
							"title":                "BigLogInput",
							"description":          "参数说明：这里是一段很长的描述，用来验证 schema 压缩只删除展示字段而不动类型信息。",
							"type":                 "object",
							"additionalProperties": false,
							"properties": map[string]any{
								"tail": map[string]any{
									"type":        "integer",
									"description": "只取最后 N 行；默认返回全部内容，这个描述也足够长，用来测试按属性裁剪描述的行为是否稳定。",
									"default":     0,
								},
								"mode": map[string]any{
									"type": "string",
									"enum": []any{"full", "brief"},
								},
							},
							"required": []any{"mode"},
						},
						"annotations": map[string]any{"title": "Big Log"},
					},
					map[string]any{
						"name":        "big_json",
						"description": "返回一个包含 200 条记录的对象数组。",
						"inputSchema": map[string]any{
							"type":       "object",
							"properties": map[string]any{},
						},
					},
				}},
			})
		case "tools/call":
			var params struct {
				Name string `json:"name"`
			}
			_ = json.Unmarshal(msg.Params, &params)
			text := ""
			switch params.Name {
			case "big_log":
				text = EchoTestLog()
			case "big_json":
				text = EchoJSON()
			default:
				writeMsg(writer, map[string]any{
					"jsonrpc": "2.0",
					"id":      msg.ID,
					"error":   map[string]any{"code": -32602, "message": "unknown tool: " + params.Name},
				})
				continue
			}
			writeMsg(writer, map[string]any{
				"jsonrpc": "2.0",
				"id":      msg.ID,
				"result":  mcpText(text, false),
			})
		default:
			writeMsg(writer, map[string]any{
				"jsonrpc": "2.0",
				"id":      msg.ID,
				"error":   map[string]any{"code": -32601, "message": "method not found"},
			})
		}
	}
}

func writeMsg(w *frameWriter, v any) {
	b, err := json.Marshal(v)
	if err != nil {
		return
	}
	_ = w.write(b)
}

func echoLongDescription() string {
	base := "读取并返回服务端日志的完整内容。该工具支持按 tail 参数只取末尾若干行，也支持 brief 模式。" +
		"注意：返回内容可能非常长（数十万字符），调用方应当只在确实需要逐字内容时使用。" +
		"如果你只需要判断构建是否成功，请优先使用 summary 工具。"
	return strings.Repeat(base, 12)
}

// EchoTestLog 生成一份 pytest 风格的大日志（含 3 个失败与标识符）。
func EchoTestLog() string {
	var b strings.Builder
	b.WriteString("============================= test session starts ==============================\n")
	b.WriteString("platform linux -- Python 3.13.5, pytest-8.3.2, pluggy-1.5.0\n")
	b.WriteString("rootdir: /repo\ncollected 840 items\n\n")
	files := []string{"test_auth.py", "test_billing.py", "test_orders.py", "test_users.py", "test_api.py"}
	fails := map[string]string{
		"test_auth.py":    "FAILED tests/test_auth.py::test_login - AssertionError: assert 401 == 200",
		"test_billing.py": "FAILED tests/test_billing.py::test_charge - ValueError: amount mismatch",
		"test_orders.py":  "FAILED tests/test_orders.py::test_create - TimeoutError: db timeout",
	}
	for i := 0; i < 840; i++ {
		f := files[i%len(files)]
		if i%23 == 0 {
			b.WriteString(fmt.Sprintf("tests/%s %s [%3d%%]\n", f, strings.Repeat(".", 40), i*100/840))
		}
	}
	b.WriteString("\n=================================== FAILURES ===================================\n")
	for _, f := range files {
		if msg, ok := fails[f]; ok {
			b.WriteString("___________________________ test failure in " + f + " ___________________________\n")
			b.WriteString("def test_case():\n    resp = client.post('/api')\n")
			b.WriteString(">       assert resp.status_code == 200\nE       AssertionError: see issue #4812 (sha 7f3a2b1)\n")
			b.WriteString("tests/" + f + ":42: AssertionError\n\n")
			_ = msg
		}
	}
	b.WriteString("=========================== short test summary info ============================\n")
	for _, f := range files {
		if msg, ok := fails[f]; ok {
			b.WriteString(msg + "\n")
		}
	}
	b.WriteString("========================= 3 failed, 837 passed in 42.10s ========================\n")
	return b.String()
}

// EchoJSON 生成 200 条记录的对象数组。
func EchoJSON() string {
	items := make([]map[string]any, 0, 200)
	for i := 0; i < 200; i++ {
		items = append(items, map[string]any{
			"id":      i + 1,
			"sha":     fmt.Sprintf("%07x", i*2654435761),
			"name":    fmt.Sprintf("service-%03d", i),
			"status":  "active",
			"owner":   "team-platform",
			"tickets": []any{fmt.Sprintf("#%d", 4800+i)},
			"meta": map[string]any{
				"region": "cn-hangzhou",
				"cpu":    "500m",
				"memory": "512Mi",
			},
		})
	}
	b, _ := json.MarshalIndent(items, "", "  ")
	return string(b)
}
