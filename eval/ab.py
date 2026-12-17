#!/usr/bin/env python3
"""任务级 A/B：同一批任务，开/关压缩各跑一次，比较通过率（McNemar）。

这不是“内置自测”，需要你自己的 agent 命令与任务集（设计文档要求 30~50 题）。
脚本只负责配对执行、判定与统计，不绑定任何模型厂商。

任务文件 JSONL，每行：
  {"id":"t1","prompt":"...","cwd":"/repo","check":"test -f out.txt"}
  check 可选：在任务 cwd 下执行的 shell 命令，exit 0 视为通过；
  没有 check 时用 agent 命令的退出码判定。

用法：
  python3 eval/ab.py --tasks eval/tasks.example.jsonl \
      --agent-cmd 'my-agent --prompt {prompt}' --runs 1

  # 只看配对流程是否可用（不调用模型）：
  python3 eval/ab.py --tasks eval/tasks.example.jsonl --agent-cmd 'sh -c "echo {prompt}"' --dry-run
"""

import argparse
import json
import math
import os
import shlex
import subprocess
import sys


def run_one(cmd_tpl, task, disable):
    cmd = cmd_tpl.replace("{prompt}", task["prompt"]).replace("{id}", task["id"])
    env = dict(os.environ)
    env["TOKENLESS_DISABLE"] = "1" if disable else "0"
    p = subprocess.run(
        shlex.split(cmd),
        cwd=task.get("cwd") or None,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if p.returncode != 0:
        return False
    check = task.get("check")
    if not check:
        return True
    c = subprocess.run(check, shell=True, cwd=task.get("cwd") or None)
    return c.returncode == 0


def mcnemar_p(b, c):
    """精确二项检验（双侧），b/c 为不一致对数。"""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2**n)
    return min(1.0, 2 * tail)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks", required=True)
    ap.add_argument("--agent-cmd", required=True)
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--dry-run", action="store_true", help="只跑配对流程，不比较 token")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    tasks = [json.loads(line) for line in open(args.tasks, encoding="utf-8") if line.strip()]
    rows = []
    for _ in range(args.runs):
        for t in tasks:
            base = run_one(args.agent_cmd, t, disable=True)
            exp = run_one(args.agent_cmd, t, disable=False)
            rows.append({"id": t["id"], "base": base, "exp": exp})

    n = len(rows)
    base_pass = sum(r["base"] for r in rows)
    exp_pass = sum(r["exp"] for r in rows)
    b = sum(1 for r in rows if r["base"] and not r["exp"])
    c = sum(1 for r in rows if r["exp"] and not r["base"])
    delta_pp = (exp_pass - base_pass) / n * 100 if n else 0.0
    p = mcnemar_p(b, c)
    result = {
        "tasks": n,
        "base_pass": base_pass,
        "exp_pass": exp_pass,
        "delta_pp": round(delta_pp, 2),
        "mcnemar_p": round(p, 4),
        "base_only": b,
        "exp_only": c,
        "pass": delta_pp >= -2.0,
    }
    if args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    else:
        print(f"tasks={n} baseline={base_pass} compressed={exp_pass} Δ={delta_pp:+.1f}pp McNemar p={p:.3f}")
        print(f"base-only={b} exp-only={c} -> {'PASS' if result['pass'] else 'FAIL'}（门槛 Δ ≥ -2pp）")
    return 0 if result["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
