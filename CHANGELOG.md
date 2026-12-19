# Changelog

All notable changes to RustScrapling. Upstream reference: Scrapling v0.5
(`95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`). The former GA acceptance contract
is archived in `docs/archive/GA_GATES.md`.

Releases are cut by pushing a `v<version>` tag that matches the
`rustscrapling-cli` crate version. `.github/workflows/release.yml` then builds
the locked Linux and Windows binaries, runs `scripts/release_smoke.sh` on
Linux, installs both archives with the install scripts, and attaches the
archives (each with its third-party license texts), the CycloneDX SBOM and
`SHA256SUMS` to a draft GitHub release that the owner publishes by hand.

## Unreleased

### Added
- The daemon drives a user-installed Lightpanda first and Chrome behind it when
  `RUSTSCRAPLING_LIGHTPANDA_PATH` is set (D-064).

### Changed
- On Linux a headed Chrome no longer opens a window on the desktop. Set
  `RUSTSCRAPLING_SHOW_BROWSER=1` to see it.
- The daemon's browsers leave a page as soon as its fetch is over, so its scripts and requests no longer use CPU between fetches. The caller does not wait for it. A browser attached with `--cdp-url` keeps its page (D-066).
- An unused headed Chrome is closed after 15 seconds instead of 60. `RUSTSCRAPLING_CHROME_IDLE_SECS` and `RUSTSCRAPLING_BROWSER_IDLE_SECS` still set the time for both headless and headed (D-066).
- With Lightpanda, a page whose text is ready no longer waits as long for slow images or scripts that hold back its `load` event.

### Fixed
- A thin page with a cross-site iframe (an ad, a video, a Turnstile widget) no
  longer holds the content wait for its full 18 s. Chrome reports the end of
  such a frame's request to the frame's own session, so the page's session
  counted it as in flight forever.

## [0.3.0] - 2026-12-15

Full technical analysis and measured benchmarks: [`docs/TECHNICAL_REPORT_v0.3.0.md`](docs/TECHNICAL_REPORT_v0.3.0.md).

### Added
- **Tier 0.5 API Router, Markdown for Agents & Web Standards (PRs #466, #472, #438)**:
  - Added Tier 0.5 API router, Markdown for Agents negotiation, Content Signals / AIPREF support, RFC 9421 Web Bot Auth signing, and `llms.txt` v2 discovery.
  - Added zero-browser Auto-API learning & CDP-to-HTTP playbook synthesizer (`#438`).
- **Tier 1.5 Zero-DOM SSR Hydration (PRs #418, #430, #446, #458)**:
  - Direct zero-DOM structured extraction for Next.js RSC, Nuxt 3, SvelteKit, Remix, Docusaurus, Astro, VitePress/VuePress, and JSON-LD, plus a zero-DOM client redirect fast-path.
- **WCXB 7-Type Adaptive Extraction & 2-Pass `fit_markdown` (PRs #465, #472)**:
  - 7-type document classification with table/code/math fidelity, 2-pass `fit_markdown`, dedicated WCXB & AXTree arenas, and zero-alloc Markdown diffing.
- **Next-Gen Browser Tier: AXTree, Lightpanda 1.0 & RSS-Weighted Daemon (PRs #467, #468, #431, #433, #447, #457)**:
  - CDP-native scoped AXTree snapshots with stable element refs, diff mode, and WebMCP probing (`#467`).
  - Lightpanda 1.0 external CDP backend slot, Obscura Phase B, Chrome isolated-world stealth CDP (`#419`), warm browser context pool with speculative pre-warm (`#431`), and immediate RSS memory-ceiling watchdog eviction (`#447`, `#457`, `#468`).
- **Query-Adaptive TMM+MMR Research Fusion & Conflict Detection (PRs #470, #474, #460, #451, #437, #392)**:
  - Query-adaptive TMM fusion + MMR ranking, adaptive stopping, numeric/date conflict detector, canonical mirror dedup, quorum early-exit search fanout, and inline citation preservation.
  - Relevance-gated authority prior, off-topic metasearch outlier suppression, and zero-alloc English stopword filtering (`#474`).
- **MCP 2026-07-28 Compliance (PRs #471, #410)**:
  - Stateless `discover`, deterministic `tools/list` JSON caching, pre-compiled schemas, zero-copy framing, and complete `ToolAnnotations` (preserving 100% upstream 16-tool parity).
- **Agent Ergonomics, Vertical Sources & Diagnostics (PRs #382, #384, #390, #391, #395, #400, #455, #469)**:
  - HITL auth handoff (`rscr auth handoff`), domain+path `RenderingTypePredictor`, `--token-budget`, structured `ChallengeDiagnostic`, and persistent `0600` `SessionHandoffJar`.
  - Version-locked bundled skills (`rscr skills get --compact`, `960 B`, `#390`), 7-axis Exa/Firecrawl comparison scorecard (`rscr doctor --bench --compare`, `#395`), Yahoo! Realtime Search leg for Japanese X (`#382`), and magic-byte verified image downloads (`rscr source images`, `#391`).

### Changed
- **14-Command Consolidated Acquisition CLI (PRs #441, #442, #462)**:
  - Consolidated 38 top-level commands into 14 focused acquisition commands (`auto`, `research`, `crawl`, `source`, `select`, `extract`, `playbook`, `auth`, `daemon`, `mcp`, `skills`, `install`, `doctor`, `shell`) with a sub-4 ms `--version` startup fast path.
- **Zero-Alloc Hot-Path Overhaul Across All Crates (PRs #398–#409, #414–#417, #420–#428, #444–#450, #456, #459, #461)**:
  - Direct `libxml2` HTML SAX2 streaming, zero-`RefCell` html5ever arena sink, SWAR/LUT HTML escaping, single-pass DOM-to-Markdown, zero-alloc BM25 & WAF scanning, zero-alloc `Retry-After` + sharded AIMD host pacer, and O(1) NetGuard ad-blocking.
  - Eliminated duplicate `aws-lc-sys`/`webpki-roots` dependencies (`#417`) and dropped unused `htmd` (`#409`), keeping `Cargo.lock` at **399 packages**.

### Fixed
- **Loop 8 Real-World Operational Fixes (PR #474)**:
  - Fixed HTTP 200 `Checking your browser - reCAPTCHA` interstitial leaks (NCBI/PMC) in `rustscrapling-fetch::waf` and `research/fetch.rs`.
  - Fixed GitHub Releases HTTP 302 redirect failures in `install.rs::fetch_to_file`, cached failed Obscura auto-installs, and disabled blocking browser auto-installs inside `rscr research`.
  - Stripped `<script>`/`<style>`/`<noscript>`/`<svg>`/`<!-- ... -->` from 4xx/5xx `body_excerpt` and replaced full `conflicts` JSON dumps on `--md` stderr with `conflicts_count` (`-43.1%` R01 T1 output).
- **Exact `libxml2` `HTML_PARSE_NOBLANKS` Table & HTTP/2 `Accept-Encoding` Parity (PRs #416, #426)**:
  - Matched upstream `libxml2` blank-dropping tag table and restored `wreq-util` `emulation-compression` feature.

## [0.2.0] - 2026-12-12

Full technical analysis and measured benchmarks: [`docs/TECHNICAL_REPORT_v0.2.0.md`](docs/TECHNICAL_REPORT_v0.2.0.md).

### Added
- **Login-Free X (Twitter) Serious Research Engine (PRs #371, #372, #373, #374)**:
  - **5-Leg Parallel RustXNG Fan-Out (`--broad`, auto-enabled when `--limit > 10`)** with 10-way concurrent status hydration, precision filters (`--from`, `--until`, `--lang`, `--exclude`, `--posts-only`, `--min-likes`, `--since`, `--sort <relevance|recent|likes|views>`), and compact Markdown summary headers (`posts`, `unique_authors`, `hydrated`, `cache_hits`, `top_likes`).
  - **30-Minute / 500-Entry Atomic Disk Status Cache** (`x_status_cache.json`): warm cache runs cut 30-post `x search --broad` latency from `6.56s -> 1.79s` (**3.66× speedup**, 0 external FxEmbed HTTP calls); fat-LTO Peak RSS **`26.9 MB`** (`-31.4%` vs thin-LTO).
  - **4-Tier Read Ladder & Fast-Paths**: `FxEmbed v2 -> FxEmbed v1 -> X Syndication -> api.vxtwitter.com`, single-call `/2/thread/{id}` unrolling in `rscr x read --unroll`, login-free **`rscr x trends`** (FxEmbed v2 `/2/trends` with empty-200 retry), parallel `tokio::join!` `rscr x profile` (`7.0s -> 2.86s`, `-75.1%` bytes with `--md`), and Nitter fast-skip when local RustXNG is configured.
- **AI Agent Tool-Use Mastery & 10-Loop Engineering (`bench/agent_eval/analyze.py`, `ai_ergonomics.rs`, PRs #372–#374)**:
  - Added 0–100 **Agent Tool-Use Mastery Score** (Pass / Idiomatic / Zero-Waste / Fetch Hygiene / Token Efficiency) + `_safe_domains()` malformed-URL guard.
  - Rewrote compact skill (`rscr skills get --compact`, **`955 B`** `< 1,024 B`): lifted live 3-task X+Web Mastery Score **`62.1 -> 76.4/100`** (`+14.3`), cut duration **`127.8s -> 68.0s`** (`-46.8%`), turns `31 -> 20` (`-35.5%`), `help_exploration` `7 -> 0`, shell pipe hacks `36 -> 15` (`-58.3%`), and reached **`100.0%`** `--md` & idiomatic flag adoption.
- **Protocol Evolution & Stealth Architecture (#287, #293, #303, #308–#314; PRs #344–#348, #352, #355–#359, #361–#362)**:
  - **Rung 0 Auto-API Distiller (#287)** & **HAR-to-API Compiler (#309)**: distills browser XHR/GraphQL exchanges into pure HTTP/2 Rung 0 adapters with secret redaction and schema-drift self-healing.
  - **Transport TLS/HTTP2 Alignment (#312)**, **Persona Consistency Engine (#310)**, and **Trust Warm-up (`--warmup`, #308)**.
  - **Read-Only Auth Vault (#293)** & **Selective Real-Profile Inheritance (`--vault-profile`, #311)** with default-deny guards and zero token exposure to AI agents.
  - **Opt-in Mobile App Client Layer (#313)**, **Mirror & Native Endpoint Router (#303)**, and custom **`fetch_handler` plugin dispatch (#314)**.
- **Omniscient Research Stack (#285, #288, #290–#292, #294, #301, #304–#307; PRs #336–#343, #351, #353–#354, #363)**:
  - **Semantic Web-Git (`rscr ledger`, #288)** with adaptive healing and SHA-256 cryptographic provenance.
  - **Local Research Brain (#291)** opt-in fetch-wired local knowledge base with cache-first hybrid search.
  - **Cross-Document Dossier (`rscr dossier`, #292)** and **Multi-Angle Expansion (`--expand`) + Adversarial Verifier (`rscr verify`, #294)**.
  - **Official & Emerging Source Adapters (#307, #306)**: EDINET, SEC EDGAR, e-Gov, e-Stat, World Bank, Bluesky, Mastodon, public Telegram, Hatena Bookmark, Zenn, note, Substack.
  - **Pure-HTTP YouTube/Podcast Transcript & Chapter Extraction (#305)**, **CDP Chart/Canvas Raw JSON Extractor (#290)**, **Auto-Unfold (`--unfold`, #301)**, **Multilingual Precision Filters (`--langs`/`--since`/`--site`/`--filetype`, #304)**, **JP News Preset (#285)**, and **Reddit JSON/RSS Fast-Path (#85)**.
- **Formal Property-Based & Stateful MBT Verification (`anomalyco/tear`, PRs #370, #372, #373)**:
  - Pinned `tear-pbt` strictly in `[dev-dependencies]` (zero distributed binary footprint) with **12 invariants** covering HTML/PDF extraction, SSRF guards, untrusted boundaries, broad query dedup, cache TTL/eviction caps, and stateful mirror-ladder demotion.

### Changed
- **Full Modular Refactor & Hot-Path Optimization (#350, PRs #364–#369)**: Split monolithic CLI modules (`network.rs`, `research.rs`, `main.rs`, `sources_x.rs`, `sources_reddit.rs`), eliminated silent empty-success paths, unified route consistency (`docs/ROUTE_CONSISTENCY_MATRIX.md`), and published before/after benchmarks (`docs/REFACTOR_350_BENCHMARKS.md`).
- **PDF & Extraction Noise Hardening (PR #372)**: Downweighted repeated PDF running headers (`>=3x`, `<=80` chars), exact duplicates, 1–2 token fragments, and `Key References` / `参考文献` sections; switched `rscr x` JSON output to compact single-line JSON.
- **Production Operations Audit (#96, PR #360)**: Audited live `research-stack` deployment and finalized 60-trial comparison against upstream Scrapling v0.5 (`docs/RESEARCH_OPS_AUDIT_v0.1.4.md`).

## [0.1.4] - 2026-12-09

### Added
- **AI-Native Research-First UX & Loop 6–15 Optimizations (PRs #280, #282)**:
  - **Passage-level `--query` extraction & RFC section matching** (`rustscrapling-extract::outline`): IDF-weighted paragraph ranking with bibliography citation downweighting (`et al.`, `doi:`, `Title. Journal. Month DD, YYYY.`) and RFC section matching in single and batch modes.
  - **Research-first Skill guidance & natural drill-down UX** (`rscr skills get` / `--compact` `< 1,024 B`): guides AI agents through `rscr research` (2–3 focused queries) -> `--stdin --query` batch drill-down -> `--outline` / `--section`, paired with nav-stub filtering, actionable drill-down truncation footers (`[... truncated; drill down: rscr auto "<url>" --query "<terms>" --md]`), and `## More search hits (not fetched)` in `rscr research --md`.
  - **CJK token-aware per-source budget & domain diversity**: 2:1 non-ASCII:ASCII weighting in `to_compact_markdown_capped()` (`--max-chars-per-url 1200`, optional `--max-chars`) plus `select_diverse_urls(..., max_per_host=2)` so multi-source research avoids host clustering.
  - **Auto-formatted SearXNG / RustXNG search JSON**: `rscr auto <search-url> --md` automatically renders `{"results":[...]}` payloads as clean numbered Markdown links.
  - **Extraction & CLI ergonomics**: permalink/heading-anchor/`#cite_note` and Wikipedia `. Retrieved ...` cleanup, `<iframe toc.html>` link discovery, `--fields` + `--max-chars` trimming, and pretty-printed `--help-json`.
  - **Real-world 3-trial RustXNG benchmark (Magpie DeepSeek)**: `962,776 -> 358,003` tokens (**`-62.82%`**), `3/3` PASS, `28` turns (`14` `rscr research` calls, `42/42` `--md`, `27` `--query`), `20` pages across `19` domains, fetch errors `8 -> 1` (`-87.5%`), cost `$0.03196 -> $0.01775` (`-44.5%`).

### Changed
- **Browser Readiness & Settlement Speed (#85, PR #279)**: Layout-free readiness probes and stable-loading early exit in `rustscrapling-browser` to eliminate unnecessary settle waits.
- **Benchmark Harness Refresh (#96, PR #277)**: Refreshed Issue #96 comparison harness and v0.1.3 report.

### Fixed
- **Concurrent Browser Launch Temp-Dir Race (PR #278)**: Prevented temporary profile directory collisions on concurrent browser launches.
- **CLI & CI Stability (PRs #281, #282)**: Updated yanked `serde 1.0.229`, handled `BrokenPipe` cleanly in `--help-json`, restored full exit-code labels in root `--help`, and synced MCP catalog test expectations (`19` tools) across `g02_matrix`, `mcp_command`, and `rustscrapling-mcp/tests/stdio`.

## [0.1.3] - 2026-12-08

### Added
- **AI-Native CLI & Ergonomics Suite (#238, #239, #240, #244–#247, #264–#266; PRs #248–#253, #267–#275)**:
  - Official short CLI alias **`rscr`** (`#239`, PR #248), direct URL shorthand (`rscr <URL>`), `--md`, `-o` / `--out`, `--help-json`, and `rscr skills get --compact` (`#244`, PR #250).
  - Structured typed exit codes (`0` ok, `1` other, `2` args, `3` retryable, `4` blocked, `5` auth, `6` empty) with `retryable`, `suggested_action`, and `suggested_command` metadata (`#245`, PR #253).
  - Progressive output controls (`#246`, PR #251; `#264`, PR #268): shared `rustscrapling-extract::outline` with `--outline` (slug `id`, `~tok` estimate, preview), single & comma-separated multi-section `--section <id1,id2>`, `--fields` (including `final_url`, `markdown`, `text`, and full-HTML nav/TOC `links` aliases), and collision-escaped `--wrap-untrusted`.
  - Multi-URL batch acquisition (`--stdin` / positional URLs with URL deduplication, bounded concurrency, per-domain delay, NDJSON streaming), `--explain` dry-run planner, and `--no-input` non-interactive fail-fast (`#247`, PR #252).
  - MCP **`auto_fetch`** tool (`#265`, PR #270) plus daemon `AuthRelease` IPC, `FetchResult.auth`, and MCP `auth_status` / `auth_request` (`#122`, PRs #233, #258, #263, #269).
  - Reproducible **Agent Evaluation Sandbox & Loop-Engineering Benchmark Harness** (`bench/agent_eval/`, `#266`, PR #267; expanded to `T01`–`T12` with `web_fetch_audit` and `--with-skill` in PRs #273–#275). Full benchmark report in [`docs/AGENT_EVAL_REPORT_v0.1.3.md`](docs/AGENT_EVAL_REPORT_v0.1.3.md).
- **Research & Hedge Benchmarking (#93, #96; PRs #256, #260)**:
  - Added `RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES` toggle with `bench/fair` A/B harness (`#93`, PR #256) and reproducible Scrapling v0.5 research-theme comparison (`#96`, PR #260).

### Changed
- **AI-Native Loop-Engineering Token Optimizations (Loop 1–5, PRs #271–#275)**:
  - Standard suite (`T01`–`T06`): **`77,434 -> 19,108` tokens (`-75.3%`)** (`-61.9%` cold-start), `34 -> 15` turns, `0` fallbacks.
  - Hard/scale suite (`T07`–`T10`): **`50,367 -> 31,292` tokens (`-37.9%`)** (`T09` `-51.8%`, `T10` `-53.8%` via enriched `-o` receipt with `lines`, capped `headings`, and `preview`).
  - Live single-theme deep research (`T11`): **`58,536 -> 24,952` tokens (`-57.4%`)**, fetch errors `2 -> 0`, `5,321.5 -> 2,495.2` tok/page via `--fields url,links` and clean anchor-stripped outline slugs.
  - Live cross-domain ultra-large research (`T12`, 9–10 domains): **`124,852 -> 71,066` tokens (`-43.1%`)**, duplicate fetches `12 -> 7` via batch `--stdin --md --max-chars` fix and batch `output_controls`.
  - Compact `rscr research --md` output (`ProvenanceDocument::to_compact_markdown()`) with text-fingerprint deduplication (full per-block cryptographic provenance preserved in `--format jsonl`).
- **HTTP & Browser Performance (#110, #237; PRs #243, #259)**:
  - Tightened HTTP deadline budget (`#237`, PR #243) and shortened quiet post-load wait on settled embedded-Turnstile pages (`#110`, PR #259).

### Fixed
- **Batch `--stdin --md --max-chars` empty-markdown bug (PR #275)**: Apply `--max-chars` directly to extracted `markdown`/`text` in `compact_batch_result` instead of bounding the raw JSON envelope, preventing `"markdown": ""` on real web pages; wired `output_controls` into batch mode.
- **Security & Extraction Robustness (#235, #236, #261, #85; PRs #241, #242, #255, #257, #262)**:
  - Bumped `serde_json` to `1.0.157` (`RUSTSEC-2026-0649`, PR #255).
  - Fixed multibyte UTF-8 slicing in sanitizer (`#235`, PR #241), Akamai reference block detection (`#236`, PR #242), early detection of unresponsive Obscura CDP during `Page.navigate` (`#85`, PR #257), and cold Cloudflare / headed error handling (`#261`, PR #262).
  - Stripped Markdown anchor-link wrappers inside headings in `rustscrapling-extract::outline` (`# [Title](url#frag)` -> `Title`, PR #274).

## [0.1.2] - 2026-12-05

### Added
- **Static `libxml2 2.14.6` & 4-platform release binaries (#95, PR #228)**:
  - Added `scripts/build_static_libxml2.sh` (pinned SHA-256) eliminating runtime `libxml2.so`, `libz.so`, `libicuuc.so`, and `libicudata.so` dependencies on Linux (`glibc 2.35+` via `ubuntu-22.04`) and macOS, verified by `ldd` / `otool -L` gates.
  - Expanded `.github/workflows/release.yml` to build and test **Linux x86_64**, **Linux arm64**, **macOS arm64**, and **Windows x86_64** archives, plus updated `Dockerfile` to link `libxml2` statically.
- **Installer & CLI UX overhaul (#95, PR #228)**:
  - Updated `scripts/install.sh` and `scripts/install.ps1` with multi-arch detection (`Linux x86_64/arm64`, `macOS arm64`), `--no-browser` (`RUSTSCRAPLING_SKIP_BROWSER=1`), `--with-chrome` (`RUSTSCRAPLING_WITH_CHROME=1`), `--version`, `--dir`, `--help`, and shell-aware (`zsh`/`bash`/`fish`) `PATH` hints.
  - Added `rustscrapling install all` (`Product::All`) to install both Obscura and Chrome for Testing in one command.
  - Centralized `version`, `edition`, `license`, and `repository` in root `Cargo.toml` `[workspace.package]`.
  - Refreshed `README.md`, `docs/README.ja.md`, `docs/STATUS.md`, `SBOM.cdx.json`, and `packaging/{npm,pypi}`.

### Changed
- **Standardized extensions & profiles (#121, PR #230, D-062)**: Playbooks, `--profile low-load|reliability|research`, and `RUSTSCRAPLING_PROXIES` weighted rotation are now standard features; `--limitbreak` gates only `--profile speed` (`obey_robots = false`) and `challenge_hook` plugins.
- **Non-exhaustive public fetch types (#184, PR #227)**: Marked `FetchError` and `FetchResponse` `#[non_exhaustive]` and unified all 62 workspace call sites onto constructor/builder methods (`with_optional_protocol`, `with_kind`, `with_optional_final_url`, `with_optional_deadline`).
- **Modularized `rustscrapling-fetch` (#187, PR #229)**: Split `crates/rustscrapling-fetch/src/lib.rs` (2,289 → 227 lines) into `fetcher_learning.rs`, `fetcher_http.rs`, `fetcher_auto.rs`, and `escalate.rs`.

### Fixed
- **Linux `aarch64` `c_char` portability (#95, PR #228)**: Cast `libxml_backend.rs` buffer pointer via `.cast::<std::ffi::c_char>()` for unsigned `c_char` targets, and skipped Chrome for Testing dry-run on Linux arm64 in `scripts/release_smoke.sh` (no upstream Linux arm64 CfT archive).

## [0.1.1] - 2026-12-05

### Fixed
- **Critical PDF OOM fix (#202)**: Fetching a PDF no longer exhausts memory. In
  0.1.0, the ToUnicode CMap tokenizer stopped advancing on the second `>` of
  `>>` (as in `/CIDSystemInfo << ... >>`, present in almost every PDF) and
  pushed empty tokens until the process was killed; one arXiv PDF reached 19 GB
  RSS. This affected `get`, `auto`, `research`, the daemon, and MCP whenever the
  response was a PDF. Upgrade from 0.1.0.
- **PDF hardening, decryption, and fast-path (#211, #212, #214, #218, #221, #223, #225)**:
  - Hardened PDF parsing against adversarial cycles, bombs, and malformed streams.
  - Added standard security handler R2–R6 decryption for PDFs encrypted with an
    empty user password (e.g. Cabinet Office PDFs), using `aes 0.8` and `md-5 0.10`.
  - Skipped redundant WAF/HTML byte scans and capped `chardetng` probing to
    64 KiB on 2xx `%PDF-` responses (cutting multi-MB daemon PDF fetch latency
    from ~28 s to 2.9–5.5 s).
  - Unified `md` local-file and stdin PDF error kinds with `get`
    (`pdf_encrypted`, `pdf_image_only`, `output_too_large`, `unsupported_content`).
- **Deep HTML safety & encoding (#217, #219, #221)**:
  - Converted `Dom::descendants_or_self` and `sanitize.rs` walks to iterative
    traversal with `MAX_HTML_NESTING_DEPTH = 128` and JSON-LD depth cap 32,
    preventing `SIGABRT` stack overflows on deeply nested HTML.
  - Decoded non-UTF-8 local HTML files and stdin (e.g. Shift-JIS) via
    `decode_body_owned` in `md` and DOM loading.
- **Extraction & CLI truncation (#142, #209, #213, #216, #220, #221, #222, #224, #225)**:
  - Fixed chrome removal emptying the main region (#142, #209).
  - Truncated both `paragraphs` and `headings` arrays alongside `content` under
    `--max-chars` so headline-heavy pages no longer starve `content.text`.
  - Extracted GitHub blob source code from `react-app.embeddedData` (`rawLines`)
    with safe backtick fences (#213).
  - Classified generic empty placeholder mounts with inline scripts and fewer
    than 60 body chars as typed `thin` content (#220).
  - Recovered standalone specification TOC pages (such as the WHATWG HTML
    Standard multipage index and large standalone `<nav>` TOCs) while keeping
    small chrome-only JS app shells `empty` (#123, #224).
- **Daemon, network & stability hardening (#114, #124, #127, #145, #147, #151, #204, #214, #216)**:
  - Base64-encoded `FetchResult.body` (with array backward compatibility) and
    raised daemon reply cap to 48 MiB for large payloads (#204, #214).
  - Added DoH streaming 64 KiB cap, WARC 256 MiB decompression cap, and HTTP/QUIC
    1 MiB initial buffer cap; recorded hedge `attempts`/`tier_attempts` and
    verified timeout slot release (#114, #216).
  - Unified per-stage deadline budgets (#147), post-render browser DOM guards
    (#145), degraded-DNS ladder carry-over (#124), TLS handshake escalation
    (#151), and `--max-chars` envelope compaction (#127).

### Added
- **Opt-in Tier 0 structured extraction, persistent plugin worker & delayed-JS render wait (#98, #105, #107, #115, #215)**:
  - Opt-in `__NEXT_DATA__` / `__NUXT__` / JSON-LD extraction with `articleBody`
    fallback, persistent NDJSON plugin worker pool, and safer delayed-JS render
    stillness waits with trace logging.
- **Playbook alternates, pre-extraction actions, Retry-After AIMD & geo-locale fingerprinting (#132, #133, #134, #137, #199, #200, #203, #205)**:
  - Alternate endpoint fallback and source attribution, cookie-consent dismissal /
    expand / lazy-scroll actions, per-host `Retry-After` + AIMD backoff, and
    aligned HTTP/browser timezone, locale, and `Accept-Language` via offline GeoIP.
- **Release real-URL memory-cap gate (#206)**: Added `scripts/real_url_gate.sh`
  and the `real-urls` job to `.github/workflows/release.yml`.

### Changed
- **Modularization (#208)**: Split 10 monolithic source files across the
  workspace into focused submodules without altering public behavior.

## [0.1.0] - 2026-12-04

### Installation and release packaging (#95, #104)
- `rustscrapling install obscura` installs the pinned Obscura 0.2.7 (Linux
  x86_64/ARM64, macOS, Windows x86_64) after checking its size and SHA-256.
  It is found without `--obscura-path`: `RUSTSCRAPLING_OBSCURA_PATH`, then
  this installation, then `PATH`. A missing browser is a typed error that
  names the command.
- `scripts/install.sh` (Linux x86_64) and `scripts/install.ps1` (Windows
  x86_64) install a release binary without administrator rights, verified
  against `SHA256SUMS`, and then Obscura. They work once a release is
  published.
- Releases include a Windows x86_64 zip; the Windows build now runs on every
  pull request and push to `main`.
- `install --dir` with a relative path records absolute paths, and archives
  that unpack to more than 2 GiB are refused.
- Fixed: the Windows build failed every HTTPS request, because it had no root
  certificates to verify against. It now trusts the Windows certificate store
  and Mozilla's roots (`webpki-root-certs`, CDLA-Permissive-2.0).

### Acquisition, routing, and performance (decisions D-041 to D-060 in `docs/DECISIONS.md`)
- LimitBreak (`extensions/limitbreak/`, migrated from `RustScrapling-LimitBreak` `28619e5`) is now bundled as an opt-in mode, disabled by default with zero overhead when off (#106, #112, #47, #48, D-060). Enable with `--limitbreak` or `RUSTSCRAPLING_LIMITBREAK=1` and select `--profile speed|reliability|low-load|research` across `fetch`, `auto`, `daemon`, `mcp`, `crawl`, and `research`; output JSON records the active state and profile. Playbook matching uses a pre-built index (`PlaybookIndex`), weighted proxy selection and reporting run natively in Rust with `private_file` (`0600`, `O_NOFOLLOW`, under `$XDG_STATE_HOME/limitbreak/` rather than `/tmp`), and `challenge_hook` runs only when a challenge is detected (returning typed errors on failure). `speed`'s `obey_robots = false` applies only when explicitly selected.
- Speculative HTTP + Browser hedged requests (`#93`, `#103`) launch HTTP and
  browser concurrently under a bounded concurrency cap on browser-learned or
  re-probed hosts, returning the first usable result and cancelling the other.
- Obscura is the default browser; Chrome is started only for pages that show
  a Cloudflare challenge, and the headed tier likewise (#56, #71, D-041,
  D-044).
- Typed WAF vendor classification (`#66`, `#118`) identifies `Cloudflare`,
  `DataDome`, `Akamai`, `PerimeterX`, `AwsWaf`, and `Incapsula` on
  `FetchError.waf_vendor` and short-circuits unbypassable non-Cloudflare
  blocks without launching Chrome.
- A Cloudflare clearance that Chrome obtained is replayed over plain HTTP with
  the same user agent (#78, #82, D-049, D-052) and scoped by `(host, egress)`
  with proxy credentials redacted (#69, #119), so changing egress never replays
  a mismatched `cf_clearance` cookie.
- The daemon learns the working tier per host, records per-request outcome
  telemetry with D-041-constrained arm scoring in SQLite (#68, #120), and
  re-probes from HTTP after a restart and every 10 minutes (#79, D-050). It
  prestarts Chrome only when it has already learned a Cloudflare host (#99,
  D-059) and reaps idle browser processes with configurable timeouts and
  `browsers_closed_idle` / `browser_idle_relaunches` status counters (#109,
  #117).
- Browser fetches run in a process pool that is recycled when its memory
  grows (#76, D-047); Chrome stays in its owner's cgroup and exits with it
  (#84, D-053).
- Content waits and navigation readiness: a thin page is read once its content
  appears (#77, D-048); a page reached by solving a challenge is read once it
  is still (#88, D-056), with event-driven solver waits instead of fixed sleeps
  (#99, D-059); and slow synchronous `Page.navigate` calls probe live content
  readiness before timing out (#85, #113). Cold Cloudflare fetches went from
  about 22 s to about 7 s (upstream: 18.5 s on the same page).
- `RUSTSCRAPLING_PUBLIC_ONLY` restricts fetches to public addresses (#58).
- `metadata.language` reports the page language as BCP 47 (#55).
- Published fair benchmark harness and results (`bench/fair`,
  `bench/results/public`, #94, #97, #111: 39 URLs x 8 tools x 5 runs;
  RustScrapling 97.4% cold/warm vs. camoufox 91.3% and upstream
  StealthyFetcher 87.2%) and GitHub Pages site (`site/`, #116).

### Fixed since 2026-11-03
- Solved Cloudflare pages no longer confuse the status and body of a reused
  tab (#64, D-043), and a challenge landing page that only loads Turnstile
  counts as cleared (#86, #87, D-054, D-055).
- The page monitor no longer stops when a child frame or worker detaches,
  which had left warm Chrome tabs without lifecycle events (#89, D-057);
  the solver reads a parsed landing page whose load event never fires
  (#90, D-058).
- The HTTP client no longer adds a referer of its own (#81, D-051).

### Added
- CLI `install`: Chrome for Testing into a per-user directory with pinned
  SHA-256/size verification, staging extraction, `--dry-run`, mirrors and an
  install record used by CLI and MCP (Plan C-05).
- CLI `shell`: interactive console with fetch shortcuts, five-page history,
  selector/extraction commands and the upstream `CurlParser` port
  (`uncurl`/`curl2fetcher`) (Plan C-06).
- CLI `mcp` (stdio MCP server) and daemon-hosted `session` commands keeping
  browser/HTTP sessions alive across CLI processes.
- MCP: exact upstream `tools/list` catalog with outputSchema validation; all
  12 `browser_actions`; upstream-identical ARIA snapshots and `aria-ref`
  targets; Convertor-compatible content (ported markdownify); browser
  fetch/session options; every upstream HTTP request argument and session
  cookie jars.
- Spider: rich requests (method/body/headers/cookies/priority/callback/meta/
  `dont_filter`), `on_error` and `on_scraped_item` hooks, robots pacing,
  AutoThrottle, Retry-After, private replay cache.
- Verification: libFuzzer targets (HTML parsing, selectors, adaptive,
  Markdown), CycloneDX SBOM with license audit, Chrome 153/155/156 E2E matrix
  including headed session reuse, same-machine benchmarks against upstream,
  threat model with regression-test mapping, release smoke script.

### Changed
- Browser launches use upstream's effective arguments (Playwright switches,
  Scrapling `DEFAULT_ARGS` + `STEALTH_ARGS`) with merged feature flags
  (D-010, D-011).
- External CDP endpoints must be loopback or listed in
  `RUSTSCRAPLING_CDP_ALLOWED_HOSTS` (D-012).

### Fixed
- Dropped clicks right after navigation in headed Chrome (PaintHolding).
- Adaptive `relocate` deadlock on a sibling-ratio cache miss (fuzzing).
- CSS selector panic on a trailing backslash escape (fuzzing).
- CI real-Chrome test flake caused by the favicon request (Issue #1).
- State files are read with `O_NOFOLLOW`.
