---
name: sources
version: {{VERSION}}
description: X / Yahoo! Realtime, Reddit, official filings/stats, and media source playbooks with honest failure handling.
---

# RustScrapling v{{VERSION}} — Sources & Failure Playbook

## X (Twitter) & Yahoo! Realtime (Login-Free)
- **Bulk search**: `rscr x search "<query>" --broad --posts-only --limit 25 --sort likes --md`
  - Uses parallel RustXNG fan-out + 30-min disk hydration cache and Yahoo! Realtime X fallback/signals for fresh/Japanese posts; auto-enables `--broad` when `--limit > 10`.
  - Filters: `--from @handle`, `--since YYYY-MM-DD`, `--until YYYY-MM-DD`, `--lang <code>`, `--exclude <word>`, `--min-likes <N>`, `--sort relevance|recent|likes|views`.
- **Profiles, threads & replies**:
  - `rscr x profile <handle> --md` — profile metadata + hydrated timeline.
  - `rscr x read <url|id> --unroll --md` — single-call thread unroll with parent-walk and multi-tier (`vxtwitter`) fallback.
  - `rscr x comments <url|id> --count 20 --md` — cursor-paginated replies.
  - `rscr x trends --limit 20 --md` — current trending topics.

## Reddit Recovery Ladder
- Use `rscr reddit` subcommands for subreddits, posts, and comment trees — automatically follows the JSON/old-Reddit/browser recovery ladder with playbook alternates and SPA early-ready handling when standard endpoints throttle.
- Prefer `--md` and `--max-chars N` to keep deep comment threads within context budget.

## Official, Social & Media Sources
- **Primary official data**: `rscr official <edgar|egov|worldbank|edinet|estat> ... --md|--csv` for SEC filings, Japanese e-Gov laws, World Bank indicators, EDINET disclosures, and e-Stat statistics.
- **Cross-platform social & media**: `rscr social ... --md` and `rscr media ... --md` for structured social/media metadata without brittle ad-hoc scraping.

## Honest Failure Handling
- Always inspect structured stderr errors (`kind`, `retryable`, `suggested_action`) and partial-result warnings.
- Never extrapolate, fabricate, or backfill posts, metrics, or quotes when a source returns `source_refused`, `waf_blocked`, `auth_required`, or `empty_render`.
- Report exactly which source failed and why, then pivot to a verified primary source (`rscr official`, `rscr research`, or `rscr stealth`) rather than looping endlessly on a blocked endpoint.
