"""bench/fair の JSON Lines から、README 用のツール別の要約表 (Markdown) を作る。

report.py の詳しい表 (分類 x ツール、Wilson 区間つき) を README 1 表に縮めたもの。
数字は入力の行から作る。手で書かない。経路の失敗 (error_route) は分母に入れない。
"""

import argparse
import json
import math
import statistics

TOOLS = [
    "rustscrapling_cold",
    "rustscrapling_warm",
    "scrapling_fetcher",
    "scrapling_stealthy",
    "curl_cffi",
    "playwright",
    "camoufox",
    "crawl4ai",
]


def p90(values):
    ordered = sorted(values)
    return ordered[max(0, math.ceil(0.9 * len(ordered)) - 1)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jsonl", nargs="+")
    args = parser.parse_args()
    rows = [json.loads(line) for path in args.jsonl for line in open(path, encoding="utf-8")]
    print("| Tool | A docs | B JS | C Cloudflare | D general | All | Success time p50 / p90 (s) | Peak RSS p50 (MB) |")
    print("|---|---:|---:|---:|---:|---:|---|---:|")
    for tool in TOOLS:
        trials = [r for r in rows if r["tool"] == tool and not r.get("error_route")]
        if not trials:
            continue
        cells = []
        for category in "ABCD":
            in_category = [r for r in trials if r["category"] == category]
            ok = sum(r["verdict"] == "ok" for r in in_category)
            cells.append(f"{ok}/{len(in_category)}")
        ok_rows = [r for r in trials if r["verdict"] == "ok"]
        elapsed = [r["elapsed_s"] for r in ok_rows]
        rss = statistics.median(r["peak_rss_mb"] for r in trials)
        rate = 100 * len(ok_rows) / len(trials)
        print(
            f"| {tool} | {' | '.join(cells)} | {len(ok_rows)}/{len(trials)} ({rate:.1f}%) "
            f"| {statistics.median(elapsed):.2f} / {p90(elapsed):.2f} | {rss:.0f} |"
        )


if __name__ == "__main__":
    main()
