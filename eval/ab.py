#!/usr/bin/env python3
"""任务级 A/B：同一批任务，开/关压缩各跑一次，比较通过率与用量（McNemar）。

这不是“内置自测”，需要你自己的 agent 命令与任务集（设计文档要求 30~50 题）。
脚本只负责配对执行、判定与统计，不绑定任何模型厂商。

任务文件 JSONL，每行：
  {"id":"t1","prompt":"...","cwd":"/repo","check":"test -f out.txt"}
  check 可选：在任务 cwd 下执行的 shell 命令，exit 0 视为通过；
  没有 check 时用 agent 命令的退出码判定。

用量（token / 轮次 / 工具调用）的两种来源，任选其一：
  1. `--usage-file <path>`：每次运行前删除，运行后由你的 agent 写出
     {"tokens": 1234, "turns": 7, "tool_calls": 12}；
  2. 不给时用 `tokenless stats summary --json`：只对“开启压缩”的一侧有意义，
     基线侧没有记录（TOKENLESS_DISABLE=1 不记账），因此 token 对比会标注 n/a。

用法：
  python3 eval/ab.py --tasks eval/tasks.example.jsonl \
      --agent-cmd 'my-agent --prompt {prompt}' --runs 3 \
      --usage-file /tmp/usage.json

  # 只校验配对流程与任务集，不调用模型（真正短路）：
  python3 eval/ab.py --tasks eval/tasks.example.jsonl \
      --agent-cmd 'my-agent --prompt {prompt}' --dry-run
"""

import argparse
import json
import math
import os
import shlex
import statistics
import subprocess
import sys
import time


def run_cmd(cmd_tpl, task, disable, usage_file):
    # 先按 shell 规则切分模板，再逐个参数替换占位符：先替换再 split 会把
    # 带空格的提示拆成多个参数（独立测试报告 P3）。
    argv = [
        a.replace("{prompt}", task["prompt"]).replace("{id}", task["id"])
        for a in shlex.split(cmd_tpl)
    ]
    env = dict(os.environ)
    env["TOKENLESS_DISABLE"] = "1" if disable else "0"
    if usage_file:
        env["TOKENLESS_AB_USAGE"] = usage_file
        try:
            os.unlink(usage_file)
        except FileNotFoundError:
            pass
    t0 = time.perf_counter()
    p = subprocess.run(
        argv,
        cwd=task.get("cwd") or None,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    wall_ms = (time.perf_counter() - t0) * 1000.0
    ok = p.returncode == 0
    check = task.get("check")
    if ok and check:
        c = subprocess.run(check, shell=True, cwd=task.get("cwd") or None)
        ok = c.returncode == 0
    usage = read_usage(usage_file)
    return {"ok": ok, "wall_ms": wall_ms, **usage}


def read_usage(path):
    if not path or not os.path.exists(path):
        return {"tokens": None, "turns": None, "tool_calls": None}
    try:
        with open(path, encoding="utf-8") as f:
            d = json.load(f)
    except Exception:
        return {"tokens": None, "turns": None, "tool_calls": None}
    return {
        "tokens": d.get("tokens"),
        "turns": d.get("turns"),
        "tool_calls": d.get("tool_calls"),
    }


def tokenless_stats_tokens():
    """从 tokenless stats summary --json 读 (before, after)；失败返回 (None, None)。"""
    try:
        p = subprocess.run(
            ["tokenless", "stats", "summary", "--json"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        d = json.loads(p.stdout)
        return d.get("tokens_before"), d.get("tokens_after")
    except Exception:
        return None, None


def mcnemar_p(b, c):
    """精确二项检验（双侧），b/c 为不一致对数。"""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2**n)
    return min(1.0, 2 * tail)


def summarize(rows, key):
    vals = [r[key] for r in rows if r.get(key) is not None]
    if not vals:
        return None
    return sum(vals)


def mean(rows, key):
    vals = [r[key] for r in rows if r.get(key) is not None]
    return statistics.fmean(vals) if vals else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks", required=True)
    ap.add_argument("--agent-cmd", required=True)
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--usage-file", default="", help="agent 每次运行后写用量的 JSON 路径")
    ap.add_argument("--dry-run", action="store_true", help="只校验任务集与配对流程，不调用 agent")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    tasks = [json.loads(line) for line in open(args.tasks, encoding="utf-8") if line.strip()]
    if not tasks:
        print("任务集为空", file=sys.stderr)
        return 2
    if args.dry_run:
        plan = {
            "tasks": len(tasks),
            "runs": args.runs,
            "pairs": len(tasks) * args.runs * 2,
            "arms": ["baseline(TOKENLESS_DISABLE=1)", "compressed"],
            "usage_source": args.usage_file or "tokenless stats",
            "task_ids": [t["id"] for t in tasks],
        }
        print(json.dumps(plan, indent=2, ensure_ascii=False))
        return 0

    base_rows, exp_rows, pairs = [], [], []
    for _ in range(args.runs):
        for t in tasks:
            base = run_cmd(args.agent_cmd, t, True, args.usage_file)
            exp = run_cmd(args.agent_cmd, t, False, args.usage_file)
            base_rows.append(base)
            exp_rows.append(exp)
            pairs.append({"id": t["id"], "base": base["ok"], "exp": exp["ok"]})

    n = len(pairs)
    base_pass = sum(1 for r in pairs if r["base"])
    exp_pass = sum(1 for r in pairs if r["exp"])
    b = sum(1 for r in pairs if r["base"] and not r["exp"])
    c = sum(1 for r in pairs if r["exp"] and not r["base"])
    delta_pp = (exp_pass - base_pass) / n * 100 if n else 0.0
    p = mcnemar_p(b, c)

    base_tokens = summarize(base_rows, "tokens")
    exp_tokens = summarize(exp_rows, "tokens")
    token_src = "usage"
    if base_tokens is None and exp_tokens is None:
        _, exp_after = tokenless_stats_tokens()
        exp_tokens = exp_after
        token_src = "stats"
    saved_pct = None
    if base_tokens and exp_tokens is not None:
        saved_pct = round((1 - exp_tokens / base_tokens) * 100, 1)

    base_wall = mean(base_rows, "wall_ms")
    exp_wall = mean(exp_rows, "wall_ms")
    wall_delta = round((exp_wall - base_wall) / base_wall * 100, 1) if base_wall else None

    result = {
        "tasks": n,
        "base_pass": base_pass,
        "exp_pass": exp_pass,
        "delta_pp": round(delta_pp, 2),
        "mcnemar_p": round(p, 4),
        "base_only": b,
        "exp_only": c,
        "tokens_base": base_tokens,
        "tokens_exp": exp_tokens,
        "tokens_saved_pct": saved_pct,
        "tokens_source": token_src,
        "turns_base": mean(base_rows, "turns"),
        "turns_exp": mean(exp_rows, "turns"),
        "tool_calls_base": mean(base_rows, "tool_calls"),
        "tool_calls_exp": mean(exp_rows, "tool_calls"),
        "wall_ms_base": round(base_wall, 1) if base_wall else None,
        "wall_ms_exp": round(exp_wall, 1) if exp_wall else None,
        "wall_delta_pct": wall_delta,
        "pass": delta_pp >= -2.0,
    }
    if args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    else:
        print(
            f"tasks={n} baseline={base_pass} compressed={exp_pass} "
            f"Δ={delta_pp:+.1f}pp McNemar p={p:.3f}"
        )
        print(f"base-only={b} exp-only={c} -> {'PASS' if result['pass'] else 'FAIL'}（门槛 Δ ≥ -2pp）")
        if saved_pct is None:
            print(f"tokens: n/a（来源 {token_src}；用 --usage-file 让两侧都可统计）")
        else:
            print(
                f"tokens: {base_tokens} -> {exp_tokens}（-{saved_pct}%，来源 {token_src}）"
            )
        print(
            f"turns: {result['turns_base']} -> {result['turns_exp']} · "
            f"tool_calls: {result['tool_calls_base']} -> {result['tool_calls_exp']}"
        )
        print(f"wall: {result['wall_ms_base']}ms -> {result['wall_ms_exp']}ms ({wall_delta}%)")
    return 0 if result["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
