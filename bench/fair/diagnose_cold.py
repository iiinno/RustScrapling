#!/usr/bin/env python3
"""Issue #110: cold 取得の段別タイムライン（HTTP / Obscura / Chrome / Cloudflare 解決）を解析する.

`RUSTSCRAPLING_TRACE_CDP_METHODS=1` を有効にして `rustscrapling auto <url> --direct`
を実行し、JSON の `tier_attempts` と stderr の `CDP t=<ms>ms ...` トレースから、
各段の開始・終了・所要時間と Cloudflare 解決・解決後待機のフェーズ内訳を出力する。
本文や Cookie・ヘッダは一切記録しない。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

CDP_LINE_RE = re.compile(r"^CDP t=(\d+)ms\s+(.*)$")


def parse_cdp_trace(stderr: str) -> list[dict[str, Any]]:
    events: list[dict[str, Any]] = []
    for raw in stderr.splitlines():
        m = CDP_LINE_RE.match(raw.strip())
        if not m:
            continue
        events.append({"t_ms": int(m.group(1)), "msg": m.group(2)})
    return events


def summarize_cdp_phases(events: list[dict[str, Any]]) -> dict[str, Any]:
    """CDP トレース行から主要マイルストーンの相対時刻 (ms) を抽出する。"""
    if not events:
        return {"event_count": 0, "first_cdp_ms": None, "last_cdp_ms": None, "phases": {}}

    first_ms = events[0]["t_ms"]
    last_ms = events[-1]["t_ms"]
    first_nav_ms: int | None = None
    first_nav_done_ms: int | None = None
    first_click_ms: int | None = None
    last_click_ms: int | None = None
    content_wait_ext: list[dict[str, Any]] = []
    solver_events: list[dict[str, Any]] = []
    doc_eval_count = 0

    for ev in events:
        t = ev["t_ms"]
        msg = ev["msg"]
        if first_nav_ms is None and "Page.navigate" in msg and "->" in msg:
            first_nav_ms = t
        elif first_nav_ms is None and "Page.navigate" in msg:
            first_nav_ms = t
        if first_nav_done_ms is None and "Page.navigate" in msg and ("ok" in msg or "<-" in msg):
            first_nav_done_ms = t
        if "Input.dispatchMouseEvent" in msg:
            if first_click_ms is None:
                first_click_ms = t
            last_click_ms = t
        if "Runtime.evaluate" in msg:
            doc_eval_count += 1
        if "content_wait" in msg:
            content_wait_ext.append(ev)
        if any(k in msg.lower() for k in ("cloudflare", "turnstile", "solve", "settle")):
            solver_events.append(ev)

    phases: dict[str, int | None] = {
        "cdp_span_ms": last_ms - first_ms,
        "to_first_navigate_ms": (first_nav_ms - first_ms) if first_nav_ms is not None else None,
        "to_first_click_ms": (first_click_ms - first_ms) if first_click_ms is not None else None,
        "click_span_ms": (
            (last_click_ms - first_click_ms)
            if first_click_ms is not None and last_click_ms is not None
            else None
        ),
        "post_last_click_to_end_ms": (last_ms - last_click_ms) if last_click_ms is not None else None,
    }
    return {
        "event_count": len(events),
        "first_cdp_ms": first_ms,
        "last_cdp_ms": last_ms,
        "runtime_evaluate_count": doc_eval_count,
        "content_wait_notes": content_wait_ext,
        "solver_notes": solver_events[:20],
        "phases": phases,
    }


def compute_tier_windows(tier_attempts: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """逐次実行された `tier_attempts` から累積の開始・終了時刻 (ms) を組み立てる。"""
    cursor = 0
    windows: list[dict[str, Any]] = []
    for item in tier_attempts:
        elapsed = int(item.get("elapsed_ms") or item.get("ms") or 0)
        windows.append(
            {
                "tier": item.get("tier"),
                "outcome": item.get("outcome") or item.get("kind"),
                "start_ms": cursor,
                "end_ms": cursor + elapsed,
                "elapsed_ms": elapsed,
                "deadline": item.get("deadline"),
            }
        )
        cursor += elapsed
    return windows


def run_once(
    binary: str,
    url: str,
    timeout: float,
    chrome_path: str | None,
    obscura_path: str | None,
    expected_text: str | None = None,
) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="rs-cold-diag-") as tmp:
        env = {
            "HOME": os.environ.get("HOME", ""),
            "PATH": "/usr/local/bin:/usr/bin:/bin",
            "LANG": "C.UTF-8",
            "TMPDIR": tmp,
            "RUSTSCRAPLING_TRACE_CDP_METHODS": "1",
        }
        if chrome_path:
            env["RUSTSCRAPLING_CHROME_PATH"] = chrome_path
        if obscura_path:
            env["RUSTSCRAPLING_OBSCURA_PATH"] = obscura_path
        cmd = [binary, "auto", url, "--direct", "--timeout", str(int(timeout))]
        t0 = time.perf_counter()
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout + 8)
        wall_ms = round((time.perf_counter() - t0) * 1000)

    events = parse_cdp_trace(proc.stderr)
    cdp = summarize_cdp_phases(events)
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {
            "url": url,
            "ok": False,
            "rc": proc.returncode,
            "wall_ms": wall_ms,
            "error": f"non-JSON stdout: {proc.stderr.strip()[-200:]}",
            "tiers": [],
            "cdp": cdp,
        }
    if "error" in payload:
        err = payload["error"]
        return {
            "url": url,
            "ok": False,
            "rc": proc.returncode,
            "wall_ms": wall_ms,
            "error": f"{err.get('kind')}: {err.get('message')}",
            "tiers": compute_tier_windows(err.get("attempts") or []),
            "cdp": cdp,
        }
    text = (payload.get("content") or {}).get("text") or ""
    expected_found = True if not expected_text else (expected_text.lower() in text.lower())
    tiers = compute_tier_windows(payload.get("tier_attempts") or [])
    http_ms = sum(t["elapsed_ms"] for t in tiers if t["tier"] == "http")
    browser_ms = sum(t["elapsed_ms"] for t in tiers if t["tier"] in ("browser", "headed"))
    cdp_span = cdp["phases"].get("cdp_span_ms")
    chrome_boot_est_ms = (browser_ms - cdp_span) if (browser_ms and cdp_span is not None and browser_ms >= cdp_span) else None
    return {
        "url": url,
        "ok": payload.get("status") == 200 and expected_found,
        "rc": proc.returncode,
        "status": payload.get("status"),
        "tier": payload.get("tier"),
        "text_chars": len(text.strip()),
        "expected_found": expected_found,
        "wall_ms": wall_ms,
        "http_ms": http_ms,
        "browser_ms": browser_ms,
        "chrome_boot_and_teardown_est_ms": chrome_boot_est_ms,
        "cli_overhead_est_ms": max(0, wall_ms - (http_ms + browser_ms)),
        "tiers": tiers,
        "cdp": cdp,
    }


def render_markdown(results: list[dict[str, Any]]) -> str:
    lines = [
        "# Cold 取得 ステージ別タイムライン診断（Issue #110）",
        "",
        "| # | URL | 結果 | 合計 (ms) | HTTP (ms) | Browser (ms) | CDP span (ms) | 起動/終了推定 (ms) | CLI前後推定 (ms) | Click→終了 (ms) | 本文 (chars) |",
        "|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for i, r in enumerate(results, 1):
        ph = (r.get("cdp") or {}).get("phases") or {}
        fmt = lambda v: "-" if v is None else f"{int(v):,}"
        lines.append(
            f"| {i} | `{r['url']}` | {'ok' if r.get('ok') else 'fail'} | {fmt(r.get('wall_ms'))} "
            f"| {fmt(r.get('http_ms'))} | {fmt(r.get('browser_ms'))} | {fmt(ph.get('cdp_span_ms'))} "
            f"| {fmt(r.get('chrome_boot_and_teardown_est_ms'))} | {fmt(r.get('cli_overhead_est_ms'))} "
            f"| {fmt(ph.get('post_last_click_to_end_ms'))} | {fmt(r.get('text_chars'))} |"
        )
    ok_walls = [r["wall_ms"] for r in results if r.get("ok")]
    if ok_walls:
        lines.extend(
            [
                "",
                f"- 成功: **{len(ok_walls)}/{len(results)}** / 合計中央値: **{statistics.median(ok_walls) / 1000:.2f} s**",
            ]
        )
    lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Issue #110: cold 取得の段別タイムライン診断")
    ap.add_argument("--url", default="https://nowsecure.nl/")
    ap.add_argument("--expected-text", default="nodriver")
    ap.add_argument("--iterations", type=int, default=1)
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--bin", dest="rs_bin", default=os.environ.get("RUSTSCRAPLING_BIN", ""))
    ap.add_argument("--chrome-path", default=os.environ.get("RUSTSCRAPLING_CHROME_PATH", ""))
    ap.add_argument("--obscura-path", default=os.environ.get("RUSTSCRAPLING_OBSCURA_PATH", ""))
    ap.add_argument("--json-out", type=Path)
    ap.add_argument("--md-out", type=Path)
    args = ap.parse_args(argv)
    if not args.rs_bin:
        ap.error("--bin または RUSTSCRAPLING_BIN の指定が必要です")
    results = [
        run_once(
            args.rs_bin,
            args.url,
            args.timeout,
            args.chrome_path or None,
            args.obscura_path or None,
            expected_text=args.expected_text or None,
        )
        for _ in range(args.iterations)
    ]
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    md = render_markdown(results)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")
    else:
        sys.stdout.write(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
