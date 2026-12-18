# 协议 v1

两类通道共用同一份 JSON 契约：

* **hook 通道**：宿主事件 → `tokenless hook --event post-tool`（stdin）→ 内核响应（stdout）
* **插件/自建通道**：插件 → `tokenless hook --protocol v1`（stdin/stdout 各一行 JSON）
* **MCP 通道**：JSON-RPC 2.0 over stdio（见第 5 节）

设计目标：**适配器里没有策略**。所有分类/压缩/门控都在内核，适配器只做字段映射。

---

## 1. 请求

```json
{
  "v": 1,
  "host": "claude-code",
  "event": "post-tool",
  "tool": "Bash",
  "session_id": "abc123",
  "cwd": "/repo",
  "input": {"command": "pytest -q"},
  "result": {
    "text": "…工具输出全文…",
    "stdout": "",
    "stderr": "",
    "exit_code": 1,
    "truncated": false
  }
}
```

| 字段 | 必需 | 说明 |
|---|---|---|
| `v` | 是 | 协议版本，当前为 `1`；未知版本内核直接返回 `pass` |
| `host` | 否 | 宿主名（用于能力矩阵与统计） |
| `event` | 是 | 目前只处理 `post-tool`；其它事件返回 `pass` |
| `tool` | 否 | 工具名。`Read`/`cat`/`view` 等会被识别为 `file-read` 并放行 |
| `session_id` | 否 | 会话 ID，用于「同命令重跑」检测 |
| `input` | 否 | 工具入参原文；内核只读 `command`/`cmd`/`script` |
| `result.text` | 是* | 纯文本输出。与 `stdout`/`stderr` 同时为空才算空 |
| `result.stdout` / `stderr` | 否 | 二者非空时按 `stdout + "\n" + stderr` 合并 |
| `result.exit_code` | 否 | 退出码，只用于标记与统计，不参与压缩决策 |
| `result.truncated` | 否 | 上层已截断过；为真时内核不再二次截断，也不会把半截内容写进 stash |
| `result.input_bytes` | 否 | 原始输出的真实字节数（反转义后），用于如实统计与 banner（不按截断后长度虚报节省） |
| `result.payload_truncated` | 否 | 上游已丢弃输出中段（>4MB 快速解析）。为真时内核**拒绝 stash**，并明确标注 `NOT recoverable` |

\* `text`/`stdout`/`stderr` 至少有一个非空，否则直接 `pass`。

### 1.1 hook 通道的宿主字段映射

`tokenless hook`（默认 `--protocol host`）会把宿主 payload 归一化成上面的请求：

| 宿主 | 工具名 | 入参 | 结果 | 会话 |
|---|---|---|---|---|
| Claude Code / Qoder | `tool_name` | `tool_input` | `tool_response`（`{stdout,stderr}` / `{content:[{type:text,text}]}` / 字符串） | `session_id` |
| OpenCode | `tool` | `args` | `output` | `sessionID` / `sessionId` / `session_id` |
| dsh | `tool` | `input` | `result`/`content` | `sessionId` |
| 通用 | `tool` / `tool_name` | `input` | `result` / `output` / `response` | `session_id` |

结果对象里的 `exit_code`/`exitCode`/`return_code`/`code` 会被提取；`content` 数组里只取文本块。

---

## 2. 响应

```json
{
  "v": 1,
  "action": "replace",
  "output": "…压缩后的文本 + 恢复标记…",
  "meta": {
    "class": "test",
    "level": 2,
    "tokens_before": 18422,
    "tokens_after": 322,
    "saved_pct": 98.3,
    "stash": "1f3a2b7c",
    "latency_ms": 4.71,
    "guard": "pass",
    "removed_lines": 1671,
    "kept_lines": 42,
    "total_lines": 1713,
    "exit_code": 1,
    "shadow": false,
    "notes": []
  }
}
```

* `action` 只有两种：`replace`（有 `output`）与 `pass`（无 `output`）。
* `meta` 只用于调试/统计，宿主可以完全忽略。
* `saved_pct` 按估算 token 计算，已扣除标记本身的成本。
* `meta.shadow`：灰度/影子模式下恒为 `true`，此时 `action` 一定是 `pass`
  （只统计、不改写；`stats` 里也照实记录这次本该省的 token，便于评估收益）。
* `meta.notes`：压缩过程中的补充说明（截断、索引溢出等），最多 2 条。

### 2.1 宿主持有写回格式（`--protocol host`）

| 宿主 | 写回格式 |
|---|---|
| Claude Code / Qoder | `{"hookSpecificOutput":{"hookEventName":"PostToolUse","updatedToolOutput":"…"}}` |
| dsh / OpenCode / generic | 协议 v1 响应原样（`--protocol v1`） |
| Codex / ZCode / WorkBuddy / Qwen Code | 不输出（无输出改写能力，只做影子统计） |

失败语义：

* 输入不是 JSON 对象 → stdout 为空，进程 **exit 0**；默认静默，
  `fail_open.enabled=false` 时才写一行 stderr 便于排查
* 内核 panic → `catch_unwind` 捕获，stdout 为空，exit 0
* 宿主不支持替换 → stdout 为空（绝不输出半成品）

---

## 3. 恢复标记

```
[tokenless:1f3a2b7c] test exit=1 42/1713 lines · saved=98.3% · full: tokenless retrieve 1f3a2b7c
facts: failed=3 · passed=837 · files=a.py:42 · ids=7f3a2b1 · errors=AssertionError: …
index: test_case_{00000..02999} | 214:schema.sql:7 | sha=deadbeefcafe | src/a.rs: 12:handler_12 …
```

* `facts` 摘要行有独立字符预算 **≤ 900 字符**：分类计数、文件位置（≤ 8）、标识符（≤ 24）、
  错误行（≤ 5）、采样说明（`last_test=` / 截断说明）。
* `index`（**事实索引**）逐条列出被省略区域的唯一事实，是「准确率优先」的核心：
  错误/告警行、用例名（规律名用 `test_case_{00000..02999}` 无损区间编码）、`file:line`、
  标识符/SHA、JSON/CSV 关键字段、搜索符号（`file: 行号:符号`，同文件同前缀的符号进一步
  编码成 `prefix{0..7}@1,2,3`，信息可无损展开）。
  索引**不做截断**：压缩阶段就按预算（≈输入大小，上限 1MB）累计，超预算整次 `pass`；
  守卫再按最终渲染结果逐条复核（`index_not_visible` 即失败）。
* 没有 stash（`stash.enabled=false` 或写入失败，例如 >4MB）时，标记形态为
  `[tokenless] <class> exit=N k/t lines · saved=X% (stash disabled)`，且压缩级别被限制为 L1。
* **JSON 类别**不追加标记行：恢复信息注入正文，保证整段输出仍是合法 JSON。
  数组会在末尾 patch `{"_tokenless_omitted":N,"_tokenless_retrieve":"…","_tokenless_facts":"…"}`；
  对象在最后一个 `}` 前插入 `_tokenless: {retrieve, facts}`。`_tokenless_facts` 里含上面两行。
* **>1MB 截断**：输出首行是
  `[tokenless] input truncated: <total>B total, analyzed <n>B (head+tail); middle recoverable: tokenless retrieve`
  或 `middle NOT recoverable (...)`；`<n>` 是**实际参与分析**的字节数，不是配置上限；
  `<total>B` 是反转义后的真实字节数。JSON 类别改为 `_tokenless_truncated: true`。
  统计里的 `tokens_before` 只按**实际分析的头尾部分**估算（不按完整原文虚报节省），并带 `truncated=true`。
* **快速解析（>512KB payload）**：反转义后 ≤4MB 时**保留完整原文**（stash/retrieve 逐字一致）；
  超过 4MB（如 5MB/20MB）才保留头尾各 ~480KB，此时 `payload_truncated=true`，
  内核**不写 stash**，banner 明确 `NOT recoverable`——绝不拿缺行的“原文”冒充可恢复。
  `input_bytes` 始终是反转义后的真实字节数，20MB 读取+解析在本机约 9ms（预算 50ms）。

---

## 4. 内核决策顺序（与代码一一对应）

```
1  general.enabled / TOKENLESS_DISABLE          → pass
2  event != post-tool                            → pass
3  文本为空或含 NUL                              → pass
4  class ∈ {file-read} 或 level == 0 或已禁用     → pass
5  tokens < pass_through_under_tokens（默认 400） → pass
6  同会话同命令在最近 rerun_window 内被替换过      → pass
7  超过 max_input_bytes(1MB) → 头尾各半 + 截断提示
8  level = min(class_level, level_max)，无 stash 时 ≤1
9  compress（内部逐阶段查 deadline）→ 超过 50ms → pass
10 事实索引溢出（装不下被省略区域的唯一事实）     → pass（reason=fact_budget）
11 guard：在**最终可见文本**上校验错误行/标识符/索引 → 不通过则 pass（记录原因）
12 内容与原文相同 或 压缩后 token ≥ 原文          → pass
13 标记成本计入后的净收益 < 24 tokens 或 < 15%    → pass
14 stash.put（内容寻址）；写入失败则退化为无 stash 标记；落盘后再查 deadline → pass
15 shadow → 只记录，返回 pass
16 返回 replace，并记录统计与命令指纹
```

### 4.1 守卫不变量（准确率兜底）

守卫校验的是**模型真正会看到的内容**（正文 + 会渲染进标记的 `facts`/`index`），不是内核内部数据：

| 不变量 | 判定 |
|---|---|
| 错误/告警行 | 原文里每条重要行都必须在可见文本里逐字出现；**带省略标记也不例外**，缺失则补进索引，补不进（>20 条或超预算）→ `pass` |
| 标识符 | 原文 SHA/UUID/`#工单号` 必须可见；缺失则补进索引，超过 200 个或超预算 → `pass` |
| 事实索引 | 索引每条事实必须能在 `render_facts` 的结果里原样找到（`index_not_visible` 即失败） |
| JSON | 原文合法且压缩后不合法 → `invalid_json` 失败；JSON 类别不做行级错误扫描（改由记录字段索引保证） |
| 空输出 | 直接失败 |

所有失败都返回 `pass`（fail-open）：模型看到原文，绝不出现半成品。

---

## 5. MCP 代理

```bash
tokenless mcp -- <上游命令...>
```

### 5.1 传输

* 双向同时支持 **换行分隔** 与 **Content-Length** 两种 framing，且**两侧各自独立转换**：
  回客户端用客户端发来的方言（Content-Length ↔ 换行），发上游用上游实际使用的方言
  （从上游第一帧探测，之后以它为准）。客户端与上游方言不同也能正常互通。
* 通知（无 `id`）直接透传；未知方法透传。
* 任何解析失败/异常 → 原样转发，不阻断。

### 5.2 `tools/list`

只做「展示字段裁剪」：

* 删除：仅展示字段 `title`、`icons`、`examples`、`$schema`、`$id`、`$comment`
* 描述：工具描述 ≤ 200 字符，schema 字段描述 ≤ 100 字符（在句末截断）
* 保留：`name`、`type`、`enum`、`required`、`properties`、`items`、`anyOf/oneOf/allOf`、
  `additionalProperties`、`default`、`$defs`、`definitions`
* 守卫：`required` 不是 `properties` 子集 → 退回原 schema；存在 `$ref` 但 `$defs`/`definitions`
  已被删除 → 也退回原 schema（绝不留下悬空引用）
* 注入 `tokenless_retrieve` 工具（若上游已有同名工具则不重复注入）

### 5.3 `tools/call`

* 只处理 `result.content[]` 中 `type == "text"` 且长度 ≥ 1024 字节的块
* 交给内核（`host=mcp`, `mode=mcp`），`action=replace` 才替换 `text`
* `result.isError == true` 或 `error` 字段存在 → 不压缩
* `tokenless_retrieve` 由代理在本地处理，不转发给上游：

```json
{"name": "tokenless_retrieve", "arguments": {"id": "1f3a2b7c"}}
→ {"content": [{"type": "text", "text": "<原文>"}], "isError": false}
```

stash 未启用 / id 不存在 / 已过期 → `isError: true` 的说明文本，不抛异常。

### 5.4 `initialize`

若 `result` 里没有 `instructions`，注入一句恢复协议说明（有则不动）。

---

## 6. 本地文件格式

| 文件 | 内容 |
|---|---|
| `~/.local/share/tokenless/stats.jsonl` | 每次处理一行 JSON（0600），字段见响应 `meta` |
| `~/.local/share/tokenless/stash/<ab>/<id>.gz` | gzip 原文（0600），`<ab>` 为 id 前两位 |
| `~/.local/share/tokenless/stash/<ab>/<id>.json` | 元信息：class/tool/host/session/created_at/bytes/masked |
| `~/.local/share/tokenless/sessions/<hash>.json` | 会话最近 20 条命令指纹（重跑检测） |

`stats.jsonl` 一条记录示例：

```json
{"ts":"2026-12-17T14:03:11Z","host":"claude-code","event":"post-tool","tool":"Bash","session":"abc","class":"test","level":2,"mode":"hook","action":"replace","tb":18422,"ta":322,"pct":98.3,"guard":"pass","stash":"1f3a2b7c","ms":4.71,"lines":1713,"kept":42,"exit":1}
```
