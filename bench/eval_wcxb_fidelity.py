#!/usr/bin/env python3
"""Loop 7 (L7-08): WCXB 7-Type & Structural Extraction Fidelity Arena.

Evaluates `rustscrapling` extraction quality across:
  1. All 7 WCXB (Web Content Extraction Benchmark) page types:
     - `article`
     - `documentation`
     - `service`
     - `forum`
     - `collection`
     - `listing`
     - `product`
  2. Structural fidelity suites:
     - Table (`colspan` / `rowspan` cell & Markdown grid preservation)
     - Code (`<pre>` / `<code>` indentation preservation)
     - Math (LaTeX `$...$` / `$$...$$` and MathML `<math>` expression preservation)
  3. `--query` token reduction ratio (full Markdown tokens vs query-filtered tokens
     while retaining query-relevant facts).

Supports `--offline-mock` for deterministic CI testing and `--bin <path>` for
running against a compiled `rustscrapling` / `rscr` binary (optionally loading
additional real HTML fixtures from `--fixtures-dir`), emitting both JSON and a
crisp Markdown scorecard.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from html.parser import HTMLParser
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
from typing import Any
import unicodedata

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
SCHEMA_VERSION = "rustscrapling-wcxb-fidelity/1"

WCXB_PAGE_TYPES: tuple[str, ...] = (
    "article",
    "documentation",
    "service",
    "forum",
    "collection",
    "listing",
    "product",
)

_WORD_RE = re.compile(r"[a-z0-9]+")
_CJK_RE = re.compile(r"[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]+")
_WS_RE = re.compile(r"\s+")


@dataclass(frozen=True)
class WcxbFixture:
    id: str
    page_type: str
    label: str
    html: str
    gold_phrases: tuple[str, ...]
    noise_phrases: tuple[str, ...]
    query: str
    query_expected_phrases: tuple[str, ...]
    table_checks: tuple[str, ...] = ()
    code_indented_lines: tuple[str, ...] = ()
    math_expressions: tuple[str, ...] = ()
    source: str = "synthetic"


@dataclass
class FixtureScore:
    id: str
    page_type: str
    label: str
    source: str
    precision: float
    recall: float
    token_f1: float
    noise_leaks: int
    full_tokens: int
    query_tokens: int
    query_token_reduction_ratio: float
    query_recall: float
    table_fidelity: float | None = None
    code_fidelity: float | None = None
    math_fidelity: float | None = None
    error: str | None = None


def tokenize(text: str) -> list[str]:
    """NFKC lowercase tokenizer matching bench/eval_extraction.py conventions."""
    norm = unicodedata.normalize("NFKC", text).lower()
    tokens: list[str] = [w for w in _WORD_RE.findall(norm) if len(w) >= 3]
    for run in _CJK_RE.findall(norm):
        if len(run) == 1:
            tokens.append(run)
        else:
            for i in range(len(run) - 1):
                tokens.append(run[i : i + 2])
    return tokens


def estimate_tokens(text: str) -> int:
    if not text:
        return 0
    return max(1, math.ceil(len(text) / 4))


def compute_token_prf(candidate: str, gold: str) -> tuple[float, float, float]:
    """Compute bag-of-tokens precision, recall, and F1."""
    cand_toks = tokenize(candidate)
    gold_toks = tokenize(gold)
    if not cand_toks or not gold_toks:
        return 0.0, 0.0, 0.0
    cand_counts: dict[str, int] = {}
    for t in cand_toks:
        cand_counts[t] = cand_counts.get(t, 0) + 1
    gold_counts: dict[str, int] = {}
    for t in gold_toks:
        gold_counts[t] = gold_counts.get(t, 0) + 1
    overlap = sum(min(cand_counts.get(t, 0), cnt) for t, cnt in gold_counts.items())
    precision = overlap / len(cand_toks)
    recall = overlap / len(gold_toks)
    f1 = (2.0 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
    return round(precision, 4), round(recall, 4), round(f1, 4)


def score_table_fidelity(markdown: str, expected_cells: tuple[str, ...]) -> float:
    if not expected_cells:
        return 1.0
    lowered = markdown.lower()
    cell_hits = sum(1 for cell in expected_cells if cell.lower() in lowered)
    cell_ratio = cell_hits / len(expected_cells)
    has_table_pipes = bool(re.search(r"(?m)^\s*\|.+\|\s*$", markdown))
    has_separator = bool(re.search(r"(?m)^\s*\|[\s:\-\|]+\|\s*$", markdown))
    struct_bonus = (0.15 if has_table_pipes else 0.0) + (0.10 if has_separator else 0.0)
    return round(min(1.0, cell_ratio * 0.75 + struct_bonus), 4)


def score_code_fidelity(markdown: str, expected_indented_lines: tuple[str, ...]) -> float:
    if not expected_indented_lines:
        return 1.0
    raw_lines = markdown.splitlines()
    exact_hits = 0
    for target in expected_indented_lines:
        if any(line == target or line.rstrip() == target.rstrip() for line in raw_lines):
            exact_hits += 1
    indent_ratio = exact_hits / len(expected_indented_lines)
    has_fence = "```" in markdown
    return round(min(1.0, indent_ratio * 0.85 + (0.15 if has_fence else 0.0)), 4)


def score_math_fidelity(markdown: str, expected_exprs: tuple[str, ...]) -> float:
    if not expected_exprs:
        return 1.0
    compact = _WS_RE.sub(" ", markdown)
    hits = 0
    for expr in expected_exprs:
        if expr in markdown or _WS_RE.sub(" ", expr) in compact:
            hits += 1
    return round(hits / len(expected_exprs), 4)


def build_wcxb_fixtures() -> list[WcxbFixture]:
    """Build deterministic self-contained fixtures for all 7 WCXB page types + Table/Code/Math."""
    return [
        WcxbFixture(
            id="wcxb-article-01",
            page_type="article",
            label="News & Technical Essay (with Math)",
            html="""<!doctype html>
<html lang="en">
<head><title>QUIC Congestion Control Deep Dive</title><style>.ad{display:block}</style></head>
<body>
  <header><nav><a href="/">Home</a> <a href="/subscribe">Subscribe Now</a></nav></header>
  <aside class="sidebar">COOKIE-BANNER-901 We use cookies to personalize ads.</aside>
  <main>
    <article>
      <h1>QUIC Congestion Control Deep Dive</h1>
      <p>Modern HTTP/3 deployments rely on BBRv2 and CUBIC congestion controllers to avoid head-of-line blocking across lossy mobile links.</p>
      <p>In steady state, throughput scales inversely with round-trip time and square root of packet loss probability.</p>
      <p>The Mathis bandwidth bound is written as $$B \\le \\frac{MSS}{RTT \\sqrt{p}}$$ where $p$ denotes loss rate.</p>
      <p>Field telemetry from 2026 shows 34% lower tail latency compared to TCP+TLS 1.2 handshakes.</p>
      <p>Additional background notes discuss pacing gain cycles, probe bandwidth phases, and ECN markings across backbone routers.</p>
    </article>
  </main>
  <footer>Copyright 2026 Example News Network. All rights reserved.</footer>
  <script>var secret = "SCRIPT-LEAK-ARTICLE";</script>
</body>
</html>""",
            gold_phrases=(
                "QUIC Congestion Control Deep Dive",
                "BBRv2 and CUBIC congestion controllers",
                "head-of-line blocking across lossy mobile links",
                "34% lower tail latency compared to TCP+TLS 1.2",
                "pacing gain cycles, probe bandwidth phases",
            ),
            noise_phrases=("COOKIE-BANNER-901", "SCRIPT-LEAK-ARTICLE"),
            query="Mathis bandwidth bound tail latency",
            query_expected_phrases=("Mathis bandwidth bound", "34% lower tail latency"),
            math_expressions=(r"B \le \frac{MSS}{RTT \sqrt{p}}", "$p$"),
        ),
        WcxbFixture(
            id="wcxb-docs-02",
            page_type="documentation",
            label="API Reference (Code Indentation & Table)",
            html="""<!doctype html>
<html lang="en">
<head><title>Async Client Retry Configuration</title></head>
<body>
  <nav class="docs-nav">DOCS-NAV-BOILERPLATE Skip to navigation | Toggle Theme</nav>
  <main class="docs-content">
    <h1>Async Client Retry Configuration</h1>
    <p>Configure exponential backoff with jitter to handle HTTP 429 and 503 responses without thundering herds.</p>
    <pre><code class="language-rust">pub fn retry_delay(attempt: u32) -&gt; u64 {
    if attempt == 0 {
        return 100;
    }
    let cap = 30_000;
    (100u64 &lt;&lt; attempt.min(8)).min(cap)
}</code></pre>
    <table>
      <thead>
        <tr><th rowspan="2">Status</th><th colspan="2">Backoff Policy</th></tr>
        <tr><th>Retryable</th><th>Header Honored</th></tr>
      </thead>
      <tbody>
        <tr><td>429</td><td>Yes</td><td>Retry-After</td></tr>
        <tr><td>503</td><td>Yes</td><td>Retry-After</td></tr>
        <tr><td>400</td><td>No</td><td>None</td></tr>
      </tbody>
    </table>
    <p>Always bound total retry budgets per host to prevent worker starvation under sustained upstream outages.</p>
  </main>
  <footer>Edit this page on GitHub | DOCS-FOOTER-882</footer>
</body>
</html>""",
            gold_phrases=(
                "Async Client Retry Configuration",
                "exponential backoff with jitter",
                "pub fn retry_delay(attempt: u32)",
                "Retry-After",
                "bound total retry budgets per host",
            ),
            noise_phrases=("DOCS-NAV-BOILERPLATE", "DOCS-FOOTER-882"),
            query="Retry-After backoff policy 429",
            query_expected_phrases=("429", "Retry-After"),
            table_checks=("Status", "Backoff Policy", "Retryable", "Header Honored", "429", "Retry-After", "503"),
            code_indented_lines=(
                "    if attempt == 0 {",
                "        return 100;",
                "    }",
                "    let cap = 30_000;",
            ),
        ),
        WcxbFixture(
            id="wcxb-service-03",
            page_type="service",
            label="SaaS Pricing & SLA Service Page (Colspan Table)",
            html="""<!doctype html>
<html lang="en">
<head><title>Cloud Edge Compute Pricing & SLA</title></head>
<body>
  <header><div class="promo">PROMO-BANNER-551 Sign up for webinars!</div></header>
  <main>
    <h1>Cloud Edge Compute Pricing &amp; SLA</h1>
    <p>Deploy stateless WebAssembly workers across 310 global edge locations with zero cold-start penalty.</p>
    <table>
      <thead>
        <tr><th rowspan="2">Plan</th><th colspan="2">Monthly Quotas</th></tr>
        <tr><th>Requests</th><th>SLA Uptime</th></tr>
      </thead>
      <tbody>
        <tr><td>Starter</td><td>10M</td><td>99.9%</td></tr>
        <tr><td>Enterprise</td><td>500M</td><td>99.99%</td></tr>
      </tbody>
    </table>
    <p>Enterprise agreements include dedicated IPv4 egress pools, SOC2 Type II attestation, and 15-minute incident response.</p>
  </main>
  <footer>SERVICE-FOOTER-773 Privacy Policy | Cookie Preferences</footer>
</body>
</html>""",
            gold_phrases=(
                "Cloud Edge Compute Pricing",
                "310 global edge locations",
                "Enterprise",
                "99.99%",
                "SOC2 Type II attestation",
            ),
            noise_phrases=("PROMO-BANNER-551", "SERVICE-FOOTER-773"),
            query="Enterprise SLA uptime SOC2",
            query_expected_phrases=("Enterprise", "99.99%", "SOC2 Type II"),
            table_checks=("Plan", "Monthly Quotas", "Requests", "SLA Uptime", "Starter", "99.9%", "Enterprise", "99.99%"),
        ),
        WcxbFixture(
            id="wcxb-forum-04",
            page_type="forum",
            label="Developer Forum Q&A Thread",
            html="""<!doctype html>
<html lang="en">
<head><title>Why does tokio::select! drop unfinished futures?</title></head>
<body>
  <nav>FORUM-NAV-331 Sign In | Register | Badges</nav>
  <main>
    <h1>Why does tokio::select! drop unfinished futures?</h1>
    <section class="post" data-role="question">
      <p>Author: alice_dev — When one branch in tokio::select! resolves, sibling branches are cancelled immediately on drop.</p>
      <pre><code>tokio::select! {
    msg = rx.recv() =&gt; handle(msg),
    _ = tokio::time::sleep(dur) =&gt; timeout(),
}</code></pre>
    </section>
    <section class="post" data-role="answer">
      <p>Accepted Answer by bob_async — Use cancellation-safe primitives such as mpsc::Receiver::recv or pin the future outside the loop so partial reads are never lost.</p>
    </section>
  </main>
  <footer>FORUM-FOOTER-442 Powered by Discourse</footer>
</body>
</html>""",
            gold_phrases=(
                "tokio::select! drop unfinished futures",
                "sibling branches are cancelled immediately on drop",
                "cancellation-safe primitives",
                "mpsc::Receiver::recv",
            ),
            noise_phrases=("FORUM-NAV-331", "FORUM-FOOTER-442"),
            query="cancellation-safe mpsc Receiver",
            query_expected_phrases=("cancellation-safe", "mpsc::Receiver::recv"),
            code_indented_lines=(
                "    msg = rx.recv() => handle(msg),",
                "    _ = tokio::time::sleep(dur) => timeout(),",
            ),
        ),
        WcxbFixture(
            id="wcxb-collection-05",
            page_type="collection",
            label="Curated Research Paper Collection",
            html="""<!doctype html>
<html lang="en">
<head><title>2026 Agentic Browser Benchmarks Collection</title></head>
<body>
  <header>COLLECTION-HEADER-118 Newsletter Signup</header>
  <main>
    <h1>2026 Agentic Browser Benchmarks Collection</h1>
    <p>Curated index of open-source datasets evaluating web extraction, accessibility trees, and autonomous browsing.</p>
    <ul>
      <li><strong>WCXB-2026</strong>: 7-page-type extraction benchmark measuring token F1 and structural fidelity.</li>
      <li><strong>WebArena-Live</strong>: Multi-step authenticated workflow benchmark across e-commerce and git portals.</li>
      <li><strong>Mind2Web-2</strong>: Cross-domain grounding suite measuring AXTree token efficiency.</li>
    </ul>
    <p>All listed datasets provide deterministic scoring scripts and reproducible offline snapshots.</p>
  </main>
  <footer>COLLECTION-FOOTER-119</footer>
</body>
</html>""",
            gold_phrases=(
                "2026 Agentic Browser Benchmarks Collection",
                "WCXB-2026",
                "WebArena-Live",
                "Mind2Web-2",
                "deterministic scoring scripts",
            ),
            noise_phrases=("COLLECTION-HEADER-118", "COLLECTION-FOOTER-119"),
            query="Mind2Web AXTree token efficiency",
            query_expected_phrases=("Mind2Web-2", "AXTree token efficiency"),
        ),
        WcxbFixture(
            id="wcxb-listing-06",
            page_type="listing",
            label="Job / Directory Listing Page",
            html="""<!doctype html>
<html lang="en">
<head><title>Systems Engineering Openings — Tokyo & Remote</title></head>
<body>
  <nav>LISTING-NAV-220 Post a Job | Employers</nav>
  <main>
    <h1>Systems Engineering Openings — Tokyo &amp; Remote</h1>
    <div class="job-card">
      <h2>Staff Rust Networking Engineer</h2>
      <p>Location: Tokyo / Hybrid | Focus: HTTP/3, QUIC, TLS fingerprinting, and zero-copy parsers.</p>
    </div>
    <div class="job-card">
      <h2>Principal Browser Automation Engineer</h2>
      <p>Location: Remote (APAC) | Focus: CDP protocol, Accessibility Tree pruning, and stealth sandboxes.</p>
    </div>
    <div class="job-card">
      <h2>Senior Search Ranking Engineer</h2>
      <p>Location: Osaka / Remote | Focus: Okapi BM25, hybrid vector reranking, and query latency under 20ms.</p>
    </div>
  </main>
  <aside>LISTING-AD-221 Sponsored Recruiting Agency</aside>
</body>
</html>""",
            gold_phrases=(
                "Systems Engineering Openings",
                "Staff Rust Networking Engineer",
                "Principal Browser Automation Engineer",
                "Senior Search Ranking Engineer",
                "Okapi BM25",
            ),
            noise_phrases=("LISTING-NAV-220", "LISTING-AD-221"),
            query="Okapi BM25 Osaka search ranking",
            query_expected_phrases=("Senior Search Ranking Engineer", "Okapi BM25"),
        ),
        WcxbFixture(
            id="wcxb-product-07",
            page_type="product",
            label="Hardware Product Specification Page (with MathML)",
            html="""<!doctype html>
<html lang="en">
<head><title>AeroNVMe Pro 4TB Gen5 SSD</title></head>
<body>
  <header>PRODUCT-NAV-601 Cart (0) | Sign In</header>
  <main>
    <h1>AeroNVMe Pro 4TB Gen5 SSD</h1>
    <p>Price: $349.00 | Sequential Read: 14,500 MB/s | Sequential Write: 12,800 MB/s | Endurance: 3,000 TBW.</p>
    <p>Thermal throttling begins at 78C; passive heatsink maintains sustained 11,200 MB/s under 10-minute writes.</p>
    <p>Power efficiency ratio: <math xmlns="http://www.w3.org/1998/Math/MathML"><mfrac><mi>14500</mi><mi>9.5</mi></mfrac></math> MB/s per Watt.</p>
    <p>Includes 5-year limited warranty, AES-256 hardware encryption, and TCG Opal 2.0 compliance.</p>
  </main>
  <aside>PRODUCT-UPSELL-602 Frequently bought together cables</aside>
</body>
</html>""",
            gold_phrases=(
                "AeroNVMe Pro 4TB Gen5 SSD",
                "14,500 MB/s",
                "3,000 TBW",
                "AES-256 hardware encryption",
                "TCG Opal 2.0",
            ),
            noise_phrases=("PRODUCT-NAV-601", "PRODUCT-UPSELL-602"),
            query="warranty AES-256 TCG Opal",
            query_expected_phrases=("5-year limited warranty", "AES-256", "TCG Opal 2.0"),
            math_expressions=("14500", "9.5"),
        ),
    ]


class _OfflineMockExtractor(HTMLParser):
    """Deterministic HTML->Markdown extractor used strictly in --offline-mock mode."""

    SKIP_TAGS = {"script", "style", "nav", "header", "footer", "aside", "noscript"}

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._skip_depth = 0
        self._in_pre = False
        self._in_table = False
        self._in_cell = False
        self._in_math = False
        self._math_parts: list[str] = []
        self._rows: list[list[str]] = []
        self._cur_row: list[str] = []
        self._cur_cell: list[str] = []
        self._cell_colspan = 1
        self._blocks: list[str] = []
        self._buf: list[str] = []

    def _flush_buf(self) -> None:
        if not self._buf:
            return
        text = "".join(self._buf)
        self._buf.clear()
        if self._in_pre:
            self._blocks.append(f"```\n{text}\n```")
        else:
            cleaned = _WS_RE.sub(" ", text).strip()
            if cleaned:
                self._blocks.append(cleaned)

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        if t in self.SKIP_TAGS:
            self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        if t in {"h1", "h2", "h3", "p", "li"}:
            self._flush_buf()
            if t == "h1":
                self._buf.append("# ")
            elif t == "h2":
                self._buf.append("## ")
            elif t == "li":
                self._buf.append("- ")
        elif t == "pre":
            self._flush_buf()
            self._in_pre = True
        elif t == "table":
            self._flush_buf()
            self._in_table = True
            self._rows = []
        elif t == "tr" and self._in_table:
            self._cur_row = []
        elif t in {"th", "td"} and self._in_table:
            self._in_cell = True
            self._cur_cell = []
            try:
                self._cell_colspan = max(1, int(attr_map.get("colspan", "1")))
            except ValueError:
                self._cell_colspan = 1
        elif t == "math":
            self._in_math = True
            self._math_parts = []

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in self.SKIP_TAGS:
            self._skip_depth = max(0, self._skip_depth - 1)
            return
        if self._skip_depth > 0:
            return
        if t in {"h1", "h2", "h3", "p", "li"}:
            self._flush_buf()
        elif t == "pre":
            self._flush_buf()
            self._in_pre = False
        elif t in {"th", "td"} and self._in_cell:
            val = _WS_RE.sub(" ", "".join(self._cur_cell)).strip()
            self._cur_row.append(val)
            for _ in range(self._cell_colspan - 1):
                self._cur_row.append("")
            self._in_cell = False
        elif t == "tr" and self._in_table:
            if self._cur_row:
                self._rows.append(self._cur_row)
            self._cur_row = []
        elif t == "table" and self._in_table:
            self._in_table = False
            if self._rows:
                width = max(len(r) for r in self._rows)
                norm_rows = [r + [""] * (width - len(r)) for r in self._rows]
                lines = [
                    "| " + " | ".join(norm_rows[0]) + " |",
                    "| " + " | ".join(["---"] * width) + " |",
                ]
                for row in norm_rows[1:]:
                    lines.append("| " + " | ".join(row) + " |")
                self._blocks.append("\n".join(lines))
        elif t == "math" and self._in_math:
            self._in_math = False
            expr = " / ".join(p for p in self._math_parts if p)
            self._buf.append(f"${expr}$")

    def handle_data(self, data: str) -> None:
        if self._skip_depth > 0:
            return
        if self._in_math:
            part = data.strip()
            if part:
                self._math_parts.append(part)
            return
        if self._in_cell:
            self._cur_cell.append(data)
            return
        self._buf.append(data)

    def render(self) -> str:
        self._flush_buf()
        return "\n\n".join(self._blocks)


def mock_extract_markdown(html: str, query: str | None = None) -> str:
    parser = _OfflineMockExtractor()
    parser.feed(html)
    full_md = parser.render()
    if not query:
        return full_md
    q_toks = set(tokenize(query))
    if not q_toks:
        return full_md
    blocks = [b for b in full_md.split("\n\n") if b.strip()]
    kept: list[str] = []
    for block in blocks:
        b_toks = set(tokenize(block))
        if block.startswith("# ") or (b_toks & q_toks):
            kept.append(block)
    return "\n\n".join(kept) if kept else (blocks[0] if blocks else "")


def run_binary_extract(binary: str, html_path: Path, query: str | None = None) -> tuple[str, str | None]:
    cmd = [binary, "auto", str(html_path), "--md", "--no-input"]
    if query:
        cmd.extend(["--query", query])
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        if proc.returncode != 0 and not proc.stdout.strip():
            return "", (proc.stderr or f"exit={proc.returncode}").strip()[:200]
        return proc.stdout, None
    except (OSError, subprocess.SubprocessError) as exc:
        return "", str(exc)[:200]


def evaluate_fixture(
    fixture: WcxbFixture,
    *,
    binary: str | None = None,
    tmp_dir: Path | None = None,
) -> FixtureScore:
    error: str | None = None
    if binary is None:
        full_md = mock_extract_markdown(fixture.html, query=None)
        query_md = mock_extract_markdown(fixture.html, query=fixture.query)
    else:
        assert tmp_dir is not None
        html_file = tmp_dir / f"{fixture.id}.html"
        html_file.write_text(fixture.html, encoding="utf-8")
        full_md, err_full = run_binary_extract(binary, html_file, query=None)
        query_md, err_q = run_binary_extract(binary, html_file, query=fixture.query)
        error = err_full or err_q

    gold_text = "\n".join(fixture.gold_phrases)
    precision, recall, f1 = compute_token_prf(full_md, gold_text)
    lowered_full = full_md.lower()
    noise_leaks = sum(1 for n in fixture.noise_phrases if n.lower() in lowered_full)

    full_tokens = estimate_tokens(full_md)
    query_tokens = estimate_tokens(query_md)
    reduction = round(max(0.0, 1.0 - (query_tokens / full_tokens)), 4) if full_tokens > 0 else 0.0

    lowered_query = query_md.lower()
    if fixture.query_expected_phrases:
        q_hits = sum(1 for p in fixture.query_expected_phrases if p.lower() in lowered_query)
        query_recall = round(q_hits / len(fixture.query_expected_phrases), 4)
    else:
        query_recall = 1.0

    table_fid = score_table_fidelity(full_md, fixture.table_checks) if fixture.table_checks else None
    code_fid = score_code_fidelity(full_md, fixture.code_indented_lines) if fixture.code_indented_lines else None
    math_fid = score_math_fidelity(full_md, fixture.math_expressions) if fixture.math_expressions else None

    return FixtureScore(
        id=fixture.id,
        page_type=fixture.page_type,
        label=fixture.label,
        source=fixture.source,
        precision=precision,
        recall=recall,
        token_f1=f1,
        noise_leaks=noise_leaks,
        full_tokens=full_tokens,
        query_tokens=query_tokens,
        query_token_reduction_ratio=reduction,
        query_recall=query_recall,
        table_fidelity=table_fid,
        code_fidelity=code_fid,
        math_fidelity=math_fid,
        error=error,
    )


def summarize_scores(
    scores: list[FixtureScore],
    *,
    mode: str,
    binary: str | None = None,
) -> dict[str, Any]:
    f1s = [s.token_f1 for s in scores]
    recalls = [s.recall for s in scores]
    precs = [s.precision for s in scores]
    reductions = [s.query_token_reduction_ratio for s in scores]
    q_recalls = [s.query_recall for s in scores]
    table_scores = [s.table_fidelity for s in scores if s.table_fidelity is not None]
    code_scores = [s.code_fidelity for s in scores if s.code_fidelity is not None]
    math_scores = [s.math_fidelity for s in scores if s.math_fidelity is not None]

    per_type: dict[str, dict[str, Any]] = {}
    for ptype in WCXB_PAGE_TYPES:
        grp = [s for s in scores if s.page_type == ptype]
        if not grp:
            continue
        per_type[ptype] = {
            "count": len(grp),
            "mean_precision": round(statistics.mean(s.precision for s in grp), 4),
            "mean_recall": round(statistics.mean(s.recall for s in grp), 4),
            "mean_token_f1": round(statistics.mean(s.token_f1 for s in grp), 4),
            "total_noise_leaks": sum(s.noise_leaks for s in grp),
            "mean_query_reduction": round(statistics.mean(s.query_token_reduction_ratio for s in grp), 4),
            "mean_query_recall": round(statistics.mean(s.query_recall for s in grp), 4),
        }

    return {
        "schema": SCHEMA_VERSION,
        "measured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "mode": mode,
        "binary": binary,
        "platform": platform.platform(),
        "cases_count": len(scores),
        "page_types_covered": list(per_type.keys()),
        "summary": {
            "mean_precision": round(statistics.mean(precs), 4) if precs else 0.0,
            "mean_recall": round(statistics.mean(recalls), 4) if recalls else 0.0,
            "mean_token_f1": round(statistics.mean(f1s), 4) if f1s else 0.0,
            "total_noise_leaks": sum(s.noise_leaks for s in scores),
            "mean_query_token_reduction_ratio": round(statistics.mean(reductions), 4) if reductions else 0.0,
            "mean_query_recall": round(statistics.mean(q_recalls), 4) if q_recalls else 0.0,
        },
        "structural_fidelity": {
            "table_colspan_rowspan": round(statistics.mean(table_scores), 4) if table_scores else None,
            "code_pre_indentation": round(statistics.mean(code_scores), 4) if code_scores else None,
            "math_latex_mathml": round(statistics.mean(math_scores), 4) if math_scores else None,
        },
        "per_page_type": per_type,
        "cases": [asdict(s) for s in scores],
    }


def render_markdown_scorecard(report: dict[str, Any]) -> str:
    summ = report["summary"]
    struct = report["structural_fidelity"]
    lines: list[str] = [
        "# WCXB 7-Type & Structural Extraction Fidelity Scorecard (L7-08)",
        "",
        (
            f"- **Mode**: `{report['mode']}` | **Measured**: `{report['measured_at']}` | "
            f"**Cases**: {report['cases_count']} | **WCXB Types**: {len(report['page_types_covered'])}/7"
        ),
        (
            f"- **Aggregate Quality**: Recall `{summ['mean_recall']:.3f}` | "
            f"Precision `{summ['mean_precision']:.3f}` | Token F1 `{summ['mean_token_f1']:.3f}` | "
            f"Noise Leaks `{summ['total_noise_leaks']}`"
        ),
        (
            f"- **Query Reduction**: Mean `--query` Token Reduction "
            f"`{summ['mean_query_token_reduction_ratio'] * 100.0:.1f}%` "
            f"(Query Fact Recall `{summ['mean_query_recall'] * 100.0:.1f}%`)"
        ),
        "",
        "## WCXB 7-Type Breakdown",
        "",
        "| Page Type | Precision | Recall | Token F1 | Noise Leaks | `--query` Reduction | Query Recall |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for ptype in WCXB_PAGE_TYPES:
        row = report["per_page_type"].get(ptype)
        if not row:
            continue
        lines.append(
            f"| `{ptype}` | {row['mean_precision']:.3f} | {row['mean_recall']:.3f} | "
            f"{row['mean_token_f1']:.3f} | {row['total_noise_leaks']} | "
            f"{row['mean_query_reduction'] * 100.0:.1f}% | {row['mean_query_recall'] * 100.0:.1f}% |"
        )

    lines.extend(
        [
            "",
            "## Structural Fidelity (Table / Code / Math)",
            "",
            "| Dimension | Score | Criteria |",
            "|---|---:|---|",
            (
                f"| Table (`colspan`/`rowspan`) | "
                f"{struct['table_colspan_rowspan']:.3f} | Grid pipes, separator row, merged header & cell retention |"
                if struct["table_colspan_rowspan"] is not None
                else "| Table (`colspan`/`rowspan`) | - | No table cases |"
            ),
            (
                f"| Code (`<pre>` indentation) | "
                f"{struct['code_pre_indentation']:.3f} | Fenced blocks + exact leading-space indentation |"
                if struct["code_pre_indentation"] is not None
                else "| Code (`<pre>` indentation) | - | No code cases |"
            ),
            (
                f"| Math (LaTeX / MathML) | "
                f"{struct['math_latex_mathml']:.3f} | Inline/display LaTeX & MathML operand retention |"
                if struct["math_latex_mathml"] is not None
                else "| Math (LaTeX / MathML) | - | No math cases |"
            ),
            "",
        ]
    )
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="WCXB 7-Type & Structural Extraction Fidelity Arena")
    p.add_argument(
        "--offline-mock",
        action="store_true",
        help="Run deterministic built-in offline mock extractor (no binary required)",
    )
    p.add_argument(
        "--bin",
        dest="binary",
        default=None,
        help="Path to compiled rustscrapling / rscr binary for live extraction evaluation",
    )
    p.add_argument(
        "--page-types",
        default="",
        help="Optional comma-separated filter of WCXB page types",
    )
    p.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path")
    p.add_argument("--md-out", type=Path, default=None, help="Optional Markdown scorecard output path")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    fixtures = build_wcxb_fixtures()
    if args.page_types:
        wanted = {t.strip().lower() for t in args.page_types.split(",") if t.strip()}
        fixtures = [f for f in fixtures if f.page_type in wanted]
        if not fixtures:
            print(f"No fixtures matched --page-types={args.page_types}", file=sys.stderr)
            return 2

    use_binary: str | None = None
    if args.binary and not args.offline_mock:
        use_binary = args.binary
        mode = "live-binary"
    else:
        mode = "offline-mock"

    scores: list[FixtureScore] = []
    if use_binary is not None:
        with tempfile.TemporaryDirectory(prefix="rs-wcxb-") as tmp:
            tmp_path = Path(tmp)
            for fx in fixtures:
                scores.append(evaluate_fixture(fx, binary=use_binary, tmp_dir=tmp_path))
    else:
        for fx in fixtures:
            scores.append(evaluate_fixture(fx, binary=None))

    report = summarize_scores(scores, mode=mode, binary=use_binary)
    md = render_markdown_scorecard(report)

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")

    print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
