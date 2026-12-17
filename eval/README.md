# eval/ 评测脚本

设计文档要求的三类评测：**针孔召回**、**任务级 A/B**、**工具选择/重跑监控**。
前两个脚本在仓库内可直接运行；工具选择用 `stats` + A/B 的轮次字段复核。

## 1. 针孔召回（200 题）

```bash
# 8 类 × 25 = 200 题
python3 eval/pinhole.py --bin target/release/tokenless

# 快速冒烟：8 类 × 5
python3 eval/pinhole.py --quick

# 机器可读
python3 eval/pinhole.py --json
```

输出两列（外加每类的替换次数与字节节省率）：

* **visible**：事实是否逐字出现在模型实际看到的内容里（正文 / `facts:` / `index:` / JSON
  `_tokenless_facts`；`pass` 时看原文）；
* **retrieve**：用标记里的 id 调 `tokenless retrieve` 能否取回（`pass` 时等同 visible）。

判定：**visible ≥ 99%**（`--threshold` 可调，但不要往下调）。retrieve 只是对照列，不参与判定。

为什么能到 100%：L2 省略后会输出**紧凑事实索引**（`index:`），把所有被省略区域的唯一事实
逐条列出（用例名用 `test_case_{00000..02999}` 无损区间编码，搜索匹配用 `file: 行号:符号`，
JSON/CSV 用关键字段）。索引有字符预算，装不下就整次 `pass`，所以不会「压了但丢了」。

当前实测（本机、release 构建，200 题）：

```
category           visible  retrieve  replace   saved
test_error        25/25     25/25     25/25     98.7%
test_name         25/25     25/25     25/25     99.0%
build_warn        25/25     25/25     25/25     68.6%
build_sha         25/25     25/25     25/25     68.7%
search_symbol     25/25     25/25     25/25     47.2%
json_record       25/25     25/25     25/25     51.1%
csv_row           25/25     25/25     25/25     33.8%
diff_added        25/25     25/25      0/25      0.0%   （该样本没有可省略行，pass 即全可见）
可见召回 100.0%（门槛 99%）→ PASS；样本 46.8MB → 16.7MB（-64.4%）
```

## 2. 任务级 A/B（非劣）

```bash
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}' --runs 1 \
    --usage-file /tmp/usage.json     # agent 每次运行后写 {"tokens":…,"turns":…,"tool_calls":…}

# 只校验配对流程（不调用 agent）
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}' --dry-run
```

* `TOKENLESS_DISABLE=1` 为基线，未设置为实验；同一 prompt/cwd 配对执行；
* 通过判定：agent 退出码 0，且任务自带 `check`（可选 shell 命令）退出 0；
* 输出 Δpp 与 McNemar 精确检验 p 值，门槛 **Δ ≥ -2pp**；
* 同时统计 **token（`--usage-file`，缺省退化到 `tokenless stats`，只对实验侧有效）、
  平均轮次、平均工具调用数、平均墙钟**，并给出变化百分比；
* `--dry-run` 只打印配对计划（任务数、配对次数、两侧含义），**不调用 agent**。

真正的 A/B 需要 30~50 个任务与真实模型凭证，本仓库只提供可执行框架与示例任务
（`tasks.example.jsonl`），不内置任何模型调用。

## 3. 工具选择 / 重跑

```bash
tokenless stats summary
tokenless stats list -n 100
```

关注 `action=pass` 占比、同 `session` 同命令重复次数、以及 A/B 里记录的轮次/工具调用数；
内核自带「同会话同命令 3 次内压缩过就放行」的保护，避免把重跑压掉。
