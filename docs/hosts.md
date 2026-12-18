# 各宿主接入指南

> 能力以 2026-12 的公开文档为准，实际以 `tokenless doctor --host all --probe` 为准。
> 所有配置都可以先用 `--dry-run` 预览；写入前会自动备份为 `*.tokenless.bak`。

## 0. 一句话选择

| 你的宿主 | 用什么 | 一条命令 |
|---|---|---|
| Claude Code | PostToolUse 输出改写 | `tokenless install --host claude-code` |
| Qoder CLI | PostToolUse 输出改写 | `tokenless install --host qoder` |
| DeepSeek Harness | 原生插件 post-execute + MCP 兜底 | `tokenless install --host dsh --upstream "<上游>"` |
| OpenCode | 插件 `tool.execute.after` | `tokenless install --host opencode` |
| OpenClaw | **只能** MCP 代理（写 `openclaw.json`） | `tokenless install --host openclaw --upstream "<上游>"` |
| Codex CLI | **只能** MCP 代理 | `tokenless install --host codex --upstream "<上游>"` |
| ZCode | MCP 代理 | `tokenless install --host zcode --upstream "<上游>"` |
| WorkBuddy | MCP 代理 | `tokenless install --host workbuddy --upstream "<上游>"` |
| Qwen Code | MCP 代理 | `tokenless install --host qwencode --upstream "<上游>"` |
| 其它 | 显式包装 | `tokenless run -- <cmd>` / `tokenless mcp -- <upstream>` |

> MCP 代理的两侧 framing 各自独立：客户端用 `Content-Length` 就按 `Content-Length` 回它；
> 发往上游默认按 MCP stdio 规范用 NDJSON，并在收到上游首帧后按其实际方言修正。
> 上游是只能 `Content-Length` 的旧服务端时，显式加 `--upstream-framing content-length`
> （`auto|ndjson|content-length`），避免“CL 客户端 + NDJSON 上游”互相等死的挂起。

---

## 1. Claude Code

**能力**：`PostToolUse.hookSpecificOutput.updatedToolOutput` 可以替换工具输出（2.1.121+）。

```bash
tokenless install --host claude-code
# 写入 ~/.claude/settings.json：
```

```json
{
  "hooks": {
    "PostToolUse": [
      {
        "matcher": "Bash|mcp__.*",
        "hooks": [
          { "type": "command", "command": "tokenless hook --host claude-code --event post-tool", "timeout": 5 }
        ]
      }
    ]
  }
}
```

* hook 的 stdout 只在发生替换时输出，格式必须是：

```json
{"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": "…压缩内容…\n[tokenless:1f3a2b7c] …"}}
```

* `hookEventName` 必须存在，否则宿主忽略。
* MCP 兜底不写 `settings.json`：Claude Code 的 MCP server 在 `~/.claude.json`（或项目 `.mcp.json`），
  用 `tokenless install --host claude-code --upstream "<上游>"` 会自动写到 `~/.claude.json`。
* 验证：`TOKENLESS_HOME=/tmp/tl cat <<'EOF' | tokenless hook --host claude-code --event post-tool`

```bash
tokenless stats summary            # replaced > 0
```

* 限制：多行输出/超大输出仍受宿主 hook 超时约束（这里 5s，内核 50ms 硬超时后放行）。

---

## 2. Qoder CLI

**能力**：与 Claude Code 同形（`updatedToolOutput` / `updatedInput`），配置三层合并（用户 / 项目 / 项目本地）。

```bash
tokenless install --host qoder          # 默认写 ~/.qoder/settings.json
tokenless install --host qoder --config-path .qoder/settings.json   # 项目级
```

* 若你已有 `PostToolUse`，安装器会追加一条 hook，不动其它条目。
* matcher 建议保持 `Bash|mcp__.*`；Qoder 支持 `Bash(git status*)` 这类更细的匹配。
* 限制：hook 脚本必须走 stdin JSON + 退出码；异常退出会被宿主记为 hook 失败（我们始终 0）。

---

## 3. DeepSeek Harness (dsh)

**能力**：原生 Cordis 插件 `tools/post-execute` 是 **waterfall**：
`(exec, result, next) => PostToolDecision`。插件必须 `await next()` 后再决定，
返回 `{kind:'accept', content: ContentBlock[]}`，只替换 text 块。

```bash
tokenless install --host dsh --upstream "npx -y <你的 MCP server>"
# 解压插件到 $TOKENLESS_HOME/adapters/dsh（默认 ~/.local/share/tokenless/adapters/dsh）
# 同时写 ~/.dsh/mcp.json 的 mcpServers.tokenless 作为插件失效时的兜底

dsh plugin --profile default add link:$HOME/.local/share/tokenless/adapters/dsh
dsh --profile default
```

插件做的事只有一件：把 `{tool, input, result}` 交给
`tokenless hook --host dsh --event post-tool --protocol v1`，把返回的 `output`
写回第一个 text 块；`result.content` 是数组时不再 `JSON.stringify`。
**兜底**：插件里的 hook 调用失败（dsh 版本变了、可执行文件不在 PATH 上）时，
插件静默 `accept` 原结果，不会阻断工具链路；此时 MCP 代理仍然生效。

* **`TOKENLESS_BIN`**：插件默认在 `PATH` 里找 `tokenless`；如果你的二进制在别处
  （例如 `~/bin/tokenless`、`/opt/tokenless/tokenless`），用环境变量指定绝对路径：

  ```bash
  export TOKENLESS_BIN="$HOME/bin/tokenless"
  dsh --profile default
  ```
  路径不对不会报错中断，只会安静退化成“不压缩（但 MCP 仍在）”；
  验证方式是跑一次 `pytest` 后看 `tokenless stats summary` 的 `count` 是否增长。
* Node ≥ 24.9。
* 验证：`dsh --profile default` 跑一个 `pytest`，然后 `tokenless stats summary`。
* 限制：developer preview 会有破坏性变更；升级 dsh 后先 `tokenless selftest`。
* 卸载：`dsh plugin --profile default remove @tokenless/dsh`。

---

## 4. OpenCode

**能力**：1.x `tool.execute.after`；2.x `ctx.tool.hook("execute.after")`。

```bash
tokenless install --host opencode
# 写入 ~/.config/opencode/plugin/tokenless.js
```

插件源码见 `adapters/opencode/tokenless.js`：只在输出 ≥ 512 字节时调用内核，
`action == "replace"` 才写回 `output.output`，任何异常都保持原样。

* 已知问题：**MCP 工具调用不触发插件 hook**，若你还想压缩 MCP 结果，需要额外配 MCP 代理（路径 B）。
* 2.0 重写了插件入口，旧插件不会自动迁移；升级后确认 `plugin/tokenless.js` 仍被加载。

---

## 5. Codex CLI

**能力**：`PostToolUse` 只能观察，不能替换输出（`updatedInput` 实测被拒）。**只承诺 MCP**。

```bash
tokenless install --host codex --upstream "npx -y @modelcontextprotocol/server-filesystem /repo"
# 追加到 ~/.codex/config.toml：

# [mcp_servers.tokenless]
# command = "tokenless"
# args = ["mcp", "--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/repo"]
```

* 之后 Codex 里使用 `tokenless` 这个 server 代替原来的 server（两者不要同时挂，避免工具重复）。
* 收益来自：`tools/list` schema 压缩（描述/展示字段）+ 工具返回压缩 + `tokenless_retrieve`。
* 限制：Codex 执行的 shell 命令输出不经过任何代理，压缩不到。

---

## 6. ZCode (Z.ai)

**能力**：`PostToolUse` 明确「不能替换工具输出」，`PreToolUse` 可整段替换输入。

```bash
tokenless install --host zcode --upstream "npx -y @modelcontextprotocol/server-filesystem /repo"
# 写入 ~/.zcode/cli/config.json 的 mcp.servers.tokenless
```

* 卸载：`tokenless uninstall --host zcode`（只删 `mcp.servers.tokenless`，且仅在 command 为 `tokenless` 时）。
* 限制：hook 改动下个会话生效或 `/reload`。

---

## 7. WorkBuddy（腾讯）

**能力**：插件体系与 CodeBuddy Code 同源，`PostToolUse` hook 存在；桌面端是否加载本地 hook 未证实。

```bash
tokenless install --host workbuddy --upstream "npx -y @modelcontextprotocol/server-filesystem /repo"
# 写入 ~/.workbuddy/mcp.json 的 mcpServers.tokenless
```

* **只承诺 MCP 面**。若你实测桌面端能替换输出，可在配置里打开：
  `[host.workbuddy] replace_output = true`，然后接入 `tokenless hook --host workbuddy --event post-tool`。
* 验证：在 WorkBuddy 里让模型调用一次被代理的工具，结果里应出现 `[tokenless:ID]`。

---

## 8. OpenClaw / Qwen Code

```bash
tokenless install --host openclaw --upstream "<上游>"    # 只写 ~/.openclaw/openclaw.json 的 mcpServers
tokenless install --host qwencode --upstream "<上游>"    # 只能 MCP
```

* OpenClaw 的真实配置是 `~/.openclaw/openclaw.json`；hook 走插件 `tool_result_persist`，
  **没有** Claude 风格的 `PostToolUse` command hook，因此只承诺 MCP。
* OpenClaw 的能力矩阵里 `replace_output` **固定为 false**（与 `hosts.rs` 和
  `config.example.toml` 一致）：它只能靠 MCP 代理省 token，不要手工改成 true——
  那边的 `tool_result_persist` 不接受我们这种写回格式。
* Qwen Code 当前宿主不可替换输出，扩展能力受限，只走 MCP。

---

## 9. 通用兜底（任何宿主）

```bash
# 显式包装：压缩后打印
tokenless run -- "git log --stat -n 50"

# 手动接管道：读 stdin 的 JSON，输出协议 v1 响应
cat payload.json | tokenless hook --host generic --event post-tool --protocol v1
```

对自建 agent（自研 harness / 内部 CLI），直接调协议 v1 即可，见 [protocol.md](protocol.md)。

---

## 10. 排错清单

| 现象 | 排查 |
|---|---|
| `stats summary` 一直是 0 | `tokenless doctor --host all --probe`；确认 hook 命令能跑：`echo '{"tool_name":"Bash","tool_input":{"command":"pytest"},"tool_response":{"stdout":"…"}}' \| tokenless hook --host <h> --event post-tool` |
| 输出没变 | 该类别可能是 L1/放行（`unknown`、`git-status`、`Read`、<400 tokens）。加 `--shadow` 看日志；`stats list` 看 `action=pass` |
| 想只看效果不改写 | `tokenless hook … --shadow`（只记统计）或配置 `general.shadow = true` |
| 想立刻全关 | `TOKENLESS_DISABLE=1`，或在配置里 `general.enabled = false` |
| 恢复失败 | stash 默认 24h TTL；`tokenless stats show <id>` 看是否过期；含敏感键的内容落盘时已脱敏（`masked=true`） |
| 宿主 hook 报错 | 我们始终 `exit 0`；如果宿主仍报错，检查宿主自己的 hook 超时与路径（用绝对路径 `which tokenless`） |
