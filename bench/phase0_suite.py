#!/usr/bin/env python3
"""Phase 0 reproducible benchmark suite for RustScrapling.

Compares RustScrapling (current main), optional pre-PR#9 binary, and upstream
Python Scrapling under identical local server conditions.
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import http.server
import json
import os
import pathlib
import platform
import re
import sys
import socketserver
import statistics
import subprocess
import tempfile
import threading
import time
import unicodedata
from html.parser import HTMLParser
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "fixtures" / "extraction"
RESULTS_DIR = ROOT / "bench" / "results"

CJK = re.compile(r"[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]+")
WORD = re.compile(r"[a-z0-9]+")

CATEGORY_MAP = {
    "article": ["article_en.html"],
    "ec": ["product.html", "listing.html"],
    "forum": ["forum.html"],
    "docs": ["techdoc_code.html"],
    "japanese": ["article_ja.html"],
}

SYNTHETIC_JA_F1_FIXTURES = {
    "japanese_ec": (
        "<html><head><title>高性能ワイヤレスイヤホン - ECストア</title></head><body>"
        "<nav>ホーム カート ログイン ヘルプ</nav>"
        "<main data-gold='1'><h1>ノイズキャンセリングイヤホン Pro X</h1>"
        "<p>価格: 24,800円（税込） 在庫あり・翌日配送対応。</p>"
        "<p>最大36時間連続再生、マルチポイント接続、防水IPX5対応の最新モデルです。</p></main>"
        "<footer>利用規約 プライバシーポリシー</footer></body></html>"
    ),
    "japanese_forum": (
        "<html><head><title>Rust非同期処理の質問スレッド</title></head><body>"
        "<header>掲示板トップ ランキング</header>"
        "<article data-gold='1'><h1>Tokioでの同時実行数制限について</h1>"
        "<p>Semaphoreを使うとホストごとの同時リクエスト数を安全に制限できます。</p>"
        "<p>タイムアウトとサーキットブレーカーを組み合わせると過負荷を防げます。</p></article>"
        "<aside>広告バナー</aside></body></html>"
    ),
}


def tokenize(text: str) -> list[str]:
    norm = unicodedata.normalize("NFKC", text).lower()
    tokens: list[str] = []
    for m in WORD.finditer(norm):
        w = m.group(0)
        if len(w) >= 3:
            tokens.append(w)
    for m in CJK.finditer(norm):
        run = m.group(0)
        if len(run) == 1:
            tokens.append(run)
        else:
            for i in range(len(run) - 1):
                tokens.append(run[i : i + 2])
    return tokens


def token_f1(gold: list[str], pred: list[str]) -> float:
    if not gold or not pred:
        return 0.0
    g_counts: dict[str, int] = {}
    for t in gold:
        g_counts[t] = g_counts.get(t, 0) + 1
    p_counts: dict[str, int] = {}
    for t in pred:
        p_counts[t] = p_counts.get(t, 0) + 1
    overlap = sum(min(g_counts[t], p_counts.get(t, 0)) for t in g_counts)
    if overlap == 0:
        return 0.0
    prec = overlap / len(pred)
    rec = overlap / len(gold)
    return 2.0 * prec * rec / (prec + rec)


def extract_gold_text(html: str) -> str:
    class GoldParser(HTMLParser):
        def __init__(self) -> None:
            super().__init__()
            self.depth = 0
            self.parts: list[str] = []

        def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
            if self.depth > 0 or dict(attrs).get("data-gold") == "1":
                self.depth += 1

        def handle_endtag(self, tag: str) -> None:
            if self.depth > 0:
                self.depth -= 1

        def handle_data(self, data: str) -> None:
            if self.depth > 0:
                self.parts.append(data)

    p = GoldParser()
    p.feed(html)
    return " ".join(p.parts)


def run_with_rusage(cmd: list[str], env: dict[str, str] | None = None, timeout_s: float = 15.0) -> dict[str, Any]:
    t0 = time.perf_counter()
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        proc = subprocess.Popen(cmd, stdout=out_f, stderr=err_f, env=env)
        timed_out = False
        deadline = t0 + timeout_s
        status = 0
        rusage = None
        while True:
            pid, st, ru = os.wait4(proc.pid, os.WNOHANG)
            if pid == proc.pid:
                status = st
                rusage = ru
                break
            if time.perf_counter() > deadline:
                proc.kill()
                _, status, rusage = os.wait4(proc.pid, 0)
                timed_out = True
                break
            time.sleep(0.0005)
        out_f.seek(0)
        err_f.seek(0)
        stdout_b = out_f.read()
        stderr_b = err_f.read()
        returncode = -1 if timed_out else os.waitstatus_to_exitcode(status)
        cpu_ms = ((rusage.ru_utime + rusage.ru_stime) * 1000.0) if rusage else 0.0
        peak_rss_mib = (rusage.ru_maxrss / 1024.0) if rusage else 0.0
    wall_ms = (time.perf_counter() - t0) * 1000.0
    return {
        "returncode": returncode,
        "stdout": stdout_b.decode("utf-8", errors="replace"),
        "stderr": stderr_b.decode("utf-8", errors="replace"),
        "wall_ms": wall_ms,
        "cpu_ms": cpu_ms,
        "peak_rss_mib": peak_rss_mib,
        "timed_out": timed_out,
    }


def make_targets() -> list[dict[str, Any]]:
    filler = " ".join(f"benchmark{i % 50}" for i in range(120))
    return [
        {
            "id": "article_en",
            "category": "article",
            "path": "/article",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_ARTICLE_ALPHA",
            "html": f"<html><head><title>Article</title></head><body><nav>Menu</nav><article><h1>News</h1><p>MARKER_ARTICLE_ALPHA {filler}</p></article></body></html>",
        },
        {
            "id": "ec_product",
            "category": "ec",
            "path": "/ec",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_EC_PRICE_1999",
            "html": f"<html><head><title>Store</title></head><body><main><h1>Widget Pro</h1><span class='price'>$19.99</span><p>MARKER_EC_PRICE_1999 {filler}</p></main></body></html>",
        },
        {
            "id": "forum_thread",
            "category": "forum",
            "path": "/forum",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_FORUM_REPLY_42",
            "html": f"<html><head><title>Forum</title></head><body><main><div class='post'><p>MARKER_FORUM_REPLY_42 {filler}</p></div></main></body></html>",
        },
        {
            "id": "docs_api",
            "category": "docs",
            "path": "/docs",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_DOCS_SDK_V2",
            "html": f"<html><head><title>Docs</title></head><body><article><h1>API Reference</h1><p>MARKER_DOCS_SDK_V2 {filler}</p></article></body></html>",
        },
        {
            "id": "japanese_portal",
            "category": "japanese_portal",
            "path": "/ja-portal",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_JA_PORTAL_2026",
            "html": f"<html><head><title>日本語ニュースポータル</title></head><body><article><h1>速報ニュース</h1><p>MARKER_JA_PORTAL_2026 日本語ポータル記事の本文抽出ベンチマークです。{filler}</p></article></body></html>",
        },
        {
            "id": "japanese_ec",
            "category": "japanese_ec",
            "path": "/ja-ec",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_JA_EC_24800",
            "html": f"<html><head><title>EC商品詳細</title></head><body><main><h1>ワイヤレスイヤホン Pro</h1><p>MARKER_JA_EC_24800 価格24,800円・在庫あり・翌日配送。{filler}</p></main></body></html>",
        },
        {
            "id": "japanese_forum",
            "category": "japanese_forum",
            "path": "/ja-forum",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_JA_FORUM_TOKIO",
            "html": f"<html><head><title>技術フォーラム</title></head><body><article><h1>Rust非同期スレッド</h1><p>MARKER_JA_FORUM_TOKIO Semaphoreで同時実行数を制御します。{filler}</p></article></body></html>",
        },
        {
            "id": "blocked_403",
            "category": "edge_block",
            "path": "/blocked",
            "status": 403,
            "delay": 0.0,
            "marker": "MARKER_NEVER_SEEN",
            "html": "<html><body><h1>403 Forbidden</h1><p>Access denied by WAF</p></body></html>",
        },
        {
            "id": "challenge_cf",
            "category": "edge_challenge",
            "path": "/challenge",
            "status": 403,
            "delay": 0.0,
            "marker": "MARKER_NEVER_SEEN",
            "html": "<html><head><title>Just a moment...</title></head><body><div id='cf-challenge-running'>Checking your browser before accessing</div></body></html>",
        },
        {
            "id": "empty_shell",
            "category": "edge_empty",
            "path": "/empty",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_SPA_CONTENT",
            "html": "<html><head><title>App</title></head><body><div id='root'></div><script>window.__BOOT=1;</script></body></html>",
        },
        {
            "id": "selector_mismatch",
            "category": "edge_mismatch",
            "path": "/mismatch",
            "status": 200,
            "delay": 0.0,
            "marker": "MARKER_EXPECTED_MISSING",
            "html": f"<html><body><article><p>Different content without expected token. {filler}</p></article></body></html>",
        },
        {
            "id": "timeout_slow",
            "category": "edge_timeout",
            "path": "/slow",
            "status": 200,
            "delay": 2.2,
            "marker": "MARKER_SLOW_OK",
            "html": f"<html><body><article><p>MARKER_SLOW_OK {filler}</p></article></body></html>",
        },
    ]


def start_bench_server(targets: list[dict[str, Any]], crawl_pages: int = 150):
    by_path = {t["path"]: t for t in targets}
    crawl_filler = " ".join(f"word{i % 97}" for i in range(600))
    crawl_index = "<html><body><h1>Index</h1>" + "".join(
        f'<a href="/crawl/{i}">Page {i}</a>' for i in range(crawl_pages - 1)
    ) + "</body></html>"

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if self.path == "/crawl/start":
                body = crawl_index.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if self.path.startswith("/crawl/"):
                body = f"<html><body><h1>Page {self.path}</h1><p>{crawl_filler}</p></body></html>".encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            t = by_path.get(self.path)
            if t is None:
                self.send_response(404)
                self.end_headers()
                return
            if t["delay"] > 0:
                time.sleep(t["delay"])
            body = t["html"].encode("utf-8")
            self.send_response(t["status"])
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except BrokenPipeError:
                pass

        def log_message(self, format: str, *args: Any) -> None:
            return

    class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = Server(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv


def classify_failure(status: int | None, body_text: str, stderr_text: str, marker: str, timed_out: bool) -> str:
    low_err = stderr_text.lower()
    low_body = body_text.lower()
    if timed_out or "timed out" in low_err or "timeout" in low_err or "stage_timeout" in low_err:
        return "timeout"
    if "needs_rendering" in low_err or '"kind":"empty"' in low_err or '"kind": "empty"' in low_err:
        return "empty_extraction"
    if "cf-challenge" in low_body or "just a moment" in low_body or "just a moment" in low_err:
        return "challenge_page"
    if status in (401, 403, 407, 429, 503) or "source_refused" in low_err:
        return "blocked_response"
    if status is None or status == 0:
        return "connection_error"
    if not (200 <= status < 300):
        return "blocked_response"
    if not body_text.strip():
        return "empty_extraction"
    if marker not in body_text:
        return "selector_mismatch"
    return "none"


def run_rust_trial(rust_bin: str, base_url: str, target: dict[str, Any]) -> dict[str, Any]:
    url = f"{base_url}{target['path']}"
    res = run_with_rusage([rust_bin, "get", "--direct", "--retries", "0", "--timeout", "1", "--format", "json", url])
    status: int | None = None
    text = ""
    attempts = 1
    if res["returncode"] == 0 and res["stdout"].strip():
        try:
            data = json.loads(res["stdout"])
            status = data.get("status")
            attempts = data.get("attempts", 1) or 1
            content = data.get("content")
            if isinstance(content, dict):
                text = content.get("text") or content.get("markdown") or ""
            elif isinstance(content, str):
                text = content
            else:
                text = data.get("text") or data.get("markdown") or ""
        except json.JSONDecodeError:
            pass
    else:
        m = re.search(r"\b(401|403|404|407|429|500|502|503|504)\b", res["stderr"])
        if m:
            status = int(m.group(1))
    reason = classify_failure(
        status,
        text,
        res["stderr"],
        target["marker"],
        res["timed_out"] or (target["delay"] > 1.0 and status is None),
    )
    if target["id"] == "challenge_cf" and reason in ("blocked_response", "connection_error"):
        reason = "challenge_page"
    success = status is not None and 200 <= status < 300 and target["marker"] in text
    return {
        "status": status,
        "success": success,
        "failure_reason": "none" if success else reason,
        "latency_ms": res["wall_ms"],
        "cpu_ms": res["cpu_ms"],
        "peak_rss_mib": res["peak_rss_mib"],
        "attempts": attempts,
        "tier_weight": 1.0,
    }


PYTHON_TRIAL_SCRIPT = r"""
import sys, json
sys.path.insert(0, sys.argv[1])
from scrapling.fetchers import Fetcher
try:
    page = Fetcher.get(sys.argv[2], timeout=1, retries=0, stealthy_headers=False)
    text = page.get_all_text()
    print(json.dumps({"status": page.status, "text": text, "raw": page.html_content[:400]}))
except Exception as e:
    print(json.dumps({"status": None, "error": str(e)}))
    sys.exit(1)
"""


def run_python_trial(py_bin: str, upstream_repo: str, base_url: str, target: dict[str, Any]) -> dict[str, Any]:
    url = f"{base_url}{target['path']}"
    env = dict(os.environ)
    env.pop("PYTHONPATH", None)
    res = run_with_rusage([py_bin, "-I", "-c", PYTHON_TRIAL_SCRIPT, upstream_repo, url], env=env)
    status: int | None = None
    text = ""
    raw = ""
    if res["stdout"].strip():
        try:
            data = json.loads(res["stdout"].strip().splitlines()[-1])
            status = data.get("status")
            text = data.get("text") or ""
            raw = data.get("raw") or ""
        except json.JSONDecodeError:
            pass
    reason = classify_failure(status, text or raw, res["stderr"] + res["stdout"], target["marker"], res["timed_out"])
    if target["id"] == "challenge_cf" and reason == "blocked_response":
        reason = "challenge_page"
    if target["id"] == "empty_shell" and not text.strip():
        reason = "empty_extraction"
    success = status is not None and 200 <= status < 300 and target["marker"] in text
    return {
        "status": status,
        "success": success,
        "failure_reason": "none" if success else reason,
        "latency_ms": res["wall_ms"],
        "cpu_ms": res["cpu_ms"],
        "peak_rss_mib": res["peak_rss_mib"],
        "attempts": 1,
        "tier_weight": 1.0,
    }


def eval_extraction_f1(rust_bin: str | None, pre_bin: str | None, py_bin: str | None, upstream_repo: str | None) -> dict[str, dict[str, float]]:
    out: dict[str, dict[str, float]] = {}
    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = pathlib.Path(tmp)
        all_cases: dict[str, list[pathlib.Path]] = {}
        for cat, files in CATEGORY_MAP.items():
            all_cases[cat] = [FIXTURES / f for f in files if (FIXTURES / f).exists()]
        for cat, html in SYNTHETIC_JA_F1_FIXTURES.items():
            p = tmp_dir / f"{cat}.html"
            p.write_text(html, encoding="utf-8")
            all_cases[cat] = [p]

        for name, bin_path in [("rust_main", rust_bin), ("rust_pre_pr9", pre_bin)]:
            if not bin_path:
                continue
            cat_scores: dict[str, list[float]] = {}
            for cat, paths in all_cases.items():
                for fpath in paths:
                    gold = tokenize(extract_gold_text(fpath.read_text(encoding="utf-8")))
                    res = run_with_rusage([bin_path, "md", "--format", "text", str(fpath)])
                    pred = tokenize(res["stdout"]) if res["returncode"] == 0 else []
                    cat_scores.setdefault(cat, []).append(token_f1(gold, pred))
            out[name] = {cat: round(statistics.mean(vals), 4) for cat, vals in cat_scores.items() if vals}
            if out[name]:
                out[name]["macro_avg"] = round(statistics.mean(out[name].values()), 4)

        if py_bin and upstream_repo and pathlib.Path(py_bin).exists():
            py_script = r"""
import sys
sys.path.insert(0, sys.argv[1])
from scrapling import Selector
from scrapling.core.shell import Convertor
sel = Selector(open(sys.argv[2], encoding="utf-8").read(), url="https://example.com/")
parts = list(Convertor._extract_content(sel, main_content_only=True, extraction_type="text"))
print("\n".join(parts))
"""
            env = dict(os.environ)
            env.pop("PYTHONPATH", None)
            cat_scores = {}
            for cat, paths in all_cases.items():
                for fpath in paths:
                    gold = tokenize(extract_gold_text(fpath.read_text(encoding="utf-8")))
                    res = run_with_rusage([py_bin, "-I", "-c", py_script, upstream_repo, str(fpath)], env=env)
                    pred = tokenize(res["stdout"]) if res["returncode"] == 0 else []
                    cat_scores.setdefault(cat, []).append(token_f1(gold, pred))
            out["python_scrapling"] = {cat: round(statistics.mean(vals), 4) for cat, vals in cat_scores.items() if vals}
            if out["python_scrapling"]:
                out["python_scrapling"]["macro_avg"] = round(statistics.mean(out["python_scrapling"].values()), 4)
    return out


def run_crawl_bench(base_url: str, pages: int, rust_bin: str | None, pre_bin: str | None, py_bin: str | None, upstream_repo: str | None) -> dict[str, dict[str, Any]]:
    crawl_out: dict[str, dict[str, Any]] = {}
    start_url = f"{base_url}/crawl/start"
    for name, bin_path in [("rust_main", rust_bin), ("rust_pre_pr9", pre_bin)]:
        if not bin_path:
            continue
        with tempfile.TemporaryDirectory() as tmp:
            spec = pathlib.Path(tmp) / "crawl.toml"
            spec.write_text(
                f'start_urls = ["{start_url}"]\ntemplate = "crawl"\nmax_pages = {pages}\nmax_depth = 3\nconcurrency = 8\nobey_robots = false\ndelay_ms = 0\n',
                encoding="utf-8",
            )
            res = run_with_rusage([bin_path, "crawl", str(spec)], timeout_s=60.0)
            ok = sum(1 for line in res["stdout"].splitlines() if '"status":200' in line or '"status": 200' in line)
            crawl_out[name] = {
                "pages": ok,
                "wall_ms": round(res["wall_ms"], 2),
                "cpu_ms": round(res["cpu_ms"], 2),
                "peak_rss_mib": round(res["peak_rss_mib"], 2),
                "pages_per_sec": round(ok / (res["wall_ms"] / 1000.0), 1) if res["wall_ms"] > 0 else 0.0,
            }
    if py_bin and upstream_repo and pathlib.Path(py_bin).exists():
        py_crawl = r"""
import sys, json
sys.path.insert(0, sys.argv[1])
from scrapling.spiders import Spider
class B(Spider):
    name = "p0"
    start_urls = [sys.argv[2]]
    allowed_domains = {sys.argv[2].split("/")[2]}
    concurrent_requests = 8
    logging_level = 40
    async def parse(self, response):
        yield {"url": response.url, "status": response.status}
        for href in response.css("a::attr(href)").getall():
            yield response.follow(href)
res = B().start()
print(json.dumps({"items": len(res.items)}))
"""
        env = dict(os.environ)
        env.pop("PYTHONPATH", None)
        res = run_with_rusage([py_bin, "-I", "-c", py_crawl, upstream_repo, start_url], env=env, timeout_s=60.0)
        ok = 0
        try:
            ok = json.loads(res["stdout"].strip().splitlines()[-1]).get("items", 0)
        except Exception:
            pass
        crawl_out["python_scrapling"] = {
            "pages": ok,
            "wall_ms": round(res["wall_ms"], 2),
            "cpu_ms": round(res["cpu_ms"], 2),
            "peak_rss_mib": round(res["peak_rss_mib"], 2),
            "pages_per_sec": round(ok / (res["wall_ms"] / 1000.0), 1) if res["wall_ms"] > 0 else 0.0,
        }
    return crawl_out


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def _git(repo: pathlib.Path, *args: str) -> str | None:
    try:
        return subprocess.run(
            ["git", "-C", str(repo), *args], check=True, capture_output=True, text=True
        ).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def _sha256(path: str | None) -> str | None:
    if not path:
        return None
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return "sha256:" + digest.hexdigest()


def _version(cmd: list[str]) -> str | None:
    try:
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return (out.stdout or out.stderr).strip() or None


def run_metadata(args: argparse.Namespace, rust_bin: str, pre_bin: str | None, py_bin: str | None, upstream_repo: str | None) -> dict[str, Any]:
    """Everything needed to tie a result file to the code and machine that produced it.

    A number without its commit, binary hash and upstream pin cannot be
    reproduced or compared, so every output carries this block.
    """
    status = _git(ROOT, "status", "--porcelain")
    return {
        "schema_version": 1,
        "generated_at_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "repo_commit": _git(ROOT, "rev-parse", "HEAD"),
        "repo_dirty": bool(status) if status is not None else None,
        "rust_bin": {"path": rust_bin, "sha256": _sha256(rust_bin), "version": _version([rust_bin, "--version"])},
        "pre_pr9_bin": (
            {"path": pre_bin, "sha256": _sha256(pre_bin), "version": _version([pre_bin, "--version"])} if pre_bin else None
        ),
        "upstream": (
            {"repo_commit": _git(pathlib.Path(upstream_repo), "rev-parse", "HEAD"), "python": _version([py_bin, "--version"])}
            if py_bin and upstream_repo
            else None
        ),
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "python": sys.version.split()[0],
        },
        "args": {"trials": args.trials, "crawl_pages": args.crawl_pages},
        "targets": "localhost fixtures served by this script (not live sites)",
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="RustScrapling Phase 0 Benchmark Suite")
    ap.add_argument("--rust-bin", default=str(ROOT / "target" / "release" / "rustscrapling"))
    ap.add_argument("--pre-pr9-bin", default="")
    ap.add_argument("--upstream-repo", default="", help="checkout of D4Vinci/Scrapling at the pinned SHA")
    ap.add_argument("--upstream-python", default="", help="python with Scrapling's dependencies installed")
    ap.add_argument("--trials", type=int, default=3)
    ap.add_argument("--crawl-pages", type=int, default=150)
    ap.add_argument("--out-dir", default=str(RESULTS_DIR))
    args = ap.parse_args()

    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    # A missing binary or upstream must stop the run or be said out loud: a
    # report that silently drops an engine reads like a complete comparison.
    if not pathlib.Path(args.rust_bin).is_file():
        sys.exit(f"--rust-bin {args.rust_bin} does not exist; build it with `cargo build --release --locked -p rustscrapling-cli`")
    rust_bin = args.rust_bin
    if args.pre_pr9_bin and not pathlib.Path(args.pre_pr9_bin).is_file():
        sys.exit(f"--pre-pr9-bin {args.pre_pr9_bin} does not exist")
    pre_bin = args.pre_pr9_bin or None
    py_bin = args.upstream_python if args.upstream_python and pathlib.Path(args.upstream_python).exists() else None
    upstream_repo = args.upstream_repo if args.upstream_repo and pathlib.Path(args.upstream_repo).exists() else None
    if (args.upstream_python or args.upstream_repo) and not (py_bin and upstream_repo):
        sys.exit("--upstream-repo and --upstream-python must both exist to compare with Python Scrapling")
    if not (py_bin and upstream_repo):
        print("warning: no --upstream-repo/--upstream-python; the report has no Python Scrapling column", file=sys.stderr)
    metadata = run_metadata(args, rust_bin, pre_bin, py_bin, upstream_repo)

    targets = make_targets()
    srv = start_bench_server(targets, crawl_pages=args.crawl_pages)
    base_url = f"http://127.0.0.1:{srv.server_address[1]}"

    raw_trials: list[dict[str, Any]] = []
    try:
        engines: list[str] = []
        if rust_bin:
            engines.append("rust_main")
        if pre_bin:
            engines.append("rust_pre_pr9")
        if py_bin and upstream_repo:
            engines.append("python_scrapling")

        for trial_idx in range(1, args.trials + 1):
            for t in targets:
                for eng in engines:
                    if eng == "rust_main" and rust_bin:
                        rec = run_rust_trial(rust_bin, base_url, t)
                    elif eng == "rust_pre_pr9" and pre_bin:
                        rec = run_rust_trial(pre_bin, base_url, t)
                    elif eng == "python_scrapling" and py_bin and upstream_repo:
                        rec = run_python_trial(py_bin, upstream_repo, base_url, t)
                    else:
                        continue
                    rec.update({"engine": eng, "target_id": t["id"], "category": t["category"], "trial": trial_idx})
                    raw_trials.append(rec)

        f1_summary = eval_extraction_f1(rust_bin, pre_bin, py_bin, upstream_repo)
        crawl_summary = run_crawl_bench(base_url, args.crawl_pages, rust_bin, pre_bin, py_bin, upstream_repo)
    finally:
        srv.shutdown()

    engine_summary: dict[str, Any] = {}
    for eng in sorted({r["engine"] for r in raw_trials}):
        rows = [r for r in raw_trials if r["engine"] == eng]
        success_rows = [r for r in rows if r["success"]]
        n_ok = len(success_rows)
        latencies = [r["latency_ms"] for r in rows]
        ok_latencies = [r["latency_ms"] for r in success_rows]
        total_cost = sum(
            r["tier_weight"] * r["attempts"] + (r["latency_ms"] / 1000.0) + 0.5 * (r["cpu_ms"] / 1000.0) + 0.01 * r["peak_rss_mib"]
            for r in rows
        )
        reasons: dict[str, int] = {}
        for r in rows:
            if not r["success"]:
                reasons[r["failure_reason"]] = reasons.get(r["failure_reason"], 0) + 1
        engine_summary[eng] = {
            "total_trials": len(rows),
            "success_count": n_ok,
            "success_rate": round(n_ok / len(rows), 4) if rows else 0.0,
            "p50_latency_ms": round(percentile(ok_latencies or latencies, 50), 2),
            "p95_latency_ms": round(percentile(ok_latencies or latencies, 95), 2),
            "mean_cpu_ms": round(statistics.mean(r["cpu_ms"] for r in rows), 2),
            "peak_rss_mib": round(max(r["peak_rss_mib"] for r in rows), 2),
            "cost_per_successful_page": round(total_cost / n_ok, 4) if n_ok > 0 else None,
            "failure_reasons": reasons,
            "extraction_f1": f1_summary.get(eng, {}),
            "crawl_150": crawl_summary.get(eng, {}),
        }

    (out_dir / "phase0_raw.json").write_text(
        json.dumps({"metadata": metadata, "trials": raw_trials}, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    (out_dir / "phase0_summary.json").write_text(
        json.dumps({"metadata": metadata, "engines": engine_summary}, indent=2, ensure_ascii=False), encoding="utf-8"
    )

    lines = ["# RustScrapling Phase 0 Benchmark Report\n", "## 0. 計測条件\n"]
    lines.append(f"- コミット: `{metadata['repo_commit']}`(未コミットの変更: {metadata['repo_dirty']})")
    lines.append(f"- Rust バイナリ: `{metadata['rust_bin']['sha256']}`({metadata['rust_bin']['version']})")
    if metadata["upstream"]:
        lines.append(f"- 本家 Scrapling: `{metadata['upstream']['repo_commit']}`({metadata['upstream']['python']})")
    else:
        lines.append("- 本家 Scrapling: 比較なし")
    lines.append(f"- 環境: {metadata['host']['platform']}、CPU {metadata['host']['cpu_count']}、{metadata['generated_at_utc']}")
    lines.append(f"- 対象: {metadata['targets']}\n")
    lines.append("## 1. 取得成功率・レイテンシ・資源・成功1ページあたりコスト\n")
    lines.append("| エンジン | 成功率 (成功/試行) | p50 (ms) | p95 (ms) | 平均CPU (ms) | ピークRSS (MiB) | 成功1ページあたりコスト |")
    lines.append("| :--- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for eng, s in engine_summary.items():
        lines.append(
            f"| {eng} | {s['success_rate']*100:.1f}% ({s['success_count']}/{s['total_trials']}) | {s['p50_latency_ms']} | {s['p95_latency_ms']} | {s['mean_cpu_ms']} | {s['peak_rss_mib']} | {s['cost_per_successful_page']} |"
        )
    lines.append("\n## 2. 失敗理由内訳\n")
    lines.append("| エンジン | 失敗理由分類 |")
    lines.append("| :--- | :--- |")
    for eng, s in engine_summary.items():
        lines.append(f"| {eng} | `{json.dumps(s['failure_reasons'], ensure_ascii=False)}` |")
    lines.append("\n## 3. 抽出品質 (カテゴリ別 Token F1)\n")
    lines.append("| エンジン | article | ec | forum | docs | japanese | japanese_ec | japanese_forum | macro_avg |")
    lines.append("| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for eng, s in engine_summary.items():
        f1 = s.get("extraction_f1", {})
        lines.append(
            f"| {eng} | {f1.get('article','-')} | {f1.get('ec','-')} | {f1.get('forum','-')} | {f1.get('docs','-')} | {f1.get('japanese','-')} | {f1.get('japanese_ec','-')} | {f1.get('japanese_forum','-')} | {f1.get('macro_avg','-')} |"
        )
    lines.append("\n## 4. 150ページ並列クロール (concurrency=8)\n")
    lines.append("| エンジン | 取得ページ数 | Wall (ms) | CPU (ms) | ピークRSS (MiB) | pages/s |")
    lines.append("| :--- | ---: | ---: | ---: | ---: | ---: |")
    for eng, s in engine_summary.items():
        c = s.get("crawl_150", {})
        lines.append(
            f"| {eng} | {c.get('pages','-')} | {c.get('wall_ms','-')} | {c.get('cpu_ms','-')} | {c.get('peak_rss_mib','-')} | {c.get('pages_per_sec','-')} |"
        )
    report = "\n".join(lines) + "\n"
    (out_dir / "phase0_report.md").write_text(report, encoding="utf-8")
    print(report)


if __name__ == "__main__":
    main()
