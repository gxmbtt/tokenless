# tokenless

在 **AI coding agent 读取工具结果之前**压缩它的输出，减少进入上下文窗口的冗余 token。

* 主路径：**PostToolUse 输出改写**（不改变 agent 实际执行的命令，不碰权限模型）
* 兜底路径：**MCP stdio 代理**（给不能替换输出的宿主：Codex / ZCode / WorkBuddy）
* 内核：单静态二进制、无运行时依赖、无网络、无模型调用，**失败一律放行**

> 定位：只做「信息保持」与「可逆省略」。默认不做语义摘要、不做 TOON、不压缩文件正文。
> 省 token 的前提是**不掉准确率**：错误行与关键标识符必须可见，被省略的内容可用 `tokenless retrieve` 逐字取回。

---

## 1. 60 秒上手

```bash
# 1) 构建（见第 7 节：Rust 工具链安装）
scripts/build.sh                # → ./tokenless（x86_64-unknown-linux-musl 静态单文件）

# 2) 自测（39 项端到端检查：分类/压缩/守卫/可见事实/宿主/MCP/安装器/截断/性能）
./tokenless selftest --verbose

# 3) 探测本机宿主能力
./tokenless doctor --host all --probe

# 4) 接入（--dry-run 先看要写什么）
./tokenless install --host claude-code --dry-run
./tokenless install --host claude-code

# 5) 看效果（真实会话统计）
./tokenless stats summary
```

没有宿主也能用（显式包装）：

```bash
tokenless run -- "pytest -q"          # 压缩该命令的输出后打印
tokenless mcp -- npx -y @modelcontextprotocol/server-filesystem /repo
```

Windows（原生 dsh）：二进制放置、`install --host dsh` 的实际行为、`TOKENLESS_BIN`、
`%USERPROFILE%\.dsh\mcp.json` 兜底与验证步骤见 [docs/windows.md](docs/windows.md)。

---

## 2. 三条接入路径

| 路径 | 适用宿主 | 命令 | 说明 |
|---|---|---|---|
| A. 输出改写（主） | Claude Code / Qoder / OpenCode / dsh | `tokenless install --host <h>` | 宿主在读完结果前替换工具输出；dsh 走 waterfall 插件（`await next()` + `PostToolDecision{kind:'accept',content}`） |
| B. MCP 代理（兜底） | 全部 MCP 宿主（Codex / ZCode / WorkBuddy / Qwen Code …） | `tokenless install --host <h> --upstream "<upstream MCP 命令>"` | 压缩 `tools/list` schema 与工具返回；注入 `tokenless_retrieve` |
| C. 显式包装 | 任意宿主/脚本 | `tokenless run -- <cmd>` | 模型或脚本主动调用，不依赖宿主 hook |

宿主能力矩阵（`doctor` 会按本机实际情况复核）：

| 宿主 | 替换输出 | 改写命令 | MCP | 推荐接入 | 关键限制 |
|---|---|---|---|---|---|
| Claude Code | ✅ | ✅ | ✅ | A + B | `updatedToolOutput` 需 2.1.121+；hook 失败默认放行（我们始终 exit 0） |
| Qoder CLI | ✅ | ✅ | ✅ | A + B | 用户/项目/项目本地三层配置合并 |
| DeepSeek Harness (dsh) | ✅ | ⚠️ | ✅ | A + B | 插件必须 `await next()` 并返回 `PostToolDecision`；`install --upstream` 会同时写 `~/.dsh/mcp.json` 兜底 |
| OpenCode | ✅ | ✅ | ✅ | A + B | MCP 工具调用不触发插件 hook，MCP 侧需走 B |
| Codex CLI | ❌ | ❌ | ✅ | B（唯一承诺） | `PostToolUse` 只能观察，不能替换输出 |
| ZCode (Z.ai) | ❌ | ✅ | ✅ | B（+ 可选命令改写） | `PostToolUse` 明确不能替换工具输出 |
| WorkBuddy | ❌（未证实） | ❌ | ✅ | B | MCP 是确定可用面 |
| OpenClaw | ❌ | ❌ | ✅ | B（唯一承诺） | 配置是 `~/.openclaw/openclaw.json`；没有 Claude 风格 `PostToolUse` command hook |
| Qwen Code | ❌ | ✅ | ✅ | B | 当前宿主不可替换输出 |

逐宿主的配置文件、验证方法、限制细节见 [docs/hosts.md](docs/hosts.md)。

---

## 3. 它到底怎么省 token

内核流水线（全部纯函数/本地 IO）：

```
硬闸门(1MB) → 分类 → 策略(级别/禁用) → 分级压缩 → 不变量守卫 → 净收益门控 → 可逆 stash → 恢复标记 → 统计
```

* **分类**：按工具名 + 命令 + 内容嗅探（头 8KB + 尾 4KB）判定类别：`test` `build` `search-list`
  `git-status` `git-log` `git-diff` `json` `csv` `html` `log` `unknown` `file-read`
* **分级**：L1 只去重（信息保持）；L2 做可逆省略（带 `… N lines omitted …` 标记与 facts）
* **默认级别**：test/build/search-list/json/csv/git-diff/log → L2；git-status/git-log/html → L1；
  `unknown` 与 `file-read` 直接放行
* **净收益门控**：省不到 `24 tokens` **或** 不足 `15%` 就原样返回，绝不「越压越亏」
* **守卫**：原文里的错误/失败/告警/断言行必须出现在「压缩结果 + facts」中，缺则补回，补不回则放行；
  JSON 结果必须仍是合法 JSON
* **可逆**：原文按内容哈希存入 gzip stash（默认 24h / 4MB / 0600），标记里的 ID 可 `retrieve`
* **重跑保护**：同一会话内同一条命令在最近 3 次内被压缩过 → 本次放行，避免模型反复执行

压缩后的结果长这样（`facts` 摘要 ≤ 900 字符；`index` 是**完整**事实索引，不截断）：

```
... 压缩后的正文 ...
[tokenless:1f3a2b7c] test exit=1 42/1713 lines · saved=93.1% · full: tokenless retrieve 1f3a2b7c
facts: failed=3 · passed=837 · files=tests/test_auth.py:42, tests/test_billing.py:42 · ids=7f3a2b1,#4812 · errors=AssertionError: see issue #4812
index: test_case_{00000..02999} | tests/test_auth.py: 42:test_login 57:test_logout | sha=deadbeefcafe
```

* 每条被省略的唯一事实都在这三行里**直接可见**，模型不需要 retrieve 就知道错在哪、跑了哪些用例。
* 只有需要原文细节（完整堆栈、完整记录）时才 `tokenless retrieve <ID>`（MCP 模式下是 `tokenless_retrieve` 工具）。

---

## 4. 为什么「不掉速、不掉准确率」

| 约束 | 做法 | 实测（本仓库自测环境） |
|---|---|---|
| 不掉速 | 单进程、无网络、无模型；手工字节扫描替代逐行正则；compress/guard 内部检查 deadline；1MB 硬闸门；50ms 硬超时真中断；>512KB payload 定向解析（不建整棵 JSON）；事实索引前缀/区间编码；阈值判断先走字节下界 | 真实形态 1MB pytest：内核 **p50 6.6ms / p99 9.6ms**；含 stash 落盘与统计 **p50 14.6ms / p99 16.7ms**；1MB 检索列表内核 **p50 17.2ms / p99 20.7ms**（60 次全 replace，无 deadline pass）；20MB payload 读取+解析 ≈9ms |
| 不掉准确率 | 只做**事实保留型**省略：被省略区域的唯一事实（错误/告警行、用例名、`file:line`、标识符/SHA、JSON/CSV 关键字段、搜索符号）逐条进入**紧凑事实索引**，守卫在最终可见文本上复核；装不下就整次放行 | 针孔 200 题 **visible 200/200（100%，门槛 ≥99%）**；11 个黄金样本错误行 100% 保留；二次压缩放行（幂等） |
| 不干扰会话 | hook 永远 `exit 0`；`catch_unwind`；解析失败/未知协议版本一律 pass | `protocol:bad_json`、`protocol:future_version` 均通过 |
| MCP schema 也省 | `tools/list` 只删展示字段；`required` 不合法或 `$ref` 失去 `$defs` 则退回原 schema；两侧 framing 各自转换，上游方言可用 `--upstream-framing` 显式指定 | 自测 echo server：`tools/list` 5220B → 1969B（**-62.3%**），仍注入 `tokenless_retrieve`；CL 客户端 + NDJSON 上游往返正常 |
| 可回滚 | `TOKENLESS_DISABLE=1` 全局关闭；`--shadow` 只记账不改写；`uninstall` 只删自己的条目 | `install --dry-run` 不写文件；卸载后无残留 |

> 准确率优先的代价写在明面上：为了「关键事实直接可见」，L2 会多输出一份紧凑事实索引，
> 样本总节省从早期的 87.2% 降到 **83.5%**（`selftest --verbose` 可复现）。
> 针孔判据是 **visible**，不是 `retrieve`——retrieve 只是兜底，不算达标。

度量方法与 A/B 方案见 [docs/eval.md](docs/eval.md)；仓库内脚本：

```bash
python3 eval/pinhole.py --bin target/release/tokenless   # 200 题针孔，判定 visible ≥ 99%
python3 eval/ab.py --tasks eval/tasks.example.jsonl --agent-cmd '...' --usage-file /tmp/u.json
```

---

## 5. 配置

默认不写任何配置文件也能跑。需要调整时：

```bash
mkdir -p ~/.config/tokenless
cp docs/config.example.toml ~/.config/tokenless/config.toml
```

常用开关：

```toml
[general]
enabled = true
shadow  = false          # true：只统计，不改写

[policy]
level_max = 2            # 1 = 只做信息保持
net_win_min_tokens = 24
min_saved_pct = 15
pass_through_under_tokens = 400
compress_file_reads = false
disabled_classes = ["html"]

[stash]
enabled = true
ttl_hours = 24
max_bytes = 4194304

[compress]
max_lines = 200
max_items = 32
rerun_window = 3
```

路径约定：

| 用途 | 默认路径 | 覆盖方式 |
|---|---|---|
| 配置 | `~/.config/tokenless/config.toml` | `--config` / `TOKENLESS_CONFIG` |
| 数据（stash/stats） | `~/.local/share/tokenless` | `--home` / `TOKENLESS_HOME` |
| 全局关闭 | — | `TOKENLESS_DISABLE=1` |

---

## 6. 命令一览

```bash
tokenless hook --host <h> --event post-tool [--protocol host|v1] [--shadow] [--dry-run]
tokenless mcp -- <上游 MCP 命令...>
tokenless run -- <命令...> [--quiet]
tokenless retrieve <id> [--json]
tokenless stats summary|list|show|compare|gc|reset
tokenless doctor [--host <h>|all] [--probe] [--json]
tokenless install --host <h> [--upstream "..."] [--config-path P] [--dry-run] [--json]
tokenless uninstall --host <h>
tokenless calibrate [文件...]
tokenless selftest [--verbose] [--json]
```

`stats` 说明：`summary` 汇总节省与延迟分位；`list -n 20` 看最近记录；`show <id>` 看某条 stash；
`compare <sessionA> <sessionB>` 对比两次会话（开/关压缩各跑一次的验收方式）。

---

## 7. 构建：Rust 工具链安装与配置（可复现）

本项目**只用 Rust** 实现。CI 环境没有 `gcc`/`libc-dev` 且 apt 镜像不可达，因此：

* **发布构建**：`x86_64-unknown-linux-musl` 静态链接，用 rustc 自带的 `rust-lld`，不依赖系统 C 工具链
* **本地 host 构建**（可选）：用 `zig cc` 充当 C 编译器

### 7.1 安装（一次性）

```bash
# rustup + stable（含 cargo/rustfmt）
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
. "$HOME/.cargo/env"
rustc --version && cargo --version          # 例：rustc 1.96.0 / cargo 1.96.0

# 静态目标
rustup target add x86_64-unknown-linux-musl
```

没有系统 gcc 时，额外准备 `zig cc` 包装器（仅 host 构建需要；musl 发布构建不需要）：

```bash
python3 -m venv "$HOME/.local/zig-venv"
"$HOME/.local/zig-venv/bin/pip" install ziglang
mkdir -p "$HOME/.local/bin"
cat > "$HOME/.local/bin/cc" <<'EOF'
#!/usr/bin/env bash
exec "$HOME/.local/zig-venv/lib/python3.13/site-packages/ziglang/zig" cc "$@"
EOF
chmod +x "$HOME/.local/bin/cc"
ln -sf cc "$HOME/.local/bin/c++"
```

以上步骤已脚本化：

```bash
scripts/setup-toolchain.sh          # rustup + stable + musl target
scripts/setup-toolchain.sh --zig    # 再准备 zig cc（无系统 gcc 时）
```

### 7.2 每次开新 shell

```bash
source scripts/env.sh      # 把 ~/.local/bin、rust-lld 目录、~/.cargo/bin 加进 PATH
```

### 7.3 构建与验证

```bash
scripts/build.sh                 # musl 静态 → ./tokenless
scripts/build.sh --host          # 本机目标（开发调试更快）
scripts/test.sh                  # cargo test + 构建 + selftest --verbose
```

关键文件：`rust-toolchain.toml`（stable + musl target）、`.cargo/config.toml`（musl 用 `rust-lld`）、
`Cargo.toml`（release：`lto` + `strip`，保留 `panic=unwind` 以便 hook 里 `catch_unwind` 放行）。

---

## 8. 目录结构

```
crates/proto    # 协议 v1：Request/Response/Meta 与解析（与语言无关的 JSON 契约）
crates/core     # 内核：classify / compress / guard / engine / stash / stats / hosts / hook / mcp
crates/cli      # CLI：hook / mcp / run / stats / doctor / install / selftest
crates/cli/src/assets.rs  # 内嵌 adapters 与 fixtures（自测与安装不依赖仓库目录）
adapters/       # 各宿主配置片段 + dsh 插件 + OpenCode 插件
fixtures/       # 11 个黄金样本（每个类别一份，自测与回归都用它）
docs/           # hosts.md 接入 | protocol.md 协议 | eval.md 验收
scripts/        # setup-toolchain / env / build / test
```

---

## 9. 已知限制（务必先读）

1. **Codex / ZCode / WorkBuddy 的 Bash 输出压缩不了**：这些宿主的 `PostToolUse` 不能替换输出。
   它们只能通过 MCP 代理受益（仅限 MCP 工具），不要期待 `pytest` 日志被压缩。
2. **MCP 代理只压缩 MCP 工具**：经过 `tokenless mcp` 的 server 才有效；宿主的 Bash/Read 不经过它。
3. **JSON 结果会在末尾带一行恢复标记**：正文仍是合法 JSON（守卫保证），但整段文本不是纯 JSON 文档。
4. **>256KB 输入的错误行校验只看头尾各 64KB**：完整错误行收集发生在压缩阶段（会写进 facts 与标记）。
5. **stash 有 TTL**：默认 24 小时，过期后标记里的 ID 取不回原文（`gc` 会清理）。
6. **不做语义摘要**：默认不调用任何模型；将来若引入摘要，必须走 `docs/eval.md` 的非劣验收。
7. **dsh 插件是 Node 包**：Node ≥ 24.9，且 dsh developer preview 的 API 会变，升级前先跑 `selftest`。

---

## 10. 协议与验收

* 协议 v1（宿主 ↔ 内核、插件 ↔ 内核）：[docs/protocol.md](docs/protocol.md)
* 逐宿主接入与排错：[docs/hosts.md](docs/hosts.md)
* 指标、A/B、针孔召回、性能基线：[docs/eval.md](docs/eval.md)
