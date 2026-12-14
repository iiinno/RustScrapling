# Exa / Firecrawl 7-Axis Comparison Scorecard (`rscr doctor --bench --compare`)

> Roadmap #380 / Issue #394 — Transparent, reproducible rubric for comparing local **RustScrapling (`rscr`)** against hosted web-intelligence APIs (Exa, Tavily, Firecrawl, Bright Data).

## Design Principles

- **Honest verdicts only**: Every axis is rated `winning`, `parity`, or `not_yet_winning` directly from measured `rscr doctor --bench` output and binary-bundled checks. Unmeasured or below-threshold axes are never promoted to `winning`.
- **Strict failure taxonomy (#380)**: HTTP `200` responses with thin bodies (`< min_text_chars`), JS-shell boilerplate (`thin_success`), soft-404 pages (`soft_404`), or CAPTCHA/WAF walls (`bot_wall`) always count as failures, never `ok`.
- **Strict anonymization**: Reports emit only OS/arch, `rscr` version, battery version, browser tier flags, static case IDs, category aggregates, latencies (`stages_ms`), peak RSS, and the 7-axis scorecard — never URLs, IPs, queries, cookies, or page bodies.
- **Backward compatibility**: Omitting `--compare` preserves the exact `rscr doctor --bench` Markdown and JSON schema (`comparison_scorecard` is omitted).

## The 7 Evaluation Axes & Thresholds

| # | Axis | ID | Baseline | Verdict Criteria | Honest Gap / Scope Notes |
|---|---|---|---|---|---|
| 1 | 発見・検索 (Discovery & Search) | `discovery_search` | Exa / Tavily | `parity` when local discovery/JP categories (`jp_news`, `x_search`, `x_trends`, `research_ja`, `research_en`, `official`) achieve `>= 80.0%` pass rate; `not_yet_winning` when below `80.0%` or unmeasured. | Strong on JP freshness (Yahoo Realtime leg) and local `discovery -> fetch -> ledger` pipeline; explicitly notes the English semantic-index gap vs Exa/Tavily when not yet measured/won. |
| 2 | 敵対的ページ取得 (Adversarial Page Fetch) | `adversarial_fetch` | Firecrawl / Bright Data | `parity` when the local `hostile` category achieves `>= 80.0%` pass rate; `not_yet_winning` when `< 80.0%` or not executed. | Hosted residential-IP pools + managed CAPTCHA solvers still outperform local single-IP runs on heavy anti-bot walls. |
| 3 | 速度 (Speed) | `speed` | Exa / Firecrawl API | `winning` when **warm p50 < 1,000 ms** **and** overall battery success rate is `>= 80.0%`; otherwise `not_yet_winning` (including when `--cold-warm false` disables the warm pass). | Evaluates dynamically from `BenchReport` so fast-but-broken runs (e.g., fast `thin_success` or `bot_wall` failures) cannot claim a speed win. |
| 4 | コスト (Cost) | `cost` | Exa / Firecrawl per-request API | `winning` (`$0` marginal API cost, unlimited local runs). | No per-request credit meter or hosted API billing. |
| 5 | プライバシー (Privacy) | `privacy` | Hosted SaaS scrapers | `winning` (`100%` local execution + local `brain`/`ledger` SHA-256 provenance). | Queries, fetched documents, and provenance stay on-device; benchmark output is strictly anonymized. |
| 6 | 配置 (Deployment) | `deployment` | Cloud API + SDK runtime | `winning` (single Rust binary + shared stdio/HTTP MCP server). | Runs on Linux/macOS, Raspberry Pi / ARM Android, or over Tailscale with one MCP server shared across agents. |
| 7 | エージェント適合 (Agent Fit) | `agent_fit` | External docs + unstructured errors | `winning` when `rscr skills get --compact` is `< 1,024` bytes, version-locked to the running `rscr` binary, and paired with typed JSON errors + exit codes; otherwise `parity`. | Measured dynamically from the binary-bundled `core` compact skill at runtime. |

## Reproducible Benchmark Commands

```bash
# Full Cold/Warm battery + 7-axis Markdown scorecard (GitHub-Issue ready)
rscr doctor --bench --compare

# Machine-readable JSON with `comparison_scorecard`
rscr doctor --bench --compare --format json --out bench-compare.json

# Filter specific categories (unrun categories are honestly marked `not_yet_winning`)
rscr doctor --bench --compare --category general_web,jp_news,hostile

# Legacy report without comparison scorecard (100% backward compatible)
rscr doctor --bench
```

## JSON Schema Extension (`--compare`)

When `--compare` is passed, `rscr doctor --bench --compare --format json` adds a top-level `comparison_scorecard` object:

```json
{
  "comparison_scorecard": {
    "roadmap_ref": "#380",
    "summary": {
      "total_axes": 7,
      "winning": 5,
      "parity": 1,
      "not_yet_winning": 1
    },
    "axes": [
      {
        "id": "speed",
        "label_ja": "速度",
        "label_en": "Speed",
        "baseline": "Exa / Firecrawl API",
        "status": "winning",
        "measured": "warm p50 240 ms, ok 6/6 (100.0%)",
        "threshold": "warm p50 < 1,000 ms with >= 80.0% success rate",
        "notes": "Warm p50 is under 1,000 ms with battery success rate preserved (auto / research search-stage target)."
      }
    ]
  }
}
```

## Reporting Guidelines

When posting benchmark results in GitHub Issues or release notes:

1. Include the full anonymized output of `rscr doctor --bench --compare` (do not hand-edit verdicts or strip `not_yet_winning` rows).
2. Always run with `--cold-warm true` (default) so both cold-start and warm-connection latencies are visible.
3. Quote both latency (`warm p50 / p95`) and success rate together; a latency improvement that lowers success rate is a regression, not a win.
4. Keep `not_yet_winning` axes visible as tracked roadmap gaps (for example, English semantic-index parity vs Exa or residential-IP CAPTCHA solving vs Firecrawl/Bright Data) until measured evidence flips them.
