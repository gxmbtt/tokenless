#!/usr/bin/env python3
"""针孔召回评测：答案只存在于会被压缩的区域。

8 类 × N 个探针（默认 25，即 200 道题）。每道题构造一个唯一事实，把它放在
“大概率被省略”的位置，然后：

1. 调 `tokenless hook --protocol v1` 压缩；
2. visible：事实是否出现在模型实际看到的输出里（pass 时看原文）；
3. retrieve：用恢复标记里的 id 调 `tokenless retrieve`，事实是否能取回。

设计目标（docs/eval.md）：retrieve 合计 ≥ 99%；visible 单独统计并公示——
为了 token 收益，facts 只承诺覆盖“头尾与采样区”的标识符，不是全量。

用法：
  python3 eval/pinhole.py --bin target/release/tokenless
  python3 eval/pinhole.py --quick           # 8 × 5
  python3 eval/pinhole.py --json            # 机器可读
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time

ID_RE = re.compile(r"\[tokenless:([0-9a-f]{8})\]|_tokenless_retrieve\"\s*:\s*\"([0-9a-f]{8})\"")


def base_test(n=3000):
    lines = ["============================= test session starts =============================="]
    for i in range(n):
        lines.append(f"tests/test_mod.py::test_case_{i:05d} PASSED [{i // 30:3d}%]")
    lines.append("========================= 3000 passed in 12.3s ========================")
    return lines


def base_build(n=12000):
    lines = []
    for i in range(n):
        lines.append(f"adding package dep-{i:05d}@1.0.{i % 10} sha=deadbeef{i:04x}")
    return lines


def base_search(files=200, per=25):
    lines = []
    for f in range(files):
        for i in range(per):
            lines.append(f"src/mod_{f:03d}.rs:{i + 1}: fn symbol_{f}_{i}()")
    return lines


def base_json(records=600):
    items = []
    for i in range(records):
        items.append({"id": i, "sha": f"c0ffee{i:04d}", "name": f"record_{i}", "v": "x" * 40})
    return json.dumps(items, separators=(",", ":"))


def base_csv(rows=800):
    lines = ["id,name,value,sha"]
    for i in range(rows):
        lines.append(f"row_{i},name_{i},{i},decaf{i:04d}")
    return "\n".join(lines)


def base_diff(files=120, per=40):
    """真实形态 diff：每个文件多个 hunk，带上下文/删除/新增行。"""
    lines = []
    for f in range(files):
        lines.append(f"diff --git a/src/big_{f}.rs b/src/big_{f}.rs")
        lines.append(f"--- a/src/big_{f}.rs")
        lines.append(f"+++ b/src/big_{f}.rs")
        for h in range(per // 10):
            lines.append(f"@@ -{h * 20 + 1},10 +{h * 20 + 1},12 @@")
            for c in range(4):
                lines.append(f" let ctx_{f}_{h}_{c} = compute({c});")
            for c in range(3):
                lines.append(f"-let old_{f}_{h}_{c} = legacy({c});")
                lines.append(f"+let new_{f}_{h}_{c} = modern({c});")
    return lines


def probe(category, k, n):
    """返回 (text, fact, command)。fact 必须唯一。"""
    fact = f"PINHOLE-{category}-{k}-a9f3"
    pos = (k * 37) % 100  # 0..99，覆盖不同区域
    if category == "test_error":
        lines = base_test()
        at = len(lines) // 2 + k * 3
        lines.insert(at, f"E   RuntimeError: {fact} at db/schema.sql:214")
        return "\n".join(lines), fact, "pytest -q"
    if category == "test_name":
        lines = base_test()
        at = 1000 + pos * 19
        lines[at] = f"tests/test_mod.py::test_{fact} PASSED [ 50%]"
        return "\n".join(lines), fact, "pytest -q"
    if category == "build_warn":
        lines = base_build()
        at = len(lines) // 2 + k * 7
        lines.insert(at, f"npm WARN deprecated {fact}@1.0.0: use v2")
        return "\n".join(lines), fact, "npm run build"
    if category == "build_sha":
        lines = base_build()
        at = 1000 + pos * 101
        sha = f"c0ffee{k:04x}{pos:02x}"
        lines[at] = f"adding package probe-{k}@2.0.0 sha={sha}"
        return "\n".join(lines), sha, "npm run build"
    if category == "search_symbol":
        lines = base_search()
        f = (k * 13) % 200
        symbol = fact.replace("-", "_")
        # 第 3 个匹配起（设计文档明确列为针孔类别）。
        lines[f * 25 + 2] = f"src/mod_{f:03d}.rs:3: fn {symbol}()"
        return "\n".join(lines), symbol, "rg symbol"
    if category == "json_record":
        text = base_json()
        obj = json.loads(text)
        # 第 33 条起（前 32 条会被保留）。
        idx = 32 + (k * 7) % 400
        sha = f"beef{idx:06x}"
        obj[idx]["sha"] = sha
        return json.dumps(obj, separators=(",", ":")), sha, ""
    if category == "csv_row":
        lines = base_csv().split("\n")
        # 第 16 行之后（前 15 行 + 表头会被保留）。
        idx = 16 + (k * 9) % 600
        lines[idx] = f"row_pin_{k},name_{idx},{idx},beef{idx:06x}"
        return "\n".join(lines), f"row_pin_{k}", ""
    if category == "diff_added":
        lines = base_diff()
        at = 300 + pos * 9
        symbol = fact.replace("-", "_")
        lines[at] = f"+fn {symbol}() -> usize {{ 1 }}"
        return "\n".join(lines), symbol, "git diff"
    raise ValueError(category)


CATEGORIES = [
    "test_error",
    "test_name",
    "build_warn",
    "build_sha",
    "search_symbol",
    "json_record",
    "csv_row",
    "diff_added",
]


def run_hook(binary, text, command, home, session):
    payload = {
        "v": 1,
        "host": "pinhole",
        "event": "post-tool",
        "tool": "Bash",
        "input": {"command": command},
        "session_id": session,
        "result": {"text": text, "exit_code": 0},
    }
    env = dict(os.environ, TOKENLESS_HOME=home)
    p = subprocess.run(
        [binary, "hook", "--host", "pinhole", "--event", "post-tool", "--protocol", "v1"],
        input=json.dumps(payload, ensure_ascii=False).encode(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    try:
        resp = json.loads(p.stdout)
    except Exception:
        return "error", text, ""
    if resp.get("action") == "replace":
        return "replace", resp.get("output") or "", ""
    return "pass", text, ""


def run_retrieve(binary, home, sid):
    env = dict(os.environ, TOKENLESS_HOME=home)
    p = subprocess.run([binary, "retrieve", sid], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
    return p.stdout.decode("utf-8", "ignore") if p.returncode == 0 else ""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default="target/release/tokenless")
    ap.add_argument("--per-category", type=int, default=25)
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--json", action="store_true")
    ap.add_argument(
        "--threshold",
        type=float,
        default=99.0,
        help="可见召回门槛（设计文档 §7：针孔召回 ≥99%%，且必须是 visible 不是 retrieve）",
    )
    args = ap.parse_args()
    per = 5 if args.quick else args.per_category

    home = tempfile.mkdtemp(prefix="tokenless-pinhole-")
    rows = []
    for cat in CATEGORIES:
        vis = ret = 0
        fails = []
        replaced = 0
        before = after = 0
        for k in range(per):
            text, fact, cmd = probe(cat, k, per)
            action, seen, sid = run_hook(args.bin, text, cmd, home, f"{cat}-{k}-{time.time_ns()}")
            m = ID_RE.search(seen)
            if not sid and m:
                sid = m.group(1) or m.group(2)
            visible = fact in seen
            # pass 表示模型看到完整原文，不需要 retrieve。
            if action == "pass":
                retrieved = visible
            else:
                got = run_retrieve(args.bin, home, sid) if sid else ""
                retrieved = fact in got
            vis += 1 if visible else 0
            ret += 1 if retrieved else 0
            if action == "replace":
                replaced += 1
            before += len(text.encode())
            after += len(seen.encode()) if action == "replace" else len(text.encode())
            if not (visible or retrieved):
                fails.append(k)
        rows.append({
            "category": cat,
            "visible": vis,
            "retrieve": ret,
            "total": per,
            "miss": fails,
            "replaced": replaced,
            "bytes_before": before,
            "bytes_after": after,
            "saved_pct": round((1 - after / before) * 100, 1) if before else 0.0,
        })

    total_vis = sum(r["visible"] for r in rows)
    total_ret = sum(r["retrieve"] for r in rows)
    total = sum(r["total"] for r in rows)
    b0 = sum(r["bytes_before"] for r in rows)
    b1 = sum(r["bytes_after"] for r in rows)
    saved = round((1 - b1 / b0) * 100, 1) if b0 else 0.0
    vis_pct = total_vis / total * 100 if total else 0.0
    ok = vis_pct >= args.threshold
    if args.json:
        print(json.dumps({
            "rows": rows,
            "visible": total_vis,
            "retrieve": total_ret,
            "total": total,
            "visible_pct": round(vis_pct, 1),
            "threshold": args.threshold,
            "bytes_before": b0,
            "bytes_after": b1,
            "saved_pct": saved,
            "ok": ok,
        }, indent=2, ensure_ascii=False))
        return 0 if ok else 1
    print(
        f"{'category':16s} {'visible':>9s} {'retrieve':>9s} {'replace':>8s} {'saved':>7s}  miss"
    )
    for r in rows:
        print(
            f"{r['category']:16s} {r['visible']:3d}/{r['total']:<5d} {r['retrieve']:3d}/{r['total']:<5d} "
            f"{r['replaced']:3d}/{r['total']:<4d} {r['saved_pct']:6.1f}%  {r['miss']}"
        )
    print(f"{'TOTAL':16s} {total_vis:3d}/{total:<5d} {total_ret:3d}/{total:<5d} "
          f"{'':>8s} {saved:6.1f}%")
    print(
        f"可见召回 {vis_pct:.1f}%（门槛 {args.threshold:.0f}%）→ "
        f"{'PASS' if ok else 'FAIL'}；样本 {b0} -> {b1} 字节"
    )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
