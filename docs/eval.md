# 验收与度量

> 「省 token」不是唯一目标。本文件定义什么算通过、怎么量、以及当前实测数据。

## 1. 三条硬指标

| 指标 | 门槛 | 怎么量 |
|---|---|---|
| 任务准确率非劣 | 配对 A/B，Δ ≥ **-2pp**（McNemar） | 同一批任务开/关压缩各跑一次，比较通过率 |
| 针孔召回 | **visible ≥ 99%** | 答案只存在于「会被压缩的区域」的探针任务，**必须直接可见**，不靠 retrieve |
| 重跑率不上升 | 不超过基线 | `stats` 里同会话同命令重复次数；内核内置重跑检测 |

附加约束：

| 约束 | 门槛 |
|---|---|
| 单次拦截延迟 | 内核 p99 ≤ 15ms（1MB 输入）；整链（含 stash 落盘）p99 ≤ 25ms；硬超时 50ms 后放行 |
| 超大输入 | 20MB payload 的读取+解析 ≤ 50ms（定向解析，不建整棵 `Value`） |
| 会话墙钟开销 | ≤ 1% |
| 常驻内存 | ≤ 20MB |
| 外部依赖 | 无（无网络、无模型调用） |

> 准确率优先：为让「被省略区域的唯一事实」直接可见，L2 会额外输出**紧凑事实索引**
> （`index:` 行）。因此压缩率比早期版本低（样本 TOTAL 87.2% → 83.5%），这是有意为之；
> 索引有字符预算，装不下就整体 `pass`，绝不静默丢事实。

---

## 2. 一键自测（39 项）

```bash
scripts/test.sh            # cargo test（34 项单测）+ 构建 + selftest
./tokenless selftest --verbose
```

覆盖范围：

| 组 | 用例 |
|---|---|
| 分类 | 11 个黄金样本（test/build/search-list/json/csv/log/html/git-status/git-log/git-diff/unknown）逐个断言类别 |
| 压缩 | 每个样本跑真实内核，断言「发生了替换」「带恢复标记」「L2 类别节省 ≥ 25%」 |
| 守卫 | 埋在 800 行噪音里的 `ERROR` 行必须保留；带省略标记也必须校验；二次压缩必须放行（幂等） |
| 可见事实 | 中段普通行 SHA、搜索符号、中文告警、`file:line` 必须**逐字出现在输出** |
| 失败即放行 | 事实索引装不下（4000 条唯一错误行）时选择 `pass`，不允许「压了但丢了」 |
| 门控 | <400 token 输出放行；二次压缩放行 |
| 放行 | `Read` 工具放行；含 NUL 的二进制放行 |
| stash | 写入→取回逐字一致 |
| 协议 | 非法 JSON 静默放行；未知协议版本返回 `pass` |
| 中文 | 中文错误行（`[错误] 模块未找到`）必须可见 |
| 灰度 | shadow 模式 pass 且不改写；早退 pass 仍写 stats |
| 截断 | >1MB 输出首行有 `input truncated` banner；快速解析路径同样保留 |
| 原文完整性 | >512KB 走快速解析：1MB 原文逐字可恢复；5MB/20MB 明确 `NOT recoverable` 且 `bytes_total` 为真实字节；20MB 读取+解析 ≤ 50ms |
| 宿主 | Claude Code 输出形状正确；Codex 零输出；dsh 返回 v1 `replace` |
| MCP | `tools/list` 注入 `tokenless_retrieve`；`$ref` 与 `$defs` 同时保留；`big_log` 可 `retrieve` 还原；`big_json` 整段合法 JSON；`isError=true` 原样透传；CL 客户端 + NDJSON 上游可正常往返 |
| 安装器 | `--dry-run` 不写文件；写入后可卸载；卸载无残留 |
| 检索 | CLI `retrieve` 与原文逐字节一致（不额外补换行） |
| 性能 | 1MB pytest 内核/整链 p99；1MB 检索列表内核 p99 |

### 2.1 本机实测（共享 CI 环境，2026-12）

```
selftest: 39 passed, 0 failed

分类: 11/11 正确
节省（单样本，selftest 实测）:
  test/pytest_fail.txt     test         38271 → 737   tokens  98.1%
  build/npm_build.txt      build         2420 → 151           93.8%
  search-list/rg_hits.txt  search-list   2403 → 988           58.9%
  json/api_response.json   json         14049 → 5037          64.1%
  csv/rows.csv             csv           4070 → 680           83.3%
  log/app.log              log          10532 → 141           98.7%
  git-diff/large.diff      git-diff     18490 → 7179          61.2%
  html / git-status / git-log / unknown  按设计为 L1 或放行（不去改语义）
  TOTAL                                  90235 → 14913         83.5%

针孔 200 题（eval/pinhole.py）:
  visible 200/200 = 100%（门槛 ≥99%），retrieve 200/200 仅作对照
  分类节省：test_error 98.7% · test_name 99.0% · build_warn 68.7% · build_sha 68.7%
            search_symbol 72.7% · json_record 51.1% · csv_row 33.8% · diff_added 0%
  样本合计 46.8MB → 15.5MB（-66.9%）

性能（selftest，本机）:
  1MB pytest 内核: p50 6.6ms  p99 9.6ms
  1MB pytest 整链（+stash 落盘+统计）: p50 14.6ms  p99 16.7ms
  1MB 检索列表内核: p50 3.8ms  p99 4.4ms

性能（端到端 hook 进程，含进程启动 + stdin 读取 + JSON 解析）:
  155KB 中文日志 p50 14.9ms p99 24.1ms（预算 p99 ≤ 25ms）
  1MB 检索列表 p50 34.8ms p99 43.5ms，其中内核 p50 17.2ms p99 20.7ms（60 次全 replace，无 deadline pass）
  1MB pytest p50 34.1ms p99 43.9ms，其中内核 p50 16.3ms p99 20.0ms
  20MB payload: 读取+定向解析 ≈9ms（预算 ≤50ms）

MCP（echo server，tools/list 原始 JSON 字节数）:
  direct 5220B → 经代理 1969B（-62.3%），且仍注入 tokenless_retrieve
```

> **diff 的已知限制**：L2 只省略大段未改动上下文（>8 行才裁到首尾各 3 行）。`git diff` 默认 `-U3`，
> hunk 上下文本来就少，所以典型 diff（含针孔样本）节省率为 0%、走 `pass` 原样输出——这是有意选择，
> 避免删掉 `+/-` 语义行。只有 `-U10` 以上或大段连续未改动区域才会真正压缩。

> html / git-status / git-log 默认是 L1（信息保持）或直接放行：这三类原始输出本身信息密度低、
> 语义敏感（分支状态、提交历史、页面结构），宁可不省也不改写。需要更激进可配 `level_max = 2`。

> 数字会随机器变化，门槛在 `selftest` 里写死，可直接复跑。

### 2.2 仓库内评测脚本

```bash
python3 eval/pinhole.py --bin target/release/tokenless   # 200 题针孔（8×25），visible 门槛 99%
python3 eval/pinhole.py --quick                          # 8×5 冒烟
python3 eval/pinhole.py --json                           # 机器可读，含每类节省率
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}' \
    --usage-file /tmp/usage.json                         # 任务级 A/B（McNemar + token/轮次/墙钟）
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}' --dry-run # 只校验配对流程，不调用 agent
```

* 针孔输出 **visible** 与 **retrieve** 两列，**判定只看 visible**（≥99%），retrieve 只作对照；
  每类还给出 `replace` 次数与字节节省率，便于确认「不是靠全量放行拿到的 100%」。
* 独立测试若把门槛改成 retrieve 或 visible 混判，均视为未达标。
* A/B 用 `TOKENLESS_DISABLE=1` 做基线，配对比较通过率（Δ ≥ -2pp），同时统计
  token（`--usage-file` 或 `tokenless stats`）、轮次、工具调用、墙钟时间。
* 详见 [eval/README.md](../eval/README.md)。

---

## 3. 任务级 A/B（准确率非劣）

**目的**：证明「压缩没有改变模型的判断」。

步骤：

1. 选 30~50 个**工具输出密集**的任务（跑测试、读构建日志、查 git 历史、翻 JSON/CSV）。
2. 每个任务准备两份环境：`TOKENLESS_DISABLE=1`（基线）与正常开启（实验）。
3. 同一模型、同一提示、同一最大轮数，各跑一次，记录：任务是否通过、总 token、轮次数、工具调用数、墙钟时间。
4. 统计：
   * 配对通过率差（实验 - 基线），用 McNemar 检验；**Δ ≥ -2pp** 才算非劣。
   * 总 token 节省率 = 1 - Σ实验 / Σ基线。
   * 轮次/工具调用数变化：**不允许显著上升**（上升说明压缩触发了额外的「找信息」行动）。
5. `eval/ab.py` 已把这 5 项全部量化：`--usage-file` 让 agent 每次写
   `{"tokens":…,"turns":…,"tool_calls":…}`，不给时退化为 `tokenless stats`（只对实验侧有效）；
   墙钟总是实测；`--dry-run` 只打印配对计划、不调用 agent。
   命令模板先按 shell 规则切分，再逐参数替换 `{prompt}`/`{id}`，带空格的提示不会被拆成多个参数。
6. 用 `tokenless stats compare <sessionA> <sessionB>` 直接对比两个会话的 token 明细。

通过标准（同时满足）：

- [ ] 通过率 Δ ≥ -2pp（McNemar p > 0.05 或实验更好）
- [ ] 总 token 显著下降（目标 ≥ 30%）
- [ ] 轮次与工具调用不上升
- [ ] 墙钟时间不劣化超过 1%

---

## 4. 针孔召回（Pinhole Recall）

**目的**：证明「被省略的区域里，模型仍能拿到需要的那一条」——而且是**直接看到**，不是知道去哪找。

`eval/pinhole.py` 覆盖 8 类 × 25 题：测试错误行、测试名、构建 WARN、构建普通行 SHA、
search 第 3 个匹配、JSON 第 33 条、CSV 第 16 行、git diff 新增行。每题把唯一事实插到
「一定会被省略」的位置，分别统计：

* **visible**：事实逐字出现在模型实际看到的输出（正文 / `facts:` / `index:` / JSON `_tokenless_facts`）；
* **retrieve**：用标记 id 取回原文后能命中。`pass` 时模型直接看到原文，记 visible。

门槛：**visible ≥ 99%**（200 题最多错 2 题）。retrieve 只作为对照列，**不参与判定**。

为什么能到 100%：L2 省略后会输出**紧凑事实索引**（`index:` 行），逐条列出被省略区域的
唯一事实——错误/告警行、全部用例名（同名规律用 `test_case_{00000..02999}` 无损区间编码）、
`file:line`、标识符/SHA、JSON/CSV 关键字段（`sha=`、`tickets=#4800`、`meta.region=…`）、
搜索符号（`file: 行号:符号`）。索引有字符预算（≈输入大小，上限 1MB），**装不下就整体 pass**，
所以不会出现「压了但丢了」；代价是压缩率下降（见 §2.1），这是准确率优先的自觉取舍。

若 visible 掉下来，先看 `tokenless stats list` 的 `guard` 字段：`fact_budget` /
`error_lines_dropped` 说明守卫按设计 fail-closed，需要调大 `index_budget` 或改分类策略；
`index_not_visible` 则是真 bug，应补进 `fixtures/` 与 `selftest`。

---

## 5. 重跑率与轮次监控

```bash
tokenless stats summary     # records / replaced / passed / saved / latency（含 pass 的最坏延迟）
tokenless stats list -n 50  # 逐条看 action 与 pct
```

关注：

* `action=pass` 占比过高 → 分类不准或阈值过严（先看 `class` 分布）。
* 同一 `session` 里同一命令反复出现 → 说明模型在「重跑找信息」，应检查守卫是否漏了关键行。
* 内核自带「同命令 3 次内被压缩过就放行」的保护，避免把重跑也压掉。

---

## 6. 性能基线怎么复现

```bash
# 内置：1MB pytest（内核 + 整链）、1MB 检索列表
./tokenless selftest --verbose | grep perf

# 只看估算器（字符/token 系数）
./tokenless calibrate fixtures/test/pytest_fail.txt fixtures/json/api_response.json
```

端到端（含进程启动与 stdin 解析）用同一个 `hook` 入口就能复现：

```bash
python3 - <<'PY'
import json, subprocess, time
text = open("fixtures/test/pytest_fail.txt").read() * 30
payload = json.dumps({"v":1,"host":"tmp","event":"post-tool","tool":"Bash",
  "input":{"command":"pytest -q"},"session_id":"perf","result":{"text":text,"exit_code":0}}).encode()
for _ in range(5):
    t0 = time.perf_counter()
    subprocess.run(["target/release/tokenless","hook","--host","tmp","--event","post-tool",
                    "--protocol","v1"], input=payload, stdout=subprocess.DEVNULL)
    print(f"{(time.perf_counter()-t0)*1000:.1f}ms")
PY
```

估算器是**保守近似**（ASCII 约 4 char/token，CJK 约 1 token/char），只用于净收益门控与统计；
它不追求与任何具体分词器逐 token 对齐，误差方向偏「低估节省」，避免「看起来省了其实没省」。

---

## 7. 回归要求

任何改动压缩/守卫逻辑的 PR 必须：

1. `scripts/test.sh` 全绿（含 39 项 selftest）与 `python3 eval/pinhole.py` visible ≥ 99%；
2. 若引入新的输出形态，先在 `fixtures/<class>/` 加样本，再改代码；
3. 不允许降低 `min_saved_pct` / `net_win_min_tokens`，也不允许把针孔门槛从 visible 改成 retrieve；
4. 若改动影响守卫语义，必须在 `docs/protocol.md` 的第 4 节同步更新。
