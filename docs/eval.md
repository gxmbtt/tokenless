# 验收与度量

> 「省 token」不是唯一目标。本文件定义什么算通过、怎么量、以及当前实测数据。

## 1. 三条硬指标

| 指标 | 门槛 | 怎么量 |
|---|---|---|
| 任务准确率非劣 | 配对 A/B，Δ ≥ **-2pp**（McNemar） | 同一批任务开/关压缩各跑一次，比较通过率 |
| 针孔召回 | ≥ **99%** | 答案只存在于「会被压缩的区域」的探针任务 |
| 重跑率不上升 | 不超过基线 | `stats` 里同会话同命令重复次数；内核内置重跑检测 |

附加约束：

| 约束 | 门槛 |
|---|---|
| 单次拦截延迟 | 内核 p99 ≤ 15ms（1MB 输入）；整链（含 stash 落盘）p99 ≤ 25ms；硬超时 50ms 后放行 |
| 会话墙钟开销 | ≤ 1% |
| 常驻内存 | ≤ 20MB |
| 外部依赖 | 无（无网络、无模型调用） |

---

## 2. 一键自测（29 项）

```bash
scripts/test.sh            # cargo test（26 项单测）+ 构建 + selftest
./tokenless selftest --verbose
```

覆盖范围：

| 组 | 用例 |
|---|---|
| 分类 | 11 个黄金样本（test/build/search-list/json/csv/log/html/git-status/git-log/git-diff/unknown）逐个断言类别 |
| 压缩 | 每个样本跑真实内核，断言「发生了替换」「带恢复标记」「L2 类别节省 ≥ 25%」 |
| 守卫 | 埋在 800 行噪音里的 `ERROR` 行必须保留；二次压缩必须放行（幂等） |
| 门控 | <400 token 输出放行；二次压缩放行 |
| 放行 | `Read` 工具放行；含 NUL 的二进制放行 |
| stash | 写入→取回逐字一致 |
| 协议 | 非法 JSON 静默放行；未知协议版本返回 `pass` |
| 中文 | 中文错误行（`[错误] 模块未找到`）必须可见 |
| 灰度 | shadow 模式 pass 且不改写；早退 pass 仍写 stats |
| 截断 | >1MB 输出首行有 `input truncated` banner |
| 宿主 | Claude Code 输出形状正确；Codex 零输出；dsh 返回 v1 `replace` |
| MCP | `tools/list` 注入 `tokenless_retrieve`；`$ref` 与 `$defs` 同时保留；`big_log` 可 `retrieve` 还原；`big_json` 整段合法 JSON；`isError=true` 原样透传 |
| 安装器 | `--dry-run` 不写文件；写入后可卸载；卸载无残留 |
| 检索 | CLI `retrieve` 与原文逐字节一致（不额外补换行） |
| 性能 | 真实形态 1MB pytest 的内核 p99；1MB 整链 p99 |

### 2.1 本机实测（共享 CI 环境，2026-12）

```
selftest: 29 passed, 0 failed

分类: 11/11 正确
节省（单样本，selftest 实测）:
  test/pytest_fail.txt     test         38271 → 743   tokens  98.1%
  build/npm_build.txt      build         2420 → 201           91.7%
  search-list/rg_hits.txt  search-list   2403 → 623           74.1%
  json/api_response.json   json         14049 → 2332          83.4%
  csv/rows.csv             csv           4070 → 301           92.6%
  log/app.log              log          10532 → 141           98.7%
  git-diff/large.diff      git-diff     18490 → 7209          61.0%
  html / git-status / git-log / unknown  按设计为 L1 或放行（不去改语义）
  TOTAL                                  90235 → 11550         87.2%

性能（真实形态 1MB pytest，30 次）:
  内核 compress: p50 5.9ms  p99 6.1ms
  整链（+stash 落盘+统计）: p50 12.8ms  p99 15.2ms
  独立探针：1MB search ≈14ms、1MB errlog ≈16ms、合法 1MB JSON ≈15ms（replace，99.6%）

MCP（echo server，tools/list 原始 JSON 字节数）:
  direct 5220B → 经代理 1969B（-62.3%），且仍注入 tokenless_retrieve
```

> html / git-status / git-log 默认是 L1（信息保持）或直接放行：这三类原始输出本身信息密度低、
> 语义敏感（分支状态、提交历史、页面结构），宁可不省也不改写。需要更激进可配 `level_max = 2`。

> 数字会随机器变化，门槛在 `selftest` 里写死，可直接复跑。

### 2.2 仓库内评测脚本

```bash
python3 eval/pinhole.py --bin target/release/tokenless   # 200 题针孔（8×25）
python3 eval/pinhole.py --quick                          # 8×5 冒烟
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}'           # 任务级 A/B（McNemar）
```

* 针孔输出 **visible** 与 **retrieve** 两列；判定用「visible 或 retrieve ≥ 99%」。
  visible 单独公示：facts 覆盖头尾与采样区，逐条测试名/任意位置 SHA 全量可见会抵消收益，
  超出部分由 `tokenless retrieve` 兜底。
* A/B 用 `TOKENLESS_DISABLE=1` 做基线，配对比较通过率，门槛 Δ ≥ -2pp。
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
5. 用 `tokenless stats compare <sessionA> <sessionB>` 直接对比两个会话的 token 明细。

通过标准（同时满足）：

- [ ] 通过率 Δ ≥ -2pp（McNemar p > 0.05 或实验更好）
- [ ] 总 token 显著下降（目标 ≥ 30%）
- [ ] 轮次与工具调用不上升
- [ ] 墙钟时间不劣化超过 1%

---

## 4. 针孔召回（Pinhole Recall）

**目的**：证明「被省略的区域里，模型仍能拿到需要的那一条」。

`eval/pinhole.py` 覆盖 8 类 × 25 题：测试错误行、测试名、构建 WARN、构建普通行 SHA、
search 第 3 个匹配、JSON 第 33 条、CSV 第 16 行、git diff 新增行。每题放一个唯一事实，分别统计：

* **visible**：事实出现在模型实际看到的输出（含 facts / JSON `_tokenless_facts`）；
* **retrieve**：用标记 id 取回原文后能命中；`pass` 时模型直接看到原文，记 visible。

门槛：**visible 或 retrieve ≥ 99%**（200 题最多错 2 题）。visible 是公示指标：
facts 有 900 字符预算，只承诺覆盖头尾/采样区与前若干条被省略记录；任意位置的测试名与 SHA
若要求全量可见，facts 会膨胀到与原文同量级，违背压缩目标。

若 retrieve 失败，属于守卫/ stash bug，应补进 `fixtures/` 与 `selftest`。

---

## 5. 重跑率与轮次监控

```bash
tokenless stats summary     # records / replaced / passed / saved / latency
tokenless stats list -n 50  # 逐条看 action 与 pct
```

关注：

* `action=pass` 占比过高 → 分类不准或阈值过严（先看 `class` 分布）。
* 同一 `session` 里同一命令反复出现 → 说明模型在「重跑找信息」，应检查守卫是否漏了关键行。
* 内核自带「同命令 3 次内被压缩过就放行」的保护，避免把重跑也压掉。

---

## 6. 性能基线怎么复现

```bash
# 内置：1MB 输入 × 30 次
./tokenless selftest --verbose | grep perf

# 只看估算器（字符/token 系数）
./tokenless calibrate fixtures/test/pytest_fail.txt fixtures/json/api_response.json
```

估算器是**保守近似**（ASCII 约 4 char/token，CJK 约 1 token/char），只用于净收益门控与统计；
它不追求与任何具体分词器逐 token 对齐，误差方向偏「低估节省」，避免「看起来省了其实没省」。

---

## 7. 回归要求

任何改动压缩/守卫逻辑的 PR 必须：

1. `scripts/test.sh` 全绿（含 29 项 selftest）；
2. 若引入新的输出形态，先在 `fixtures/<class>/` 加样本，再改代码；
3. 不允许降低 `min_saved_pct` 或 `net_win_min_tokens` 来「让测试通过」；
4. 若改动影响守卫语义，必须在 `docs/protocol.md` 的第 4 节同步更新。
