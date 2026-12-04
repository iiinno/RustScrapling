#!/usr/bin/env python3
"""bench/fair の JSON Lines を分類 x ツールで集計して Markdown の表にする。標準ライブラリのみ、ネットワーク不要。

規則 (issue #94):
- 取得層の試行数 n = 試行数 - error_route (DNS 等の経路の失敗は別の列に出し、分母に入れない)。
- n が 30 未満の組は、点推定 (取得率・中央値・p90・資源の代表値) を出さず、内訳の件数だけを出す。
- 所要時間は成功 (ok) と失敗で分けて出す (速い失敗で得をしないため)。p90 は nearest-rank。
- 取得率には Wilson の 95% 区間を付ける。区間が重なる差を「速い/遅い」「高い/低い」と書かない。
- 数字は入力の行から作る。手で書かない。
"""
from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
from collections import Counter, defaultdict
from pathlib import Path

VERDICTS = ("ok", "captcha", "consent", "block", "throttle", "empty", "error", "timeout")
MIN_N = 30


def percentile(sorted_vals: list[float], p: float) -> float | None:
    """nearest-rank。"""
    if not sorted_vals:
        return None
    k = max(1, math.ceil(p / 100 * len(sorted_vals)))
    return sorted_vals[k - 1]


def wilson(k: int, n: int, z: float = 1.96) -> tuple[float, float]:
    if n == 0:
        return (0.0, 0.0)
    p = k / n
    d = 1 + z * z / n
    c = p + z * z / (2 * n)
    m = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n))
    return ((c - m) / d, (c + m) / d)


def load(paths: list[str]) -> list[dict]:
    rows = []
    for p in paths:
        for i, line in enumerate(open(p, encoding="utf-8"), 1):
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError as e:
                sys.exit(f"{p}:{i}: JSON として読めない: {e}")
    return rows


def fmt(v, nd=2, unit=""):
    return "-" if v is None else f"{v:.{nd}f}{unit}"


def summarize(rows: list[dict]) -> dict:
    n_all = len(rows)
    route = [r for r in rows if r.get("error_route")]
    attr = [r for r in rows if not r.get("error_route")]
    cnt = Counter(r["verdict"] for r in attr)
    ok = [r for r in attr if r["verdict"] == "ok"]
    bad = [r for r in attr if r["verdict"] != "ok"]
    t_ok = sorted(r["elapsed_s"] for r in ok)
    t_bad = sorted(r["elapsed_s"] for r in bad)
    enough = len(attr) >= MIN_N
    s = {"n_all": n_all, "n": len(attr), "route": len(route), "counts": cnt, "enough": enough,
         "unverified": sum(1 for r in rows if r.get("expected_text_unverified"))}
    if enough:
        lo, hi = wilson(len(ok), len(attr))
        s.update(rate=len(ok) / len(attr), lo=lo, hi=hi,
                 ok_p50=percentile(t_ok, 50), ok_p90=percentile(t_ok, 90),
                 bad_p50=percentile(t_bad, 50), bad_p90=percentile(t_bad, 90),
                 rss_med=statistics.median(r["peak_rss_mb"] for r in attr),
                 cpu_med=statistics.median(r["cpu_s"] for r in attr))
    return s


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("jsonl", nargs="+", help="run.py が出した JSON Lines (複数可)")
    ap.add_argument("--exclude-unverified", action="store_true",
                    help="expected_text_unverified = true の URL の行を除く")
    ap.add_argument("--json", default=None, help="集計結果を JSON でも書き出す")
    args = ap.parse_args(argv)

    rows = load(args.jsonl)
    if args.exclude_unverified:
        rows = [r for r in rows if not r.get("expected_text_unverified")]
    if not rows:
        sys.exit("集計する行がない")
    groups: dict[tuple[str, str], list[dict]] = defaultdict(list)
    for r in rows:
        groups[(r["category"], r["tool"])].append(r)

    out = []
    out.append(f"入力: {', '.join(Path(p).name for p in args.jsonl)} ({len(rows)} 行)"
               + ("、expected_text 未確認の URL を除外" if args.exclude_unverified else ""))
    out.append("")
    out.append(f"n は経路の失敗 (error_route) を除いた試行数。n < {MIN_N} の組は点推定を出さず、内訳だけを示す。"
               "区間は Wilson 95%。")
    out.append("")
    dump = {}
    for cat in sorted({k[0] for k in groups}):
        out.append(f"### 分類 {cat}")
        out.append("")
        out.append("| ツール | n | 経路失敗 | " + " | ".join(VERDICTS) + " | 取得率 (95% 区間) | 成功 p50 / p90 (s) | "
                   "失敗 p50 / p90 (s) | RSS 中央値 (MB) | CPU 中央値 (s) |")
        out.append("|---|---:|---:|" + "---:|" * len(VERDICTS) + "---|---|---|---:|---:|")
        for tool in sorted({k[1] for k in groups if k[0] == cat}):
            s = summarize(groups[(cat, tool)])
            dump[f"{cat}/{tool}"] = {k: (dict(v) if isinstance(v, Counter) else v) for k, v in s.items()}
            counts = " | ".join(str(s["counts"].get(v, 0)) for v in VERDICTS)
            if s["enough"]:
                rate = f'{s["rate"] * 100:.1f}% ({s["lo"] * 100:.0f}-{s["hi"] * 100:.0f}%)'
                okt = f'{fmt(s["ok_p50"])} / {fmt(s["ok_p90"])}'
                badt = f'{fmt(s["bad_p50"])} / {fmt(s["bad_p90"])}'
                rss, cpu = fmt(s["rss_med"], 0), fmt(s["cpu_med"])
            else:
                rate = okt = badt = rss = cpu = "-"
            out.append(f'| {tool} | {s["n"]} | {s["route"]} | {counts} | {rate} | {okt} | {badt} | {rss} | {cpu} |')
        out.append("")
    unver = sum(1 for r in rows if r.get("expected_text_unverified"))
    if unver:
        out.append(f"注: expected_text 未確認の URL の試行が {unver} 行含まれる (`--exclude-unverified` で除ける)。")
    text = "\n".join(out) + "\n"
    sys.stdout.write(text)
    if args.json:
        Path(args.json).write_text(json.dumps(dump, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
