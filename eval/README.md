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

输出两列：

* **visible**：事实是否出现在模型实际看到的内容里（pass 时看原文）；
* **retrieve**：用标记里的 id 调 `tokenless retrieve` 能否取回（pass 时等同 visible）。

判定：**retrieve（visible 或 retrieve）≥ 99%** 为通过。visible 单独公示，
因为 facts 只承诺覆盖「头尾 + 采样区 + 前若干条被省略记录」的标识符；
逐条测试名/任意位置的 SHA 全量可见会抵消压缩收益，超出部分由 retrieve 兜底。
当前实测（本机、release 构建，200 题）：visible 87/200，retrieve 200/200（100%）。
visible 的分布：错误行/WARN/diff 新增行 100%，search 第 3 个匹配与 JSON/CSV 前段部分可见，
任意位置的测试名与非错误行 SHA 主要依赖 retrieve（这是 facts 预算下的取舍）。

## 2. 任务级 A/B（非劣）

```bash
python3 eval/ab.py --tasks eval/tasks.example.jsonl \
    --agent-cmd 'your-agent --prompt {prompt}' --runs 1
```

* `TOKENLESS_DISABLE=1` 为基线，未设置为实验；同一 prompt/cwd 配对执行；
* 通过判定：agent 退出码 0，且任务自带 `check`（可选 shell 命令）退出 0；
* 输出 Δpp 与 McNemar 精确检验 p 值，门槛 **Δ ≥ -2pp**；
* `--dry-run` 只验证配对流程，不调用模型。

真正的 A/B 需要 30~50 个任务与真实模型凭证，本仓库只提供可执行框架与示例任务
（`tasks.example.jsonl`），不内置任何模型调用。

## 3. 工具选择 / 重跑

```bash
tokenless stats summary
tokenless stats list -n 100
```

关注 `action=pass` 占比、同 `session` 同命令重复次数、以及 A/B 里记录的轮次/工具调用数；
内核自带「同会话同命令 3 次内压缩过就放行」的保护，避免把重跑压掉。
