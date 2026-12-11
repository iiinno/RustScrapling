# Issue #350 Refactor & Optimization Report

- **Date**: 2026-12-11
- **Baseline (`BEFORE`)**: `main` @ `22459e1` (plus installed `v0.1.4` release binary at `/home/inouemasaki/.local/bin/rustscrapling`)
- **Final (`AFTER`)**: `main` @ `bd63125` (after staged PRs `#364`, `#365`, `#366`, `#367`, `#368`)

## 1. Staged PR Series

| Stage | PR | Merge SHA | Scope |
|---|---|---|---|
| PR 1 | #364 | `06e9409` | Unwired bug fixes (`#302` AIMD `Crawl-delay`, `#310` Persona JS init script + vault-persona CDP fingerprint, `#314` `fetch_handler` in `research` & `crawl`, `#303` X syndication token in `mirror_router`, daemon default `DistillStore`/`AdapterStore` + `DISTILL_DIR_ENV` guard) & `docs/ROUTE_CONSISTENCY_MATRIX.md` |
| PR 2 | #365 | `af62128` | Extracted `sources_common.rs` across all 5 `sources_*.rs` adapters (-462 net LOC in site adapters), eliminated silent "empty result as success" paths (EDINET/e-Stat API status checks, Mastodon/Bluesky/Telegram/Hatena/RSS/Redlib/X/Media empty -> exit `6` with `--allow-empty` opt-in), and added 9 `#[ignore]` live smoke tests (`tests/live_sources_smoke.rs`) |
| PR 3a | #366 | `a41d45a` | Removed unused deps (`libc` in `cli`, `serde` dev-dep in `select`), unified `sha2 0.11` / `getrandom 0.4` / `base64 0.23`, extracted `rustscrapling-fetch/src/util.rs`, removed dead code (`ClearanceStore` `#[cfg(test)]`, unused `seqmatch::isbpopular`), eliminated hot-path `Regex::new` in `robots_rule_matches` & `plugins.rs`, replaced 3,526 startup relocations in `ad_domains.rs` with lazy newline-delimited `&str`, and tuned `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`) |
| PR 4b | #367 | `0a5e983` | Pure structural split of `sources_reddit.rs` (3,707 -> 7 submodules) and `sources_x.rs` (3,462 -> 6 submodules) |
| PR 4a | #368 | `bd63125` | Pure structural split of `network.rs` (2,551 -> 7 submodules), `research.rs` (3,188 -> 6 submodules), and `main.rs` (1,710 -> 214 lines + 4 command modules) |

## 2. Measured Before / After Metrics

### Binary Size, Startup, & Memory

| Metric | Before | After (`bd63125`) | Delta / Note |
|---|---|---|---|
| Release binary size (`rustscrapling`) | `39,998,432 B` (`38.15 MiB`, v0.1.4) | `40,887,696 B` (`38.99 MiB`) | `+0.84 MiB (+2.2%)` despite +48 post-v0.1.4 PRs (held flat via LTO + `codegen-units=1` + `strip="symbols"` + `panic="abort"` + `sha2`/`libc`/`ad_domains` cleanup) |
| Cold `--version` startup (7-run median) | `5.63 ms` | `6.90 ms` | Sub-7 ms cold start |
| `rscr skills get --compact` | `969 B` | `969 B` | Under `1,024 B` budget |
| Production daemon RSS (`research-rustscrapling.service`, read-only) | `141.7 MiB` (peak `1.36 GiB` / `5 GiB` cap) | `141.7 MiB` (untouched live service) | Live service left undisturbed |
| `Cargo.lock` packages | `417` | `416` | `-1` (`sha2 0.10.9` fully removed; `getrandom 0.3` dropped from daemon release) |

### Representative URL Fetch Latency (`get --direct --timeout 15 --md`)

| URL | Installed v0.1.4 | After `#350` (`bd63125`) | Delta |
|---|---:|---:|---:|
| `https://example.com` | `101.3 ms` | `69.6 ms` | `-31.3%` |
| `https://httpbin.org/get` | `580.3 ms` | `579.2 ms` | `-0.2%` |
| `https://docs.python.org/3/` | `119.8 ms` | `65.4 ms` | `-45.4%` |

### Hot-File Modularity (LOC Before vs. Max Submodule After)

| File | Before (`22459e1`) | After (`bd63125`) |
|---|---:|---|
| `crates/rustscrapling-cli/src/sources_reddit.rs` | `4,041` | 7 submodules (max `830` lines: `parsers.rs`) |
| `crates/rustscrapling-cli/src/sources_x.rs` | `3,611` | 6 submodules (max `1,487` lines: `commands.rs`) |
| `crates/rustscrapling-cli/src/research.rs` | `2,936` | 6 submodules (max `1,027` lines: `runner.rs`) |
| `crates/rustscrapling-cli/src/network.rs` | `2,436` | 7 submodules (max `989` lines: `execute.rs`) |
| `crates/rustscrapling-cli/src/main.rs` | `1,709` | `214` lines (+ `cli_args.rs`, `mcp_cmd.rs`, `select_cmd.rs`, `admin_cmds.rs`) |

## 3. Acceptance Criteria Checklist (`#350`)

- [x] `sources_*` shared infrastructure consolidated into `sources_common.rs` (#365)
- [x] Complete Route Consistency Matrix in `docs/ROUTE_CONSISTENCY_MATRIX.md` and all unintended unwired paths resolved (#364)
- [x] Silent "empty result as success" paths eliminated across `sources_*` with typed `empty` (exit `6`) and `--allow-empty` opt-in (#365)
- [x] Dead code and unused/duplicate dependencies removed; oversized hot files split by responsibility (#366, #367, #368)
- [x] Before/after measurements for binary size, startup time, daemon memory, and representative URL latency recorded (this document)
- [x] `#[ignore]` live smoke test suite added in `crates/rustscrapling-cli/tests/live_sources_smoke.rs` (#365)
