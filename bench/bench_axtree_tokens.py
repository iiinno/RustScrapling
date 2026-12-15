#!/usr/bin/env python3
"""Loop 7 (L7-08): AXTree Token-Efficiency Benchmark.

Measures token efficiency across 4 browser/extraction representations on
deterministic multi-turn web interaction scenarios:
  1. `raw_html`           - Raw DOM HTML snapshot (chrome, scripts, nested divs, ARIA)
  2. `markdown`           - Extracted clean Markdown representation
  3. `full_axtree`        - Unpruned CDP Accessibility Tree (all generic/layout/static nodes)
  4. `scoped_diff_axtree` - Main-landmark scoped interactive AXTree + incremental turn diff

Emits both JSON (`--json-out`) and a crisp Markdown scorecard (`--md-out` / stdout).
"""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import platform
import statistics
import sys
from typing import Any

SCHEMA_VERSION = "rustscrapling-axtree-tokens/1"

INTERACTIVE_ROLES: frozenset[str] = frozenset(
    {
        "button",
        "link",
        "textbox",
        "searchbox",
        "combobox",
        "checkbox",
        "radio",
        "switch",
        "tab",
        "menuitem",
        "option",
        "slider",
        "spinbutton",
    }
)

SEMANTIC_CONTENT_ROLES: frozenset[str] = frozenset(
    {
        "heading",
        "status",
        "alert",
        "dialog",
    }
)


@dataclass(frozen=True)
class AxNode:
    node_id: str
    role: str
    name: str = ""
    landmark: str = "main"
    value: str = ""
    ignored: bool = False
    bounds: str = "0,0,100,20"


@dataclass(frozen=True)
class AxTokenCase:
    id: str
    label: str
    raw_html: str
    markdown: str
    ax_nodes_t0: tuple[AxNode, ...]
    ax_nodes_t1: tuple[AxNode, ...]


@dataclass
class AxTokenCaseResult:
    id: str
    label: str
    raw_html_chars: int
    raw_html_tokens: int
    markdown_chars: int
    markdown_tokens: int
    full_axtree_chars: int
    full_axtree_tokens: int
    scoped_axtree_chars: int
    scoped_axtree_tokens: int
    scoped_diff_axtree_chars: int
    scoped_diff_axtree_tokens: int
    markdown_vs_html_savings_pct: float
    scoped_vs_full_axtree_savings_pct: float
    scoped_diff_vs_html_savings_pct: float
    scoped_diff_vs_full_axtree_savings_pct: float


def estimate_tokens(text: str) -> int:
    if not text:
        return 0
    return max(1, math.ceil(len(text) / 4))


def render_full_axtree(nodes: tuple[AxNode, ...]) -> str:
    """Serialize an unpruned CDP-style Accessibility Tree JSON payload."""
    payload = [
        {
            "nodeId": n.node_id,
            "ignored": n.ignored,
            "role": {"type": "role", "value": n.role},
            "name": {"type": "computedString", "value": n.name},
            "value": {"type": "string", "value": n.value} if n.value else None,
            "properties": [
                {"name": "landmark", "value": {"type": "string", "value": n.landmark}},
                {"name": "bounds", "value": {"type": "string", "value": n.bounds}},
            ],
        }
        for n in nodes
    ]
    return json.dumps(payload, separators=(",", ":"))


def scope_axtree_nodes(nodes: tuple[AxNode, ...]) -> list[tuple[str, AxNode]]:
    """Prune ignored/generic chrome and retain main-landmark interactive + key semantic nodes."""
    scoped: list[tuple[str, AxNode]] = []
    ref_idx = 0
    for n in nodes:
        if n.ignored:
            continue
        if n.landmark in {"navigation", "banner", "contentinfo", "complementary"}:
            continue
        if n.role not in INTERACTIVE_ROLES and n.role not in SEMANTIC_CONTENT_ROLES:
            continue
        ref_idx += 1
        scoped.append((f"@e{ref_idx}", n))
    return scoped


def render_scoped_axtree(nodes: tuple[AxNode, ...]) -> str:
    lines: list[str] = []
    for ref, n in scope_axtree_nodes(nodes):
        val_part = f' val="{n.value}"' if n.value else ""
        lines.append(f'{ref} {n.role} "{n.name}"{val_part}')
    return "\n".join(lines)


def render_scoped_diff_axtree(
    prev_nodes: tuple[AxNode, ...],
    next_nodes: tuple[AxNode, ...],
) -> str:
    """Compute compact incremental AXTree diff (+added / ~changed / -removed) between T0 and T1."""
    prev_scoped = {n.node_id: (ref, n) for ref, n in scope_axtree_nodes(prev_nodes)}
    next_scoped = {n.node_id: (ref, n) for ref, n in scope_axtree_nodes(next_nodes)}

    lines: list[str] = []
    for nid, (ref, n) in next_scoped.items():
        val_part = f' val="{n.value}"' if n.value else ""
        if nid not in prev_scoped:
            lines.append(f'+ {ref} {n.role} "{n.name}"{val_part}')
        else:
            _, prev_n = prev_scoped[nid]
            if (prev_n.role, prev_n.name, prev_n.value) != (n.role, n.name, n.value):
                lines.append(f'~ {ref} {n.role} "{n.name}"{val_part}')
    for nid, (ref, n) in prev_scoped.items():
        if nid not in next_scoped:
            lines.append(f'- {ref} {n.role} "{n.name}"')
    return "\n".join(lines) if lines else "(no-op diff)"


def _make_chrome_nodes(prefix: str, count: int) -> list[AxNode]:
    nodes: list[AxNode] = []
    for i in range(count):
        nodes.append(
            AxNode(
                node_id=f"{prefix}-nav-{i}",
                role="generic" if i % 3 == 0 else ("StaticText" if i % 3 == 1 else "link"),
                name=f"Navigation item {i} category link",
                landmark="navigation" if i % 2 == 0 else "contentinfo",
                ignored=(i % 5 == 0),
                bounds=f"{i * 12},0,96,24",
            )
        )
    return nodes


def _make_layout_wrapper_nodes(prefix: str, count: int) -> list[AxNode]:
    return [
        AxNode(
            node_id=f"{prefix}-wrap-{i}",
            role="generic" if i % 2 == 0 else "StaticText",
            name=f"Layout container wrapper text block {i}",
            landmark="main",
            ignored=(i % 4 == 0),
            bounds=f"0,{i * 20},800,20",
        )
        for i in range(count)
    ]


def build_axtree_cases() -> list[AxTokenCase]:
    """Build 5 deterministic multi-turn web interaction scenarios."""
    cases: list[AxTokenCase] = []

    # 1. E-commerce product page -> Add to cart + cart badge update
    ecom_chrome = _make_chrome_nodes("ecom", 36) + _make_layout_wrapper_nodes("ecom", 28)
    ecom_core_t0 = [
        AxNode("ecom-h1", "heading", "AeroNVMe Pro 4TB Gen5 SSD", "main"),
        AxNode("ecom-cap", "combobox", "Capacity", "main", value="4TB"),
        AxNode("ecom-qty", "spinbutton", "Quantity", "main", value="1"),
        AxNode("ecom-buy", "button", "Add to Cart", "main"),
        AxNode("ecom-wish", "button", "Save to Wishlist", "main"),
        AxNode("ecom-rev", "link", "Read 142 Reviews", "main"),
    ]
    ecom_core_t1 = [
        AxNode("ecom-h1", "heading", "AeroNVMe Pro 4TB Gen5 SSD", "main"),
        AxNode("ecom-cap", "combobox", "Capacity", "main", value="4TB"),
        AxNode("ecom-qty", "spinbutton", "Quantity", "main", value="2"),
        AxNode("ecom-buy", "button", "Added to Cart", "main"),
        AxNode("ecom-wish", "button", "Save to Wishlist", "main"),
        AxNode("ecom-rev", "link", "Read 142 Reviews", "main"),
        AxNode("ecom-toast", "status", "2 items in cart ($698.00)", "main"),
    ]
    ecom_html = (
        "<!doctype html><html><head><title>AeroNVMe Pro 4TB</title>"
        + "<style>.grid{display:grid;gap:12px}.card{border:1px solid #ccc}</style>" * 8
        + "</head><body><header><nav>"
        + "".join(f'<a class="nav-item" href="/cat/{i}">Category {i}</a>' for i in range(30))
        + "</nav></header><main><div class=\"pdp-wrapper\">"
        + "<h1>AeroNVMe Pro 4TB Gen5 SSD</h1>"
        + "<p>Sequential Read 14,500 MB/s, Sequential Write 12,800 MB/s, 3,000 TBW endurance.</p>"
        + "".join(f'<div class="spec-row"><span class="k">Spec {i}</span><span class="v">Value {i}</span></div>' for i in range(25))
        + '<button id="add-to-cart">Add to Cart</button>'
        + "</div></main><footer>"
        + "".join(f'<a href="/help/{i}">Support Link {i}</a>' for i in range(20))
        + "</footer></body></html>"
    )
    ecom_md = (
        "# AeroNVMe Pro 4TB Gen5 SSD\n\n"
        "Sequential Read 14,500 MB/s, Sequential Write 12,800 MB/s, 3,000 TBW endurance.\n\n"
        "- Capacity: 4TB\n- Price: $349.00\n- Warranty: 5-year limited\n"
    )
    cases.append(
        AxTokenCase(
            id="ax-ecommerce-01",
            label="E-Commerce Product Page (Cart Update)",
            raw_html=ecom_html,
            markdown=ecom_md,
            ax_nodes_t0=tuple(ecom_chrome + ecom_core_t0),
            ax_nodes_t1=tuple(ecom_chrome + ecom_core_t1),
        )
    )

    # 2. Docs API reference -> Search filter & tab switch
    docs_chrome = _make_chrome_nodes("docs", 44) + _make_layout_wrapper_nodes("docs", 32)
    docs_core_t0 = [
        AxNode("docs-h1", "heading", "HTTP Client API Reference", "main"),
        AxNode("docs-search", "searchbox", "Filter endpoints", "main", value=""),
        AxNode("docs-tab-rs", "tab", "Rust", "main", value="selected"),
        AxNode("docs-tab-py", "tab", "Python", "main"),
        AxNode("docs-copy", "button", "Copy code example", "main"),
    ]
    docs_core_t1 = [
        AxNode("docs-h1", "heading", "HTTP Client API Reference", "main"),
        AxNode("docs-search", "searchbox", "Filter endpoints", "main", value="retry"),
        AxNode("docs-tab-rs", "tab", "Rust", "main", value="selected"),
        AxNode("docs-tab-py", "tab", "Python", "main"),
        AxNode("docs-copy", "button", "Copy code example", "main"),
        AxNode("docs-res-1", "link", "RetryPolicy::exponential_backoff", "main"),
    ]
    docs_html = (
        "<!doctype html><html><head><title>HTTP Client API</title></head><body><nav class=\"sidebar\">"
        + "".join(f'<li><a href="/api/fn_{i}">function_name_{i}()</a></li>' for i in range(45))
        + "</nav><main><h1>HTTP Client API Reference</h1>"
        + "".join(f"<section><h2>Method {i}</h2><p>Detailed parameter documentation for endpoint {i} with timeout and TLS options.</p></section>" for i in range(18))
        + "</main></body></html>"
    )
    docs_md = (
        "# HTTP Client API Reference\n\n"
        "Configure timeouts, TLS fingerprints, and exponential backoff policies.\n\n"
        "## RetryPolicy\n- Honors `Retry-After` on HTTP 429/503.\n"
    )
    cases.append(
        AxTokenCase(
            id="ax-docs-02",
            label="API Documentation (Live Filter)",
            raw_html=docs_html,
            markdown=docs_md,
            ax_nodes_t0=tuple(docs_chrome + docs_core_t0),
            ax_nodes_t1=tuple(docs_chrome + docs_core_t1),
        )
    )

    # 3. SPA Analytics Dashboard -> Toggle date range
    spa_chrome = _make_chrome_nodes("spa", 40) + _make_layout_wrapper_nodes("spa", 40)
    spa_core_t0 = [
        AxNode("spa-h1", "heading", "Crawler Telemetry Dashboard", "main"),
        AxNode("spa-range", "combobox", "Time Window", "main", value="Last 24h"),
        AxNode("spa-refresh", "button", "Refresh Metrics", "main"),
        AxNode("spa-export", "button", "Export CSV", "main"),
        AxNode("spa-stat", "status", "Yield: 95.0% | P50: 404ms", "main"),
    ]
    spa_core_t1 = [
        AxNode("spa-h1", "heading", "Crawler Telemetry Dashboard", "main"),
        AxNode("spa-range", "combobox", "Time Window", "main", value="Last 7d"),
        AxNode("spa-refresh", "button", "Refresh Metrics", "main"),
        AxNode("spa-export", "button", "Export CSV", "main"),
        AxNode("spa-stat", "status", "Yield: 96.4% | P50: 388ms", "main"),
    ]
    spa_html = (
        "<!doctype html><html><body><div id=\"root\">"
        + "".join(f'<div class="widget-cell" data-id="{i}"><svg><path d="M0 0 L10 10 L20 5"/></svg><span>Metric {i}: {i * 3.14:.2f}</span></div>' for i in range(40))
        + "</div><script>window.__INITIAL_STATE__="
        + json.dumps({"metrics": [{"id": i, "v": i * 1.5} for i in range(50)]})
        + ";</script></body></html>"
    )
    spa_md = "# Crawler Telemetry Dashboard\n\n- Time Window: Last 24h\n- Yield: 95.0%\n- P50 Latency: 404ms\n"
    cases.append(
        AxTokenCase(
            id="ax-spa-03",
            label="SPA Telemetry Dashboard (Range Switch)",
            raw_html=spa_html,
            markdown=spa_md,
            ax_nodes_t0=tuple(spa_chrome + spa_core_t0),
            ax_nodes_t1=tuple(spa_chrome + spa_core_t1),
        )
    )

    # 4. Search Results Listing -> Apply time-range filter
    serp_chrome = _make_chrome_nodes("serp", 30) + _make_layout_wrapper_nodes("serp", 30)
    serp_core_t0 = [
        AxNode("serp-q", "searchbox", "Search", "main", value="RFC 9114 HTTP/3"),
        AxNode("serp-sort", "combobox", "Sort by", "main", value="Relevance"),
        AxNode("serp-time", "combobox", "Time range", "main", value="Any time"),
        AxNode("serp-r1", "link", "RFC 9114 - HTTP/3", "main"),
        AxNode("serp-r2", "link", "Cloudflare quiche", "main"),
        AxNode("serp-r3", "link", "MDN QUIC Glossary", "main"),
        AxNode("serp-r4", "link", "RFC 9000 - QUIC Transport", "main"),
        AxNode("serp-next", "button", "Next Page", "main"),
    ]
    serp_core_t1 = [
        AxNode("serp-q", "searchbox", "Search", "main", value="RFC 9114 HTTP/3"),
        AxNode("serp-sort", "combobox", "Sort by", "main", value="Relevance"),
        AxNode("serp-time", "combobox", "Time range", "main", value="Past year"),
        AxNode("serp-r1", "link", "RFC 9114 - HTTP/3", "main"),
        AxNode("serp-r2", "link", "Cloudflare quiche", "main"),
        AxNode("serp-r3", "link", "MDN QUIC Glossary", "main"),
        AxNode("serp-r5", "link", "QPACK Header Compression (RFC 9204)", "main"),
        AxNode("serp-next", "button", "Next Page", "main"),
    ]
    serp_html = (
        "<!doctype html><html><body><header><form><input value=\"RFC 9114 HTTP/3\"/></form></header><main>"
        + "".join(
            f'<article class="result"><h3><a href="https://example.org/r/{i}">Result {i}: HTTP/3 QUIC Note</a></h3>'
            f"<p>Snippet describing RFC 9114 framing, QPACK compression, and TLS 1.3 handshake details for result {i}.</p></article>"
            for i in range(25)
        )
        + "</main></body></html>"
    )
    serp_md = (
        "# Search Results: RFC 9114 HTTP/3\n\n"
        "1. [RFC 9114 - HTTP/3](https://datatracker.ietf.org/doc/html/rfc9114)\n"
        "2. [Cloudflare quiche](https://github.com/cloudflare/quiche)\n"
        "3. [MDN QUIC Glossary](https://developer.mozilla.org/en-US/docs/Glossary/QUIC)\n"
    )
    cases.append(
        AxTokenCase(
            id="ax-serp-04",
            label="Search Results Listing (Pagination)",
            raw_html=serp_html,
            markdown=serp_md,
            ax_nodes_t0=tuple(serp_chrome + serp_core_t0),
            ax_nodes_t1=tuple(serp_chrome + serp_core_t1),
        )
    )

    # 5. Forum Thread -> Expand reply box & upvote
    forum_chrome = _make_chrome_nodes("forum", 32) + _make_layout_wrapper_nodes("forum", 26)
    forum_core_t0 = [
        AxNode("forum-h1", "heading", "Cancellation safety in tokio::select!", "main"),
        AxNode("forum-watch", "button", "Watch Thread", "main"),
        AxNode("forum-share", "button", "Share Link", "main"),
        AxNode("forum-bookmark", "button", "Bookmark", "main"),
        AxNode("forum-upvote", "button", "Upvote (42)", "main"),
        AxNode("forum-reply", "button", "Write Reply", "main"),
    ]
    forum_core_t1 = [
        AxNode("forum-h1", "heading", "Cancellation safety in tokio::select!", "main"),
        AxNode("forum-watch", "button", "Watch Thread", "main"),
        AxNode("forum-share", "button", "Share Link", "main"),
        AxNode("forum-bookmark", "button", "Bookmark", "main"),
        AxNode("forum-upvote", "button", "Upvote (43)", "main"),
        AxNode("forum-reply", "button", "Write Reply", "main"),
        AxNode("forum-box", "textbox", "Reply editor", "main", value=""),
    ]
    forum_html = (
        "<!doctype html><html><body><nav>Forum Top Nav</nav><main>"
        + "<h1>Cancellation safety in tokio::select!</h1>"
        + "".join(
            f'<div class="comment" data-id="{i}"><div class="avatar"></div><p>Comment {i}: Pin futures outside loops when using tokio::select! to avoid dropping buffered state.</p></div>'
            for i in range(22)
        )
        + "</main></body></html>"
    )
    forum_md = (
        "# Cancellation safety in tokio::select!\n\n"
        "Use cancellation-safe primitives such as `mpsc::Receiver::recv` or pin futures outside the loop.\n"
    )
    cases.append(
        AxTokenCase(
            id="ax-forum-05",
            label="Forum Thread (Open Reply Composer)",
            raw_html=forum_html,
            markdown=forum_md,
            ax_nodes_t0=tuple(forum_chrome + forum_core_t0),
            ax_nodes_t1=tuple(forum_chrome + forum_core_t1),
        )
    )

    return cases


def evaluate_case(case: AxTokenCase) -> AxTokenCaseResult:
    full_ax = render_full_axtree(case.ax_nodes_t0)
    scoped_ax = render_scoped_axtree(case.ax_nodes_t0)
    diff_ax = render_scoped_diff_axtree(case.ax_nodes_t0, case.ax_nodes_t1)

    html_tok = estimate_tokens(case.raw_html)
    md_tok = estimate_tokens(case.markdown)
    full_ax_tok = estimate_tokens(full_ax)
    scoped_ax_tok = estimate_tokens(scoped_ax)
    diff_ax_tok = estimate_tokens(diff_ax)

    def _savings(smaller: int, baseline: int) -> float:
        if baseline <= 0:
            return 0.0
        return round((1.0 - (smaller / baseline)) * 100.0, 2)

    return AxTokenCaseResult(
        id=case.id,
        label=case.label,
        raw_html_chars=len(case.raw_html),
        raw_html_tokens=html_tok,
        markdown_chars=len(case.markdown),
        markdown_tokens=md_tok,
        full_axtree_chars=len(full_ax),
        full_axtree_tokens=full_ax_tok,
        scoped_axtree_chars=len(scoped_ax),
        scoped_axtree_tokens=scoped_ax_tok,
        scoped_diff_axtree_chars=len(diff_ax),
        scoped_diff_axtree_tokens=diff_ax_tok,
        markdown_vs_html_savings_pct=_savings(md_tok, html_tok),
        scoped_vs_full_axtree_savings_pct=_savings(scoped_ax_tok, full_ax_tok),
        scoped_diff_vs_html_savings_pct=_savings(diff_ax_tok, html_tok),
        scoped_diff_vs_full_axtree_savings_pct=_savings(diff_ax_tok, full_ax_tok),
    )


def summarize_results(results: list[AxTokenCaseResult]) -> dict[str, Any]:
    tot_html = sum(r.raw_html_tokens for r in results)
    tot_md = sum(r.markdown_tokens for r in results)
    tot_full_ax = sum(r.full_axtree_tokens for r in results)
    tot_scoped_ax = sum(r.scoped_axtree_tokens for r in results)
    tot_diff_ax = sum(r.scoped_diff_axtree_tokens for r in results)

    def _pct(smaller: int, baseline: int) -> float:
        return round((1.0 - (smaller / baseline)) * 100.0, 2) if baseline > 0 else 0.0

    return {
        "schema": SCHEMA_VERSION,
        "measured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platform": platform.platform(),
        "cases_count": len(results),
        "totals": {
            "raw_html_tokens": tot_html,
            "markdown_tokens": tot_md,
            "full_axtree_tokens": tot_full_ax,
            "scoped_axtree_tokens": tot_scoped_ax,
            "scoped_diff_axtree_tokens": tot_diff_ax,
        },
        "aggregate_savings_pct": {
            "markdown_vs_raw_html": _pct(tot_md, tot_html),
            "scoped_axtree_vs_full_axtree": _pct(tot_scoped_ax, tot_full_ax),
            "scoped_diff_axtree_vs_raw_html": _pct(tot_diff_ax, tot_html),
            "scoped_diff_axtree_vs_full_axtree": _pct(tot_diff_ax, tot_full_ax),
            "mean_scoped_diff_vs_full_axtree": (
                round(statistics.mean(r.scoped_diff_vs_full_axtree_savings_pct for r in results), 2)
                if results
                else 0.0
            ),
        },
        "cases": [asdict(r) for r in results],
    }


def render_markdown_report(report: dict[str, Any]) -> str:
    tot = report["totals"]
    sav = report["aggregate_savings_pct"]
    lines: list[str] = [
        "# AXTree Token-Efficiency Benchmark (L7-08)",
        "",
        f"- **Measured**: `{report['measured_at']}` | **Cases**: {report['cases_count']}",
        (
            f"- **Aggregate Tokens**: Raw HTML `{tot['raw_html_tokens']:,}` | "
            f"Markdown `{tot['markdown_tokens']:,}` | Full AXTree `{tot['full_axtree_tokens']:,}` | "
            f"Scoped AXTree `{tot['scoped_axtree_tokens']:,}` | "
            f"Scoped+Diff AXTree `{tot['scoped_diff_axtree_tokens']:,}`"
        ),
        (
            f"- **Token Savings**: Markdown vs HTML `{sav['markdown_vs_raw_html']:.1f}%` | "
            f"Scoped AXTree vs Full AXTree `{sav['scoped_axtree_vs_full_axtree']:.1f}%` | "
            f"Scoped+Diff vs Full AXTree `{sav['scoped_diff_axtree_vs_full_axtree']:.1f}%`"
        ),
        "",
        "## Per-Scenario Token Breakdown",
        "",
        "| Case | Raw HTML (tok) | Markdown (tok) | Full AXTree (tok) | Scoped AXTree (tok) | Scoped+Diff (tok) | Diff vs Full AXTree |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for c in report["cases"]:
        lines.append(
            f"| `{c['id']}` ({c['label']}) | {c['raw_html_tokens']:,} | {c['markdown_tokens']:,} | "
            f"{c['full_axtree_tokens']:,} | {c['scoped_axtree_tokens']:,} | "
            f"{c['scoped_diff_axtree_tokens']:,} | `-{c['scoped_diff_vs_full_axtree_savings_pct']:.1f}%` |"
        )
    lines.append("")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="AXTree Token-Efficiency Benchmark")
    p.add_argument("--cases", default="", help="Optional comma-separated case ID filter")
    p.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path")
    p.add_argument("--md-out", type=Path, default=None, help="Optional Markdown report output path")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    cases = build_axtree_cases()
    if args.cases:
        wanted = {c.strip() for c in args.cases.split(",") if c.strip()}
        cases = [c for c in cases if c.id in wanted]
        if not cases:
            print(f"No cases matched --cases={args.cases}", file=sys.stderr)
            return 2

    results = [evaluate_case(c) for c in cases]
    report = summarize_results(results)
    md = render_markdown_report(report)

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
