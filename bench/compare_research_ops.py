#!/usr/bin/env python3
"""Issue #96: 実運用テーマでの RustScrapling vs 本家 Scrapling v0.5 比較スクリプト.

稼働中の `research-stack` バイナリ／daemon には触れず、`RUSTSCRAPLING_BIN` で
指定したバイナリ（`auto --direct` および v0.1.3 AI-Native `--md` / `--outline --md`）と
`_workspace/bench-venv` 内の本家 `scrapling` v0.5（`Fetcher` / `StealthyFetcher`）を
同一 URL 集合で実行し、取得成否・所要時間・本文抽出の質（文字数・推定トークン数・
見出し数・重複行率・ノイズ兆候）を並べて JSONL・再現メタデータ（`.meta.json`）・
Markdown レポートに出力する。本文自体はファイルへ保存しない。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
FAIR_DIR = HERE / "fair"
sys.path.insert(0, str(FAIR_DIR))
from verdict import classify_error_text, decide  # noqa: E402

SCHEMA_META = "rustscrapling-research-ops/1"


@dataclass(frozen=True)
class ResearchTarget:
    id: str
    category: str
    label: str
    url: str
    expected_text: str
    min_text_chars: int = 200
    allowed_status: tuple[int, ...] = (200,)


RESEARCH_THEME = "Rust 非同期ランタイム・Web クローリング・ブラウザ自動化エコシステム調査"

DEFAULT_TARGETS: tuple[ResearchTarget, ...] = (
    ResearchTarget(
        id="R01",
        category="docs",
        label="The Rust Book (Ownership)",
        url="https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html",
        expected_text="Ownership",
        min_text_chars=1000,
    ),
    ResearchTarget(
        id="R02",
        category="docs",
        label="Tokio Tutorial",
        url="https://tokio.rs/tokio/tutorial/hello-tokio",
        expected_text="Tokio",
        min_text_chars=500,
    ),
    ResearchTarget(
        id="R03",
        category="docs",
        label="MDN HTTP 403",
        url="https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Status/403",
        expected_text="Forbidden",
        min_text_chars=400,
    ),
    ResearchTarget(
        id="R04",
        category="github",
        label="GitHub D4Vinci/Scrapling",
        url="https://github.com/D4Vinci/Scrapling",
        expected_text="Scrapling",
        min_text_chars=400,
    ),
    ResearchTarget(
        id="R05",
        category="github",
        label="GitHub RustScrapling Releases",
        url="https://github.com/iiinno/RustScrapling/releases",
        expected_text="v0.1.",
        min_text_chars=150,
    ),
    ResearchTarget(
        id="R06",
        category="jp_tech",
        label="Zenn Rust Topics",
        url="https://zenn.dev/topics/rust",
        expected_text="Rust",
        min_text_chars=300,
    ),
    ResearchTarget(
        id="R07",
        category="jp_tech",
        label="Qiita Rust Tag",
        url="https://qiita.com/tags/rust",
        expected_text="Rust",
        min_text_chars=300,
    ),
    ResearchTarget(
        id="R08",
        category="jp_tech",
        label="GIGAZINE Top",
        url="https://gigazine.net/",
        expected_text="GIGAZINE",
        min_text_chars=300,
    ),
    ResearchTarget(
        id="R09",
        category="community",
        label="Hacker News",
        url="https://news.ycombinator.com/",
        expected_text="Hacker News",
        min_text_chars=400,
    ),
    ResearchTarget(
        id="R10",
        category="community",
        label="Reddit r/rust",
        url="https://www.reddit.com/r/rust/",
        expected_text="rust",
        min_text_chars=300,
    ),
    ResearchTarget(
        id="R11",
        category="bot",
        label="ScrapingCourse CF Challenge",
        url="https://www.scrapingcourse.com/cloudflare-challenge",
        expected_text="You bypassed the Cloudflare challenge",
        min_text_chars=30,
    ),
    ResearchTarget(
        id="R12",
        category="bot",
        label="nowsecure.nl",
        url="https://nowsecure.nl/",
        expected_text="nodriver",
        min_text_chars=20,
    ),
)

DEFAULT_TOOLS = ("rustscrapling_auto", "scrapling_fetcher", "scrapling_stealthy")
AI_NATIVE_TOOLS = ("rustscrapling_auto_md", "rustscrapling_outline")
ALL_TOOLS = DEFAULT_TOOLS + AI_NATIVE_TOOLS

_NOISE_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("js_required", re.compile(r"enable javascript|javascript is required|javascript を有効", re.I)),
    ("cookie_banner", re.compile(r"accept all cookies|cookie settings|we use cookies", re.I)),
    ("login_prompt", re.compile(r"sign in to continue|log in to view|ログインしてください", re.I)),
    ("bot_check", re.compile(r"just a moment|verify you are human|attention required", re.I)),
)


def strip_query(url: str | None) -> str | None:
    if not url:
        return url
    return url.split("#", 1)[0].split("?", 1)[0]


def find_venv() -> Path:
    for base in (REPO, *REPO.parents):
        cand = base / "_workspace" / "bench-venv"
        if cand.is_dir():
            return cand
    return REPO / "_workspace" / "bench-venv"


def estimate_tokens(text_or_bytes: str | int) -> int:
    """LLM コンテキスト消費量の簡易推定（UTF-8 文字数/バイト数 ÷ 4 切り上げ）。"""
    n = text_or_bytes if isinstance(text_or_bytes, int) else len(text_or_bytes)
    if n <= 0:
        return 0
    return math.ceil(n / 4)


def assess_quality(
    text: str,
    markdown: str = "",
    *,
    payload_bytes: int | None = None,
) -> dict[str, Any]:
    """本文自体は残さず、質・ノイズ・推定トークン量の指標だけを計算する。"""
    stripped = text.strip()
    md_stripped = markdown.strip() if markdown else ""
    lines = [ln.strip() for ln in stripped.splitlines() if ln.strip()]
    unique_lines = len(set(lines))
    dup_ratio = round(1.0 - (unique_lines / len(lines)), 3) if lines else 0.0
    headings = len(re.findall(r"(?m)^#{1,6}\s+\S", md_stripped)) if md_stripped else 0
    noise_flags = [name for name, pat in _NOISE_PATTERNS if pat.search(stripped)]
    if payload_bytes is None:
        raw_basis = md_stripped if md_stripped else stripped
        payload_bytes = len(raw_basis.encode("utf-8"))
    est_tokens = estimate_tokens(md_stripped if md_stripped else stripped)
    return {
        "text_chars": len(stripped),
        "markdown_chars": len(md_stripped),
        "payload_bytes": payload_bytes,
        "est_tokens": est_tokens,
        "line_count": len(lines),
        "unique_lines": unique_lines,
        "dup_line_ratio": dup_ratio,
        "heading_count": headings,
        "noise_flags": noise_flags,
    }


def nearest_rank_p90(values: list[float]) -> float | None:
    if not values:
        return None
    s = sorted(values)
    idx = max(0, min(len(s) - 1, int((0.9 * len(s) + 0.9999999) - 1)))
    return s[idx]


def _sha256_file(path: Path) -> str | None:
    if not path.is_file():
        return None
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _probe_binary_version(binary: str) -> str | None:
    if not binary:
        return None
    try:
        proc = subprocess.run(
            [binary, "--version"],
            capture_output=True,
            text=True,
            timeout=5,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    out = (proc.stdout or proc.stderr or "").strip()
    return out.splitlines()[0] if out else None


def build_metadata(
    *,
    tools: list[str],
    targets: list[ResearchTarget],
    iterations: int,
    timeout_s: float,
    delay_s: float,
    git_sha: str = "",
    measured_at: str = "",
    rs_bin: str = "",
    note: str = "",
    max_chars: int | None = None,
) -> dict[str, Any]:
    """再現性確認用のメタデータサイドカー（.meta.json）を組み立てる。"""
    bin_path = Path(rs_bin) if rs_bin else None
    return {
        "schema": SCHEMA_META,
        "theme": RESEARCH_THEME,
        "measured_at": measured_at,
        "git_sha": git_sha,
        "research_stack_untouched": True,
        "tools": tools,
        "targets_count": len(targets),
        "target_ids": [t.id for t in targets],
        "iterations": iterations,
        "timeout_s": timeout_s,
        "inter_trial_delay_s": delay_s,
        "max_chars": max_chars,
        "rustscrapling": {
            "bin": rs_bin or None,
            "version": _probe_binary_version(rs_bin) if rs_bin else None,
            "sha256": _sha256_file(bin_path) if bin_path else None,
        },
        "python": platform.python_version(),
        "os": platform.platform(),
        "cpu_count": os.cpu_count(),
        "note": note,
    }


def _rs_env(tmp: str, chrome_path: str | None, obscura_path: str | None) -> dict[str, str]:
    env = {
        "HOME": os.environ.get("HOME", ""),
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "LANG": "C.UTF-8",
        "TMPDIR": tmp,
    }
    if chrome_path:
        env["RUSTSCRAPLING_CHROME_PATH"] = chrome_path
    if obscura_path:
        env["RUSTSCRAPLING_OBSCURA_PATH"] = obscura_path
    return env


def run_rustscrapling(
    target: ResearchTarget,
    binary: str,
    timeout: float,
    chrome_path: str | None,
    obscura_path: str | None,
) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="rs-ops-") as tmp:
        env = _rs_env(tmp, chrome_path, obscura_path)
        cmd = [binary, "auto", target.url, "--direct", "--timeout", str(int(timeout))]
        t0 = time.perf_counter()
        try:
            proc = subprocess.run(
                cmd, env=env, capture_output=True, text=True, timeout=timeout + 5
            )
        except subprocess.TimeoutExpired:
            elapsed = time.perf_counter() - t0
            return _build_row(
                target,
                "rustscrapling_auto",
                elapsed,
                adapter_result=None,
                timed_out=True,
                markdown="",
                tier_attempts=[],
            )
        elapsed = time.perf_counter() - t0
        raw_stdout = proc.stdout or ""
        raw_json = raw_stdout.strip() or proc.stderr.strip()
        payload_bytes = len(raw_stdout.encode("utf-8"))
        try:
            payload = json.loads(raw_json)
        except json.JSONDecodeError:
            msg = f"non-JSON rc={proc.returncode}: {proc.stderr.strip()[-200:]}"
            return _build_row(
                target,
                "rustscrapling_auto",
                elapsed,
                adapter_result={"error": {"kind": classify_error_text(msg), "message": msg}},
                timed_out=False,
                markdown="",
                tier_attempts=[],
                payload_bytes=payload_bytes,
            )
        if "error" in payload:
            err = payload["error"]
            msg = f"{err.get('kind')}: {err.get('message')}"
            kind = "timeout" if "timeout" in str(err.get("kind")) else classify_error_text(msg)
            return _build_row(
                target,
                "rustscrapling_auto",
                elapsed,
                adapter_result={"error": {"kind": kind, "message": msg[:300]}},
                timed_out=(kind == "timeout"),
                markdown="",
                tier_attempts=err.get("attempts") or [],
                payload_bytes=payload_bytes,
            )
        content = payload.get("content") or {}
        metadata = payload.get("metadata") or {}
        text = content.get("text") or ""
        markdown = content.get("markdown") or ""
        title = payload.get("title") or metadata.get("title") or content.get("title") or ""
        return _build_row(
            target,
            "rustscrapling_auto",
            elapsed,
            adapter_result={
                "status": payload.get("status"),
                "final_url": strip_query(payload.get("url")),
                "text": text,
                "title": title,
                "tier": payload.get("tier"),
            },
            timed_out=False,
            markdown=markdown,
            tier_attempts=payload.get("tier_attempts") or [],
            payload_bytes=payload_bytes,
        )


def run_rustscrapling_ai_mode(
    target: ResearchTarget,
    tool: str,
    binary: str,
    timeout: float,
    chrome_path: str | None,
    obscura_path: str | None,
    max_chars: int | None = None,
) -> dict[str, Any]:
    """v0.1.3 AI-Native CLI モード（--md / --outline --md）のペイロード・トークン計測。"""
    with tempfile.TemporaryDirectory(prefix="rs-ops-ai-") as tmp:
        env = _rs_env(tmp, chrome_path, obscura_path)
        cmd = [binary, "auto", target.url, "--direct", "--timeout", str(int(timeout))]
        if tool == "rustscrapling_auto_md":
            cmd.append("--md")
            if max_chars is not None and max_chars > 0:
                cmd.extend(["--max-chars", str(max_chars)])
        elif tool == "rustscrapling_outline":
            cmd.extend(["--outline", "--md"])
        else:
            raise ValueError(f"unsupported AI-native mode: {tool}")

        t0 = time.perf_counter()
        try:
            proc = subprocess.run(
                cmd, env=env, capture_output=True, text=True, timeout=timeout + 5
            )
        except subprocess.TimeoutExpired:
            elapsed = time.perf_counter() - t0
            return _build_row(
                target,
                tool,
                elapsed,
                adapter_result=None,
                timed_out=True,
                markdown="",
                tier_attempts=[],
            )
        elapsed = time.perf_counter() - t0
        raw_stdout = proc.stdout or ""
        payload_bytes = len(raw_stdout.encode("utf-8"))
        if proc.returncode != 0:
            err_src = proc.stderr.strip() or raw_stdout.strip()
            msg = f"rc={proc.returncode}: {err_src[-200:]}"
            kind = classify_error_text(msg)
            return _build_row(
                target,
                tool,
                elapsed,
                adapter_result={"error": {"kind": kind, "message": msg[:300]}},
                timed_out=(kind == "timeout"),
                markdown="",
                tier_attempts=[],
                payload_bytes=payload_bytes,
            )

        if tool == "rustscrapling_outline":
            # outline は意図的にコンパクトな見出し一覧を返すため、本文下限を緩めて成否評価する。
            # expected_text は維持して、HTTP 403 解説ページの見出し ("403 Forbidden") 等が
            # verdict.decide の BLOCK_MARKERS に誤判定されないようにする。
            outline_target = ResearchTarget(
                id=target.id,
                category=target.category,
                label=target.label,
                url=target.url,
                expected_text=target.expected_text,
                min_text_chars=10,
                allowed_status=target.allowed_status,
            )
            row = _build_row(
                outline_target,
                tool,
                elapsed,
                adapter_result={
                    "status": 200,
                    "final_url": strip_query(target.url),
                    "text": raw_stdout,
                    "tier": "auto-outline",
                },
                timed_out=False,
                markdown=raw_stdout,
                tier_attempts=[],
                payload_bytes=payload_bytes,
            )
            # 見出し一覧に expected_text が含まれないページでも、非空・ブロック兆候なしなら ok
            if row["verdict"] == "empty" and row["text_chars"] >= 10:
                row["verdict"] = "ok"
            return row

        return _build_row(
            target,
            tool,
            elapsed,
            adapter_result={
                "status": 200,
                "final_url": strip_query(target.url),
                "text": raw_stdout,
                "tier": "auto-md",
            },
            timed_out=False,
            markdown=raw_stdout,
            tier_attempts=[],
            payload_bytes=payload_bytes,
        )


def run_fair_adapter(
    target: ResearchTarget,
    tool: str,
    venv: Path,
    timeout: float,
) -> dict[str, Any]:
    script_map = {
        "scrapling_fetcher": FAIR_DIR / "adapters" / "scrapling_fetcher.py",
        "scrapling_stealthy": FAIR_DIR / "adapters" / "scrapling_stealthy.py",
    }
    script = script_map[tool]
    py = venv / "bin" / "python"
    with tempfile.TemporaryDirectory(prefix="rs-ops-up-") as tmp:
        env = {
            "HOME": os.environ.get("HOME", ""),
            "PATH": f"{venv / 'bin'}:/usr/local/bin:/usr/bin:/bin",
            "LANG": "C.UTF-8",
            "TMPDIR": tmp,
            "PLAYWRIGHT_BROWSERS_PATH": str(venv / "browsers"),
            "XDG_CACHE_HOME": str(venv / "cache"),
        }
        cmd = [str(py), str(script), "--url", target.url, "--timeout", str(timeout)]
        t0 = time.perf_counter()
        try:
            proc = subprocess.run(
                cmd, env=env, capture_output=True, text=True, timeout=timeout + 8
            )
        except subprocess.TimeoutExpired:
            elapsed = time.perf_counter() - t0
            return _build_row(
                target,
                tool,
                elapsed,
                adapter_result=None,
                timed_out=True,
                markdown="",
                tier_attempts=[],
            )
        elapsed = time.perf_counter() - t0
        lines = [ln for ln in proc.stdout.splitlines() if ln.strip()]
        if not lines:
            msg = f"empty stdout rc={proc.returncode}: {proc.stderr.strip()[-200:]}"
            return _build_row(
                target,
                tool,
                elapsed,
                adapter_result={"error": {"kind": classify_error_text(msg), "message": msg}},
                timed_out=False,
                markdown="",
                tier_attempts=[],
            )
        try:
            res = json.loads(lines[-1])
        except json.JSONDecodeError:
            msg = f"non-JSON rc={proc.returncode}: {lines[-1][:200]}"
            return _build_row(
                target,
                tool,
                elapsed,
                adapter_result={"error": {"kind": classify_error_text(msg), "message": msg}},
                timed_out=False,
                markdown="",
                tier_attempts=[],
            )
        return _build_row(
            target,
            tool,
            elapsed,
            adapter_result=res,
            timed_out=False,
            markdown="",
            tier_attempts=[],
        )


def _build_row(
    target: ResearchTarget,
    tool: str,
    elapsed_s: float,
    adapter_result: dict[str, Any] | None,
    timed_out: bool,
    markdown: str,
    tier_attempts: list[dict[str, Any]],
    *,
    payload_bytes: int | None = None,
) -> dict[str, Any]:
    url_spec = {
        "expected_text": target.expected_text,
        "min_text_chars": target.min_text_chars,
        "allowed_status": list(target.allowed_status),
    }
    text = (adapter_result or {}).get("text") or ""
    title = (adapter_result or {}).get("title") or ""
    status = (adapter_result or {}).get("status")
    err = (adapter_result or {}).get("error")
    verdict_info = decide(url_spec, adapter_result, harness_timeout=timed_out)
    quality = assess_quality(text, markdown=markdown, payload_bytes=payload_bytes)
    title_expected_found = bool(target.expected_text) and target.expected_text.lower() in title.lower()
    return {
        "id": target.id,
        "category": target.category,
        "label": target.label,
        "url": target.url,
        "tool": tool,
        "verdict": verdict_info["verdict"],
        "error_route": verdict_info["error_route"],
        "error_kind": err.get("kind") if isinstance(err, dict) else None,
        "error_message": (err.get("message") or "")[:200] if isinstance(err, dict) else None,
        "http_status": status,
        "final_url": strip_query((adapter_result or {}).get("final_url")),
        "tier": (adapter_result or {}).get("tier"),
        "expected_found": verdict_info["expected_found"],
        "title_expected_found": title_expected_found,
        "min_text_chars": target.min_text_chars,
        "elapsed_s": round(elapsed_s, 3),
        "tier_attempts": tier_attempts,
        **quality,
    }


def _row_est_tokens(row: dict[str, Any]) -> int:
    if "est_tokens" in row and isinstance(row["est_tokens"], (int, float)):
        return int(row["est_tokens"])
    basis = row.get("markdown_chars") or row.get("text_chars") or 0
    return estimate_tokens(int(basis))


def summarize_rows(rows: list[dict[str, Any]], tools: list[str] | None = None) -> dict[str, Any]:
    if tools is None:
        seen: list[str] = []
        for r in rows:
            if r["tool"] not in seen:
                seen.append(r["tool"])
        tools = seen
    per_tool: dict[str, dict[str, Any]] = {}
    for tool in tools:
        trows = [r for r in rows if r["tool"] == tool and not r.get("error_route")]
        ok_rows = [r for r in trows if r["verdict"] == "ok"]
        ok_times = [r["elapsed_s"] for r in ok_rows]
        chars = [r["text_chars"] for r in ok_rows]
        tokens = [_row_est_tokens(r) for r in ok_rows]
        dups = [r["dup_line_ratio"] for r in ok_rows if "dup_line_ratio" in r]
        noise_rows = [r for r in ok_rows if r.get("noise_flags")]
        verdicts: dict[str, int] = {}
        for r in trows:
            verdicts[r["verdict"]] = verdicts.get(r["verdict"], 0) + 1
        per_tool[tool] = {
            "n": len(trows),
            "ok": len(ok_rows),
            "route_errors": sum(1 for r in rows if r["tool"] == tool and r.get("error_route")),
            "verdicts": verdicts,
            "p50_s": round(statistics.median(ok_times), 2) if ok_times else None,
            "p90_s": round(nearest_rank_p90(ok_times), 2) if ok_times else None,
            "median_chars": int(statistics.median(chars)) if chars else 0,
            "median_est_tokens": int(statistics.median(tokens)) if tokens else 0,
            "median_dup_ratio": round(statistics.median(dups), 3) if dups else None,
            "noise_ok_count": len(noise_rows),
        }
    return {"tools": tools, "per_tool": per_tool}


def render_markdown(
    rows: list[dict[str, Any]],
    *,
    theme: str = RESEARCH_THEME,
    git_sha: str = "",
    measured_at: str = "",
    note: str = "",
    tools: list[str] | None = None,
) -> str:
    summary = summarize_rows(rows, tools=tools)
    tool_list: list[str] = summary["tools"]
    lines: list[str] = [
        "# 実運用テーマ比較レポート（Issue #96）",
        "",
        f"- **調査テーマ**: {theme}",
    ]
    if measured_at:
        lines.append(f"- **計測日時**: `{measured_at}`")
    if git_sha:
        lines.append(f"- **RustScrapling SHA**: `{git_sha}`")
    if note:
        lines.append(f"- **条件メモ**: {note}")
    lines.extend(
        [
            "",
            "## ツール別サマリ",
            "",
            "| ツール | 成功 (ok/n) | 経路失敗 | 成功 p50 / p90 (s) | 本文中央値 (chars) | 推定トークン中央値 | ノイズ兆候 (ok内) | 非ok内訳 |",
            "|---|---:|---:|---|---:|---:|---:|---|",
        ]
    )
    for tool in tool_list:
        s = summary["per_tool"][tool]
        p50 = f"{s['p50_s']:.2f}" if s["p50_s"] is not None else "-"
        p90 = f"{s['p90_s']:.2f}" if s["p90_s"] is not None else "-"
        pct = f" ({100.0 * s['ok'] / s['n']:.1f}%)" if s["n"] else ""
        non_ok = ", ".join(f"{k}={v}" for k, v in sorted(s["verdicts"].items()) if k != "ok") or "-"
        lines.append(
            f"| `{tool}` | {s['ok']}/{s['n']}{pct} | {s['route_errors']} | {p50} / {p90} | "
            f"{s['median_chars']:,} | {s['median_est_tokens']:,} | {s['noise_ok_count']} | {non_ok} |"
        )

    lines.extend(
        [
            "",
            "## URL 別結果（最終試行）",
            "",
            "| ID | 分類 | 対象 | "
            + " | ".join(f"`{t}`" for t in tool_list)
            + " |",
            "|---|---|---|" + "|".join(["---"] * len(tool_list)) + "|",
        ]
    )
    by_id: dict[str, dict[str, Any]] = {}
    order: list[str] = []
    for r in rows:
        tid = r["id"]
        if tid not in by_id:
            by_id[tid] = {"meta": r, "tools": {}}
            order.append(tid)
        by_id[tid]["tools"][r["tool"]] = r

    for tid in order:
        meta = by_id[tid]["meta"]
        cells = []
        for t in tool_list:
            r = by_id[tid]["tools"].get(t)
            if not r:
                cells.append("-")
                continue
            tier = f" ({r['tier']})" if r.get("tier") else ""
            noise = f" [{','.join(r['noise_flags'])}]" if r.get("noise_flags") else ""
            hd = f" h={r['heading_count']}" if r.get("heading_count") else ""
            cells.append(f"{r['verdict']} {r['elapsed_s']:.2f}s / {r['text_chars']:,}c{hd}{tier}{noise}")
        lines.append(f"| {tid} | {meta['category']} | {meta['label']} | " + " | ".join(cells) + " |")

    # 改善点候補（自動抽出: RustScrapling 側の非 ok、遅延 >=10s、またはノイズ兆候）
    findings: list[str] = []
    for tid in order:
        rs = by_id[tid]["tools"].get("rustscrapling_auto")
        if not rs:
            continue
        if rs["verdict"] != "ok":
            err = f" — `{rs['error_message']}`" if rs.get("error_message") else ""
            header_note = ""
            if (
                rs["verdict"] == "empty"
                and rs.get("title_expected_found")
                and rs.get("text_chars", 0) >= rs.get("min_text_chars", 0)
            ):
                header_note = "（本文取得成功・`<header>` 除去により `expected_text` は title のみに存在）"
            findings.append(
                f"- **{tid} ({rs['label']})**: `rustscrapling_auto` が `{rs['verdict']}`"
                f"（{rs['elapsed_s']:.2f}s, status={rs.get('http_status')}, tier={rs.get('tier')}）{header_note}{err}"
            )
        elif rs["elapsed_s"] >= 10.0:
            findings.append(
                f"- **{tid} ({rs['label']})**: 成功したが遅延あり（{rs['elapsed_s']:.2f}s, tier={rs.get('tier')}）"
            )
        elif rs.get("noise_flags"):
            findings.append(
                f"- **{tid} ({rs['label']})**: 本文にノイズ兆候あり（`{', '.join(rs['noise_flags'])}`）"
            )
    lines.extend(["", "## 検出された課題・観察点（自動抽出）", ""])
    if findings:
        lines.extend(findings)
    else:
        lines.append("- RustScrapling 側で非 `ok`・10 秒超遅延・ノイズ兆候は検出されませんでした。")
    lines.append("")
    return "\n".join(lines)


def render_comparison_markdown(
    baseline_rows: list[dict[str, Any]],
    candidate_rows: list[dict[str, Any]],
    *,
    baseline_label: str = "baseline",
    candidate_label: str = "candidate",
) -> str:
    """2 つの JSONL 実行結果（例: v0.1.2 vs v0.1.3）の差分比較レポートを生成する。"""
    base_sum = summarize_rows(baseline_rows)
    cand_sum = summarize_rows(candidate_rows)
    tools: list[str] = []
    for t in base_sum["tools"] + cand_sum["tools"]:
        if t not in tools:
            tools.append(t)

    lines: list[str] = [
        f"# 実運用テーマ差分比較（`{baseline_label}` → `{candidate_label}`）",
        "",
        "## ツール別サマリ差分",
        "",
        f"| ツール | {baseline_label} ok/n | {candidate_label} ok/n | p50 (s) 変化 | p90 (s) 変化 | 推定トークン中央値 変化 |",
        "|---|---:|---:|---|---|---|",
    ]
    for t in tools:
        bs = base_sum["per_tool"].get(t)
        cs = cand_sum["per_tool"].get(t)
        b_ok = f"{bs['ok']}/{bs['n']}" if bs else "-"
        c_ok = f"{cs['ok']}/{cs['n']}" if cs else "-"

        def _fmt_delta(bv: float | None, cv: float | None, unit: str = "") -> str:
            if bv is None and cv is None:
                return "-"
            if bv is None:
                return f"- → {cv}{unit}"
            if cv is None:
                return f"{bv}{unit} → -"
            diff = cv - bv
            sign = "+" if diff > 0 else ""
            if isinstance(bv, float) or isinstance(cv, float):
                return f"{bv:.2f} → {cv:.2f} ({sign}{diff:.2f}{unit})"
            return f"{bv:,} → {cv:,} ({sign}{diff:,}{unit})"

        p50_str = _fmt_delta(bs["p50_s"] if bs else None, cs["p50_s"] if cs else None, "s")
        p90_str = _fmt_delta(bs["p90_s"] if bs else None, cs["p90_s"] if cs else None, "s")
        tok_str = _fmt_delta(
            bs["median_est_tokens"] if bs else None,
            cs["median_est_tokens"] if cs else None,
        )
        lines.append(f"| `{t}` | {b_ok} | {c_ok} | {p50_str} | {p90_str} | {tok_str} |")

    # URL 別の判定変化（rustscrapling_auto を中心に抽出）
    base_rs = {r["id"]: r for r in baseline_rows if r["tool"] == "rustscrapling_auto"}
    cand_rs = {r["id"]: r for r in candidate_rows if r["tool"] == "rustscrapling_auto"}
    all_ids: list[str] = []
    for tid in list(base_rs.keys()) + list(cand_rs.keys()):
        if tid not in all_ids:
            all_ids.append(tid)

    transitions: list[str] = []
    for tid in all_ids:
        br = base_rs.get(tid)
        cr = cand_rs.get(tid)
        if not br or not cr:
            continue
        if br["verdict"] != cr["verdict"] or abs(cr["elapsed_s"] - br["elapsed_s"]) >= 2.0:
            transitions.append(
                f"- **{tid} ({cr['label']})**: `{br['verdict']}` ({br['elapsed_s']:.2f}s) → "
                f"`{cr['verdict']}` ({cr['elapsed_s']:.2f}s)"
            )
    lines.extend(["", "## `rustscrapling_auto` 主な変化（判定変更または ±2.0s 以上）", ""])
    if transitions:
        lines.extend(transitions)
    else:
        lines.append("- 判定変更および ±2.0 秒以上の遅延変動はありませんでした。")
    lines.append("")
    return "\n".join(lines)


def _load_jsonl(path: Path) -> list[dict[str, Any]]:
    return [json.loads(ln) for ln in path.read_text(encoding="utf-8").splitlines() if ln.strip()]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Issue #96: 実運用テーマでの本家 Scrapling v0.5 比較")
    ap.add_argument("--ids", help="カンマ区切りの対象 ID（例: R01,R04,R11）")
    ap.add_argument("--tools", default=",".join(DEFAULT_TOOLS), help="カンマ区切りのツール名")
    ap.add_argument(
        "--with-ai-native",
        action="store_true",
        help="v0.1.3 AI-Native モード（rustscrapling_auto_md, rustscrapling_outline）をツール一覧に追加",
    )
    ap.add_argument("--max-chars", type=int, default=None, help="rustscrapling_auto_md 用の --max-chars 上限")
    ap.add_argument("--timeout", type=float, default=28.0, help="1 試行のタイムアウト秒")
    ap.add_argument("--delay", type=float, default=0.5, help="試行間の待機秒")
    ap.add_argument("--iterations", type=int, default=1, help="各 URL の反復回数")
    ap.add_argument("--bin", dest="rs_bin", default=os.environ.get("RUSTSCRAPLING_BIN", ""))
    ap.add_argument("--chrome-path", default=os.environ.get("RUSTSCRAPLING_CHROME_PATH", ""))
    ap.add_argument("--obscura-path", default=os.environ.get("RUSTSCRAPLING_OBSCURA_PATH", ""))
    ap.add_argument("--venv", type=Path, default=find_venv())
    ap.add_argument("--jsonl-out", type=Path)
    ap.add_argument("--md-out", type=Path)
    ap.add_argument("--meta-out", type=Path, help="再現性メタデータ（.meta.json）の出力先")
    ap.add_argument("--note", default="")
    ap.add_argument("--git-sha", default="")
    ap.add_argument("--render-only", type=Path, help="既存 JSONL から Markdown のみ再生成")
    ap.add_argument(
        "--compare-jsonl",
        nargs=2,
        metavar=("BASELINE", "CANDIDATE"),
        type=Path,
        help="2 つの JSONL を比較して差分 Markdown を出力",
    )
    ap.add_argument("--dry-run", action="store_true", help="対象 URL とツール一覧だけ表示")
    args = ap.parse_args(argv)

    tools = [t.strip() for t in args.tools.split(",") if t.strip()]
    if args.with_ai_native:
        for ai_tool in AI_NATIVE_TOOLS:
            if ai_tool not in tools:
                tools.append(ai_tool)

    if args.compare_jsonl:
        base_path, cand_path = args.compare_jsonl
        md = render_comparison_markdown(
            _load_jsonl(base_path),
            _load_jsonl(cand_path),
            baseline_label=base_path.stem,
            candidate_label=cand_path.stem,
        )
        if args.md_out:
            args.md_out.parent.mkdir(parents=True, exist_ok=True)
            args.md_out.write_text(md, encoding="utf-8")
        else:
            sys.stdout.write(md)
        return 0

    if args.render_only:
        rows = _load_jsonl(args.render_only)
        md = render_markdown(rows, git_sha=args.git_sha, note=args.note)
        if args.md_out:
            args.md_out.parent.mkdir(parents=True, exist_ok=True)
            args.md_out.write_text(md, encoding="utf-8")
        else:
            sys.stdout.write(md)
        return 0

    targets = list(DEFAULT_TARGETS)
    if args.ids:
        want = {x.strip().upper() for x in args.ids.split(",") if x.strip()}
        targets = [t for t in targets if t.id in want]
    if args.dry_run:
        print(f"Theme: {RESEARCH_THEME}")
        print(f"Tools ({len(tools)}): {', '.join(tools)}")
        print(f"Targets ({len(targets)}) x {args.iterations} = {len(targets) * len(tools) * args.iterations} trials")
        for t in targets:
            print(f"  {t.id} [{t.category}] {t.label}: {t.url}")
        return 0

    rs_tools_needed = any(t in ("rustscrapling_auto", *AI_NATIVE_TOOLS) for t in tools)
    if rs_tools_needed and not args.rs_bin:
        ap.error("--bin または RUSTSCRAPLING_BIN の指定が必要です（稼働中 research-stack は既定参照しません）")

    measured_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    rows: list[dict[str, Any]] = []
    for it in range(args.iterations):
        for idx, target in enumerate(targets):
            rotated = tools[(idx + it) % len(tools) :] + tools[: (idx + it) % len(tools)]
            for tool in rotated:
                if tool == "rustscrapling_auto":
                    row = run_rustscrapling(
                        target,
                        args.rs_bin,
                        args.timeout,
                        args.chrome_path or None,
                        args.obscura_path or None,
                    )
                elif tool in AI_NATIVE_TOOLS:
                    row = run_rustscrapling_ai_mode(
                        target,
                        tool,
                        args.rs_bin,
                        args.timeout,
                        args.chrome_path or None,
                        args.obscura_path or None,
                        max_chars=args.max_chars,
                    )
                elif tool in ("scrapling_fetcher", "scrapling_stealthy"):
                    row = run_fair_adapter(target, tool, args.venv, args.timeout)
                else:
                    raise SystemExit(f"unknown tool: {tool}")
                row["iteration"] = it + 1
                rows.append(row)
                print(
                    f"[{it+1}/{args.iterations}] {target.id} {tool:22s} -> {row['verdict']:8s} "
                    f"{row['elapsed_s']:5.2f}s chars={row['text_chars']} tok~{row['est_tokens']} tier={row.get('tier')}",
                    flush=True,
                )
                if args.delay > 0:
                    time.sleep(args.delay)

    if args.jsonl_out:
        args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
        with args.jsonl_out.open("w", encoding="utf-8") as fh:
            for r in rows:
                fh.write(json.dumps(r, ensure_ascii=False) + "\n")

    if args.meta_out:
        args.meta_out.parent.mkdir(parents=True, exist_ok=True)
        meta = build_metadata(
            tools=tools,
            targets=targets,
            iterations=args.iterations,
            timeout_s=args.timeout,
            delay_s=args.delay,
            git_sha=args.git_sha,
            measured_at=measured_at,
            rs_bin=args.rs_bin,
            note=args.note,
            max_chars=args.max_chars,
        )
        args.meta_out.write_text(json.dumps(meta, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    md = render_markdown(
        rows,
        git_sha=args.git_sha,
        measured_at=measured_at,
        note=args.note,
        tools=tools,
    )
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")
    else:
        sys.stdout.write("\n" + md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
