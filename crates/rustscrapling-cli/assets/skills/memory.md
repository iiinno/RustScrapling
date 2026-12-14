---
name: memory
version: {{VERSION}}
description: Local Research Brain accumulation and recall, Semantic Web-Git Ledger change tracking, and adaptive selector learning.
---

# RustScrapling v{{VERSION}} — Memory, Brain & Ledger Playbook

## Local Research Brain (`brain`)
Use the opt-in Local Research Brain to accumulate, deduplicate, and incrementally recall fetched knowledge across turns and sessions:
- **Offline-first research**: `rscr research "<query>" --use-brain --md` serves fresh cached documents offline and fetches only missing or stale URLs live.
- **Fast local BM25 recall**: `rscr brain search "<query>" [--domain <d>] [--include-stale] --md|--json`.
- **Manual indexing**: `rscr brain index <file|url>` adds local Markdown/HTML notes or URLs directly into the brain index.
- **Hygiene & eviction**: inspect cache footprint with `rscr brain stats`, and prune stale or noisy entries with `rscr brain purge --domain <d>|--topic <t>|--all`.

## Semantic Web-Git Ledger (`ledger`)
Track living web pages (changelogs, pricing, policies, filings) with content-addressed SHA-256 provenance:
- `rscr ledger watch <URL> --id <name> [--css <selector>]` — register a page or region to monitor.
- `rscr ledger sync [--id <name>]` — fetch updates and record immutable commits (with adaptive selector self-healing if minor DOM/class drift occurs).
- `rscr ledger diff <id> --md|--json` — noise-free semantic diff across headings, text blocks, and tables.
- `rscr ledger log <id>` & `rscr ledger verify` — inspect history and cryptographically verify the commit/object chain.

## Adaptive Relocation & Domain Learning
- **Selector resilience**: save element fingerprints with `rscr select <HTML> --css <SEL> --id <ID> --auto-save`, then relocate after layout changes via `rscr relocate <HTML> --id <ID> --report --min-confidence 0.5 --audit-log audit.jsonl`.
- **Portable tier learning**: export/import domain-only routing stats (zero URLs or bodies) via `rscr learning export`, `rscr learning import`, and `rscr learning stats`.
