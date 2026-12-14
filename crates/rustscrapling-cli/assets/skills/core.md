---
name: core
version: {{VERSION}}
aliases: [rustscrapling, rscr]
description: Core RustScrapling CLI entrypoint — route selection, failure classification & recovery, compact output flags, and progressive skill disclosure.
---

# RustScrapling CLI (`rscr`) v{{VERSION}} — Core Skill

Both `rustscrapling` and the short alias `rscr` behave identically.

## Route Selection
- **Topic research (default for open questions)**: `rscr research "<query>" --max-urls 6 --md` (reads `$RUSTXNG_ENDPOINT`, searches, fetches in parallel, deduplicates, and prints cited Markdown).
- **Single URL (recommended default)**: `rscr <URL> --md` (shorthand for `rscr auto <URL> --format md` — escalates HTTP -> browser automatically when needed).
- **HTTP-only (fastest static pages/APIs)**: `rscr get <URL> --md` or `--format json`.
- **Headless browser (JS/SPA/WAF)**: `rscr fetch <URL> --md` (Obscura by default) or `rscr stealth <URL> --md` (stealth browser for WAF challenges).
- **Batch drill-down**: `printf '%s\n' U1 U2 | rscr auto --stdin --query "<2-4 terms>" --md --max-chars 1500`.
- **Long docs / RFCs**: `rscr auto <URL> --outline --md` then `--section <slug1,slug2> --md`, or `--query "<terms>" --md`.
- **Firecrawl-compatible scrape / safe HTML**: `rscr scrape <URL>` and `rscr md <HTML_FILE|URL> --md` (strips invisible prompt-injection text automatically).

## Compact Output & Token Discipline
- Prefer `--md` and `--max-chars N` (or `-o FILE` for a compact JSON receipt) instead of piping through `head`, `tail`, `grep`, `jq`, or Python.
- Never re-fetch a URL already retrieved in the current session.
- Inspect exact command schemas at any time with `rscr <cmd> --help-json` or `rscr --help-json`.

## Failure Classification & Recovery
Errors emit `schema_version: 1` JSON on stderr with `kind`, `retryable`, `suggested_action`, and optional secret-free `suggested_command`.
- Exit `0`: success.
- Exit `1`: general/unclassified error.
- Exit `2`: `invalid_arguments` / bad request — fix flags using `rscr <cmd> --help-json`.
- Exit `3`: transient/retryable (`timeout`, network, 5xx) — retry once with `--timeout` or alternate source.
- Exit `4`: `waf_blocked` / `source_refused` — escalate to `rscr stealth <URL> --md` or pivot to an alternative primary source; never fabricate blocked content.
- Exit `5`: `auth_required` — use `rscr auth status` / `rscr auth login` or switch to login-free sources (`rscr x`, `rscr official`).
- Exit `6`: `empty_render` — retry with `rscr fetch <URL> --md` or inspect `--explain`.

## Progressive Skill Disclosure
Load deeper topic playbooks on demand:
- `rscr skills list` — list bundled skills, versions, byte sizes, and SHA-256 hashes.
- `rscr skills get research` — autonomous multi-step research loop, `stages_ms` / `doctor --bench`, citations & WARC provenance.
- `rscr skills get memory` — Local Research Brain (`brain`), Semantic Web-Git (`ledger`), and adaptive relocation.
- `rscr skills get sources` — X / Yahoo! Realtime, Reddit, official filings/stats, and honest failure handling.
- `rscr skills install [--dir <path>]` & `rscr skills diff [--dir <path>]` — export and compare local editable copies safely.
