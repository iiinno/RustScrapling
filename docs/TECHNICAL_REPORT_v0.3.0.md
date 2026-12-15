# RustScrapling v0.3.0 Technical Report

**Release Date:** 2026-12-15 (`v0.2.0` → `v0.3.0`, **87 PRs**, `#376`–`#474`)  
**Scope:** 14-Command Consolidated Acquisition CLI, Tier 0.5/1.5 Zero-DOM Acquisition Stack, WCXB 7-Type Adaptive Extraction & `fit_markdown`, CDP-Native AXTree & Lightpanda 1.0 Support, MCP 2026-07-28, Query-Adaptive TMM+MMR Research Fusion, and Loop 8 Real-World AI Agent Operational Validation.

> **日本語サマリ:** RustScrapling **v0.3.0** は、`v0.2.0` 以降 **87 本の PR（`#376`–`#474`）** にわたる大規模アーキテクチャ刷新を統合したメジャーアップデートです。38 個のトップレベルコマンドを **14 個の取得特化コマンド** へ統合しつつ、**Tier 0.5 API ルータ / Markdown for Agents / RFC 9421 Web Bot Auth**、**Tier 1.5 ゼロ DOM SSR ハイドレーション**（Next.js RSC / Nuxt 3 / SvelteKit / Remix / Astro / Docusaurus / VitePress）、**WCXB 7種適応抽出＋2パス `fit_markdown`**、**CDP ネイティブ AXTree スナップショット＋Lightpanda 1.0 外部 CDP 対応**、**MCP 2026-07-28（ステートレス `discover`・完全 `ToolAnnotations`）**、**クエリ適応 TMM+MMR 融合＆Loop 8 実戦検証（PR #474）** を単一バイナリ（`Cargo.lock` **399 パッケージ**・`libxml2` 静的リンク・`--version` 最小 **`3.31 ms`**）へ凝縮しました。

---

## 1. Executive Summary & Headline Metrics

| Dimension | `v0.2.0` Baseline | `v0.3.0` Measured | Delta / Impact |
| :--- | :--- | :--- | :--- |
| **Top-Level CLI Surface** | 38 commands | **14 acquisition commands** (`#441`, `#442`) | **−63.2% surface area** |
| **Cold-Start Latency (`--version`)** | Unoptimized startup | **`3.31 ms`** min / `4.12 ms` median (`#462`) | **Sub-4 ms startup** |
| **Dependency Footprint (`Cargo.lock`)** | Duplicate crypto/HTML crates | **`399` packages** (dropped `htmd`, `aws-lc-sys`/`webpki-roots` dupes) | **Zero-bloat single binary** |
| **Release Binary Size (fat-LTO, static `libxml2`)** | Static `libxml2 2.14.6` | **`41.02 MiB`** (`43,015,032 B`, zero runtime `.so` deps) | **Self-contained** |
| **Compact Agent Skill (`rscr skills get --compact`)** | `955 B` | **`960 B`** (`< 1,024 B` hard budget, version-locked `#390`) | **Under 1 KB** |
| **Loop 8 Live Agent Eval — Duration (3-task RustXNG)** | `100.42s` (Cycle 1) | **`84.64s`** (Cycle 2, 3/3 PASS) | **−15.7% wall-clock** |
| **Loop 8 Live Agent Eval — Cost & Token Efficiency** | `\$0.01014` / `8,268.1` tok/page | **`\$0.00832`** / **`6,886.0`** tok/page (25 pages, 20 domains) | **−18.0% cost / −16.7% tok/page** |
| **Loop 8 Live Agent Eval — Research Output & Leaks** | `10,280 B` R01 T1 / reCAPTCHA leaks | **`5,845 B`** R01 T1 / **`0`** HTTP 200 reCAPTCHA leaks / **`0`** Obscura stalls | **−43.1% output bloat** |
| **Upstream Scrapling v0.5 Parity** | 16 MCP tools / 12 actions / 3,526 ad domains | **100% PASS** (`0` static diffs, `3,526` ad domains matched) | **Full parity preserved** |

---

## 2. 14-Command Consolidated CLI & Agent Ergonomics (#441, #442, #400, #462, #469)

`v0.3.0` streamlines 38 sprawling top-level subcommands into **14 purpose-built acquisition commands** grouped cleanly in `rscr --help`:

- **Fetch & Research**: `auto`, `research`, `crawl`, `source` (`x`, `reddit`, `social`, `media`, `images`, `official`)
- **Extract, Select & Playbooks**: `select` (`similar`, `relocate`, `selector-gen`), `extract`, `playbook` (`distill`, `adapter`, `list`, `run`)
- **Auth & Daemon**: `auth` (`login`, `handoff`, `grant`, `vault`), `daemon` (`start`, `stop`, `status`, `session`, `network`, `learning`)
- **AI, Setup & Diagnostics**: `mcp`, `skills`, `install`, `doctor` (`--bench`, `--compare`, `persona`), `shell`

Key ergonomic upgrades:
- **HITL Auth Handoff (`rscr auth handoff`) & `--token-budget` (`#469`)**: Guided human-in-the-loop authentication flow and explicit token budget enforcement alongside `RenderingTypePredictor` (domain + path tier prediction).
- **Version-Locked Bundled Skills (`#390`)**: `rscr skills get --compact` (`960 B`) with progressive disclosure, safe install, and diff.
- **Copy-Paste Error Recovery & CLI Fast Path (`#400`, `#462`)**: Actionable recovery hints, smart Markdown truncation, TTY/color polish, and sub-4 ms `--version` startup.
- **7-Axis Exa / Firecrawl Comparison Scorecard (`rscr doctor --bench --compare`, `#395`)**: Transparent, anonymized local-vs-hosted scorecard across Discovery, Adversarial Fetch, Speed, Cost, Privacy, Deployment, and Agent Fit (`docs/BENCHMARK_COMPARISON.md`).

---

## 3. Tier 0.5 & Tier 1.5 Zero-DOM Acquisition Architecture (#466, #418, #430, #446, #458, #438)

Rather than launching a browser whenever HTML looks thin, `v0.3.0` resolves modern web applications **before DOM or browser startup**:

1. **Tier 0.5 API Router & Agent-Web Standards (`#466`, `#472`)**:
   - Native **Markdown for Agents** negotiation, **Content Signals / AIPREF** respect, **RFC 9421 Web Bot Auth** signing support, and **`llms.txt` v2** discovery.
   - **Zero-Browser Auto-API Learning & CDP-to-HTTP Playbook Synthesizer (`#438`)**: Automatically captures API endpoints and promotes them to pure HTTP playbooks.
2. **Tier 1.5 Zero-DOM SSR Hydration (`#418`, `#430`, `#446`, `#458`)**:
   - Extracts clean structured content directly from embedded payloads without spinning up a browser across **Next.js RSC**, **Nuxt 3**, **SvelteKit**, **Remix**, **Docusaurus**, **Astro**, **VitePress / VuePress**, and **JSON-LD**, plus a zero-DOM client redirect fast-path.
3. **Transport Coherence & Session Persistence (`#432`, `#455`, `#456`, `#445`, `#403`)**:
   - Unified TLS–Chrome fingerprint coherence (`Arc<CoherentFingerprintProfile>`), persistent `0600` **`SessionHandoffJar`**, structured **`ChallengeDiagnostic`**, zero-alloc `Retry-After` + sharded AIMD host pacer, and zero-copy UTF-8/BOM decoding.

---

## 4. WCXB 7-Type Adaptive Extraction & Zero-Alloc Hot Paths (#465, #472, #461, #449, #407–#409, #398)

Every layer of the DOM, selector, and extraction pipeline was profiled and rewritten for minimal allocations:

- **WCXB 7-Type Adaptive Routing & 2-Pass `fit_markdown` (`#465`, `#472`)**: Classifies pages across 7 document archetypes with high-fidelity table, code-block, and math preservation, backed by dedicated **WCXB & AXTree arenas** and zero-alloc Markdown diffing.
- **Direct `libxml2` SAX2 Streaming & Zero-`RefCell` Arena (`#408`, `#416`, `#398`)**: Eliminated intermediate DOM overhead, matched `libxml2`'s exact `HTML_PARSE_NOBLANKS` blank-dropping table, and dropped the unused `htmd` crate (`#409`).
- **SWAR/LUT Escaping & Single-Pass DOM-to-Markdown (`#461`, `#449`, `#407`, `#401`, `#399`)**: SWAR HTML escaping, zero-alloc BM25/corpus tokenization, bounded TLS selector caches, and branch-and-bound adaptive `SequenceMatcher`.

---

## 5. Next-Gen Browser Tier: AXTree, Lightpanda 1.0 & RSS-Weighted Daemon (#467, #468, #454, #457, #447, #431)

- **CDP-Native Scoped AXTree Snapshot (`#467`)**: Structured accessibility-tree snapshots with stable element refs, diff mode, and WebMCP probing for agentic browser interaction.
- **Lightpanda 1.0 External CDP & Obscura Phase B (`#468`, `#454`)**: Added an external Lightpanda 1.0 CDP backend slot, gated Obscura default fallback cleanly behind explicit opt-in where appropriate, and isolated Chrome stealth via isolated-world CDP (`#419`, `#433`).
- **RSS-Weighted Context Pool & Immediate Watchdog Eviction (`#468`, `#457`, `#447`, `#431`, `#444`)**: Warm browser context pool with speculative pre-warm, pooled zero-copy IPC framing, Chrome launch RSS diet, and an RSS memory-ceiling watchdog that evicts bloated contexts immediately.

---

## 6. Research Engine, Vertical Sources & MCP 2026-07-28 (#470, #471, #474, #460, #451, #382, #391)

- **Query-Adaptive TMM Fusion + MMR & Conflict Detection (`#470`, `#451`, `#437`, `#460`)**: Replaced static rank blending with query-adaptive TMM fusion + Maximal Marginal Relevance (MMR), adaptive stopping, numeric/date conflict detection, canonical mirror deduplication, quorum early-exit search fanout (`#392`), and inline citation preservation.
- **MCP 2026-07-28 Compliance (`#471`, `#410`)**: Stateless `discover`, deterministic `tools/list` JSON caching, pre-compiled schemas, zero-copy framing, and complete `ToolAnnotations` while preserving 100% upstream 16-tool parity.
- **Vertical Source Upgrades (`#382`, `#391`, `#406`, `#412`, `#450`)**: Added **Yahoo! Realtime Search** leg for Japanese X search/profile/trends, magic-byte verified image downloads with content-hash provenance (`rscr source images`), and zero-DOM fast paths for social/tech-news feeds.

---

## 7. Loop 8 Real-World Operational Validation (`mini-swe-agent` + DeepSeek × RustXNG, PR #474)

To validate `v0.3.0` end-to-end under realistic AI research workloads, we ran **3 closed-loop cycles** of a bilingual live research suite (`R01_jp_solid_state_battery`, `R02_en_wasi_component_model`, `R03_jp_caffeine_sleep_guidelines`) inside the Docker `mini-swe-agent` sandbox (`openai/auto/deepseek-v4.1-flash-1017`, `--with-skill`, local RustXNG).

| Cycle | Focus | Pass | Mastery | Total Tokens (Cached) | Duration | Cost | Unique Pages (Domains) | Key Operational Win |
| :--- | :--- | :---: | :---: | ---: | ---: | ---: | :---: | :--- |
| **Cycle 1** | Baseline (`ecf3ce4`) | 3/3 | `66.0` | 165,363 (109,440) | `100.42s` | `\$0.01014` | 20 (16) | Surfaced 6 real-world bugs in raw traces |
| **Cycle 2** | Relevance Gate + Failure Cache + Clean Excerpt | 3/3 | **`69.1`** (+3.1) | 172,149 (131,328) | **`84.64s`** (**−15.7%**) | **`\$0.00832`** (**−18.0%**) | **25 (20)** | **−16.7% tok/page** (`8,268 → 6,886`) |
| **Cycle 3** | 302 Fix + Non-Blocking Research + HTTP 200 WAF + Compact Stderr | 3/3 | Verified | 285,492 (235,008) | `143.04s`* | `\$0.01172` | Verified | **`0` reCAPTCHA leaks**, **`0` Obscura stalls**, `R01` T1 **−43.1%** (`10,280 → 5,845 B`) |

*\*Cycle 3 `R03` included a one-time ~25–30s Obscura v0.2.8 download inside the ephemeral container after fixing the GitHub Releases HTTP 302 redirect bug.*

### Concrete Production Bugs Eliminated in Loop 8 (PR #474)
1. **Off-Topic High-Authority Outliers**: Gated positive `authority_prior` by `sqrt(lex_tmm / max_lex_tmm)`, suppressed single-term/low-coverage outliers, and added zero-alloc English stopword filtering in BM25 tokenization.
2. **HTTP 200 `Checking your browser - reCAPTCHA` Leaks (NCBI/PMC)**: Added interstitial detection in `rustscrapling-fetch::waf` and wired `classify_challenge` skip checks into `research/fetch.rs`.
3. **GitHub Releases HTTP 302 Failure & Research Tier Stalls**: Enabled `wreq::redirect::Policy::limited(10)` in `install.rs::fetch_to_file`, cached failed `AutoInstallObscuraBackend` attempts with unique PID+seq temp dirs, and set `disable_auto_install = true` inside `rscr research`.
4. **4xx/5xx `body_excerpt` & `--md` Stderr Bloat**: Stripped `<script>`/`<style>`/`<noscript>`/`<svg>`/`<!-- ... -->` from error excerpts and replaced raw `conflicts` JSON dumps on stderr in `--format md` with `summary["conflicts_count"]`.

---

## 8. Verification & Reproducibility

`v0.3.0` ships four zero-dependency static-`libxml2` release archives (`linux-x86_64`, `linux-aarch64`, `darwin-aarch64`, `windows-x86_64`) with CycloneDX `SBOM.cdx.json` and `SHA256SUMS`. Every release candidate passes:
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings)
- Full workspace unit & integration tests (including all 14 `research_cli` tests, 46 `research::` unit tests, 203 `rustscrapling-fetch` unit tests, and 12 `tear-pbt` invariants)
- Upstream Scrapling v0.5 parity oracles (`oracle/audit_parity.py --check`, `oracle/ad_domains_oracle.py`) and CLI/README schema verification (`scripts/check_docs_cli_schema.py`)
