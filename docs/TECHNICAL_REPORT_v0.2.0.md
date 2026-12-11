# RustScrapling v0.2.0 Technical Report

**Release Date:** 2026-12-12 (`main` @ `5cc8f7d` → `v0.2.0`)  
**Scope:** Login-Free X Serious Research Engine, AI Agent Tool-Use Mastery (10-Loop Engineering), Rung 0 Protocol Distillation & Stealth Architecture, Omniscient Research Stack, and `anomalyco/tear` Formal Invariant Verification.

> **日本語サマリ:** RustScrapling v0.2.0 は、**ログイン不要の X (Twitter) 本格リサーチエンジン**（5並列 RustXNG ファンアウト・30分ディスクキャッシュで **3.66倍高速化**・fat-LTO Peak RSS **26.9 MB**）と、**AIエージェント自身のツール習熟度（Agent Tool-Use Mastery）** を実測・最適化する10ループエンジニアリング（Mastery **`62.1 → 76.4/100`**、所要時間 **`-46.8%`**、ターン数 **`-35.5%`**、`--md` 採用率 **`100%`**、`955 B` スキル）を軸に、20件以上の基盤 Issue（Auto-API Distiller / HAR-to-API、TLS/HTTP2 輸送層整合、Persona 一貫性、Read-Only Auth Vault、実プロファイル継承、アプリクライアント層、Semantic Web-Git、Local Research Brain、Cross-Document Dossier、`rscr verify`、公的統計・新興SNS・動画字幕・Canvas グラフ抽出、`tear-pbt` 12本不変条件テスト、`#350` 全面リファクタ）を単一バイナリへ統合したメジャーマイルストーンです。

---

## 1. Executive Summary & Headline Metrics

| Dimension | Before (`v0.1.4` / Baseline) | `v0.2.0` Measured | Delta |
| :--- | :--- | :--- | :--- |
| **X Bulk Search (`--broad --limit 30`, warm cache)** | Cold `6.56s` (30 posts, 26 authors) | Warm **`1.79s`** (`cache_hits: 34`, 0 external HTTP) | **3.66× faster** |
| **X Bulk Search Peak RSS (fat-LTO Release)** | `39.2 MB` (thin-LTO) | **`26.9 MB`** (fat-LTO, `30/30` hydrated) | **−31.4% RSS** |
| **X Profile (`rscr x profile --md`)** | `7,024 ms` / `7,680 B` JSON (L1) | **`2,855 ms`** / **`1,912 B`** `--md` | **−59.4% time / −75.1% bytes** |
| **AI Agent Mastery Score (3-task live X+Web)** | `62.1 / 100` (Loop 6) | **`76.4 / 100`** (Loop 9–10) | **+14.3 pts** |
| **End-to-End Live Agent Duration** | `127.82s` (31 turns, 6 wasted) | **`68.01s`** (20 turns, 1 wasted) | **−46.8% time / −35.5% turns** |
| **Agent `--md` & Idiomatic Flag Adoption** | `59.5%` / `71.4%` (`help` 7×, pipes 36×) | **`100.0%` / `100.0%`** (`help` 0×, pipes 15×) | **+40.5% / −58.3% pipes** |
| **Compact Agent Skill Size (`rscr skills get --compact`)** | `989 B` | **`955 B`** (`< 1,024 B` hard budget) | **−34 B** |
| **Formal PBT / Stateful MBT Invariants (`tear-pbt`)** | 0 | **12 / 12 PASS** (`[dev-dependencies]` only) | **Zero binary bloat** |
| **Production Stack Audit (`#96`, 12 URLs × 5 tools)** | Scrapling `StealthyFetcher`: 8/12, p50 `8.24s` | `rustscrapling_auto_md`: **12/12 (100%)**, p50 **`0.43s`** | **+33.3% pass / 19× faster p50** |

---

## 2. Flagship: Login-Free X Serious Research Engine (PRs #371–#374)

Modern X (Twitter) research typically breaks on login walls, rate-limited APIs, or dead public Nitter instances. `v0.2.0` turns `rscr x` into a resilient, zero-login research pipeline backed by local SearXNG/RustXNG discovery and a 4-tier hydration ladder:

```text
rscr x search "<query>" --broad --posts-only --limit 30 --sort likes --md
   │
   ├─► 5-Leg Parallel RustXNG Fan-Out (deduplicated status ID discovery, Nitter fast-skip)
   │
   ├─► Atomic 30-min / 500-entry Disk Status Cache (x_status_cache.json)
   │      └─► Warm cache hit: 0 external HTTP requests (6.56s → 1.79s, 3.66× speedup)
   │
   └─► 10-Way Concurrent 4-Tier Read Ladder (on cache miss)
          1. FxEmbed v2 (/2/status)
          2. FxEmbed v1
          3. X Syndication CDN
          4. api.vxtwitter.com (app UA RustScrapling/0.2.0)
```

### Key Capabilities Shipped
- **High-Volume Discovery & Precision Filtering (`--broad`, `--from`, `--until`, `--lang`, `--exclude`, `--posts-only`, `--min-likes`, `--since`, `--sort <relevance|recent|likes|views>`)**: Auto-enables 5-leg fan-out when `--limit > 10`. Compact Markdown outputs prepend a telemetry summary (`posts`, `unique_authors`, `hydrated`, `cache_hits`, `top_likes`).
- **Real-Time Trends (`rscr x trends`)**: Login-free trend discovery via FxEmbed v2 `/2/trends` with automatic 250ms retry on empty upstream guest-token 200 responses and typed `empty` error handling.
- **Single-Call Thread Unrolling (`rscr x read <url> --unroll`)**: Queries `/2/thread/{id}` in a single HTTP request, falling back to cycle-safe `in_reply_to_id` parent walking only when needed.
- **Parallel Profile Hydration (`rscr x profile <handle>`)**: Races FxEmbed v1 user metadata, v2 profile, and local search hydration concurrently via `tokio::join!` (`7,024 ms → 2,855 ms`, `-75.1%` stdout bytes with `--md`).
- **Nitter Fast-Skip**: When a local RustXNG/SearXNG endpoint is configured and `--nitter-instances` is omitted, slow/bot-walled public Nitter mirrors are bypassed immediately.

---

## 3. 10-Loop Engineering & AI Agent Tool-Use Mastery

Rather than optimizing synthetic microbenchmarks in isolation, `v0.2.0` underwent **10 consecutive closed-loop engineering cycles** (`measure → diagnose → patch → re-measure`) inside the Docker `mini-swe-agent` sandbox using Magpie DeepSeek (`openai/auto/deepseek-v4.1-flash-1017`) against live web pages and local RustXNG (`http://127.0.0.1:19104/search`).

### 3.1 Loops 1–5: Cross-Domain Live Research (Health PDF + WebGPU Spec + X)
- **Fixes driven by real traces**: Scoped `--posts-only` local X queries to `site:x.com "status" <query>` (fixing Japanese single-word `RC=6` failures), added 500ms Nitter race grace window (`7.1s → 2.3s`), switched `rscr x` JSON to compact single-line JSON, and hardened `rustscrapling-extract` against MHLW PDF running headers (`"2023"` repeated 25+ times → downweighted `0.05×`) and `Key References` / `参考文献` sections.
- **Result (15/15 PASS, 0 non-`rscr` fallbacks)**: Cost `-17.8%` (`$0.00569 → $0.00468`), X task duration `-47.0%` (`22.29s → 11.81s`), prompt cache hit rate `42.8% → 70.0%`.

### 3.2 Loops 6–10: Serious X + Cross-Web Mastery Suite (`/tmp/x_serious_eval_tasks.toml`)
In Loop 6, we added a **0–100 Agent Tool-Use Mastery Score** to `bench/agent_eval/analyze.py` measuring five axes: Pass Rate (30), Idiomatic Flag Usage (25), Zero-Waste Discipline (20), Fetch Hygiene (15), and Token Efficiency (10). Tasks deliberately omitted all CLI flags to test autonomous agent mastery.

| Loop | Changes | Pass | Mastery (/100) | Total Tokens | Turns (Wasted) | Duration | Cost | `--md` / Pipe Hacks |
| :--- | :--- | :---: | :---: | ---: | :---: | ---: | ---: | :---: |
| **Loop 6** | Baseline (`ea0e0fd`) + Mastery telemetry | 3/3 | **62.1** | 234,311 | 31 (6) | 127.82s | \$0.00994 | 59.5% / 36 |
| **Loop 7** | 5-leg fan-out + filters + disk cache + `vxtwitter` | 3/3 | **72.9** (+10.8) | **175,390** (-25.2%) | 23 (2) | 85.22s (-33.3%) | **\$0.00878** | 92.6% / 22 |
| **Loop 8** | `x trends` + `/2/thread` unroll + Nitter fast-skip | 3/3 | **70.9** (+8.8) | **175,091** (-25.3%) | 23 (2) | 98.04s (-23.3%) | \$0.00905 | 85.7% / 18 |
| **Loop 9** | `955 B` X Mastery compact skill (`ai_ergonomics.rs`) | 3/3 | **76.4** (+14.3) | 188,748 (-19.5%) | **20 (1)** (-35.5%) | **68.01s** (-46.8%) | \$0.00970 | **100.0%** / **15** |
| **Loop 10** | Caught `--max-chars 4000` skill regression → hotfix PR #374 | 2/3→Fixed | 43.3→`955 B` restored | — | — | — | — | `_safe_domains()` guard |

**Key Engineering Lesson (Loop 10 Regression Catch):** Adding `--max-chars 4000` to the `x search` example in `SKILL.md` truncated bulk `--limit 25` outputs mid-stream and caused the LLM to erroneously pass `--max-chars` to `rscr research` (which takes `--max-chars-per-url`). Reverting that single flag in PR #374 restored the proven `955 B` Loop 9 skill and proved why empirical agent-in-the-loop regression testing is essential.

---

## 4. Protocol Evolution & Stealth Architecture (#287, #293, #303, #308–#314)

`v0.2.0` extends RustScrapling's signature escalation ladder both **below HTTP** (Rung 0 API distillation) and **across protocol/identity layers**:

- **Rung 0 — Auto-API Distiller (#287) & HAR-to-API Compiler (#309)**: Captures XHR/Fetch/GraphQL traffic from browser sessions, scores JSON responses against DOM/query targets, redacts secrets/JWTs/CSRF tokens, and compiles them into pure HTTP/2 Rung 0 adapters with automatic schema-drift detection and self-healing fallback.
- **Transport & Persona Alignment (#312, #310, #308)**: Aligns TLS fingerprints and HTTP/2 frame behavior with the declared browser identity, enforces cross-layer Persona coherence with self-diagnostics, and adds opt-in multi-hop session trust warm-up (`--warmup`).
- **Read-Only Auth Vault (#293) & Selective Profile Inheritance (#311)**: Encrypted read-only login vault that never exposes raw tokens/cookies to AI agents, paired with default-deny selective real-browser profile inheritance (`--vault-profile`) and persona binding.
- **App Client Layer (#313), Mirror Router (#303) & `fetch_handler` (#314)**: Opt-in mobile app client layer with secret isolation, automatic mirror/native endpoint routing (X / Reddit / HN / arXiv / GitHub), and custom per-domain `fetch_handler` plugin dispatch.

---

## 5. Omniscient Research Stack (#285, #288, #290–#292, #294, #301, #304–#307)

- **Semantic Web-Git (#288, `rscr ledger`)**: Tracks semantic-level webpage changes with adaptive selector healing and SHA-256 cryptographic provenance.
- **Local Research Brain (#291)**: Opt-in local knowledge base directly wired to fetches for cache-first hybrid research.
- **Cross-Document Dossier (#292, `rscr dossier`) & Adversarial Verifier (#294, `--expand` / `rscr verify`)**: Compresses dozens of parallel pages into a deduplicated dossier and runs multi-angle query expansion plus counter-evidence hunting.
- **Official & Emerging Primary Source Adapters (#307, #306)**: Login-free adapters for EDINET, SEC EDGAR, e-Gov, e-Stat, World Bank, Bluesky, Mastodon, public Telegram channels, Hatena Bookmark comments, Zenn, note, and Substack.
- **Media Transcripts (#305) & Chart/Canvas Extractor (#290)**: Pure-HTTP YouTube/Podcast transcript & chapter extraction plus direct CDP JSON extraction of chart/canvas raw datasets.
- **Multilingual Precision Filters (#304), Auto-Unfold (#301), JP News Preset (#285) & Reddit Fast-Path (#85)**: `--langs`, `--since`, `--site`, `--filetype`, `--unfold`, resilient Japanese news timeouts/redirects, and JSON/RSS fast-path before browser escalation.

---

## 6. Formal Verification (`anomalyco/tear`) & Modular Refactor (#370, #350, #96)

- **`tear-pbt` Property-Based & Stateful MBT Testing (#370, #372, #373)**: Pinned strictly in `[dev-dependencies]` (zero runtime binary footprint). Verifies **12 invariants** across HTML/PDF extraction (`tear_pbt_extract.rs`: 6 tests) and CLI mirror-ladder/security boundaries (`tear_pbt_tests.rs`: 6 tests), including SSRF blocking, untrusted-wrapper escape immunity, deduplicated broad queries, cache TTL/eviction caps, and stateful mirror demotion.
  - *Planted-Bug Shrink Proof*: Temporarily removing the demotion guard in `apply_probe_success` was caught in **36 trials (0.01s)** and automatically shrunk from **66 atoms → 2 steps (11 atoms)** (`[ProbeBotWall, ProbeSuccess]`) with deterministic replay token support.
- **Full Modular Refactor (#350, PRs #364–#369)**: Split monolithic CLI modules (`network.rs`, `research.rs`, `main.rs`, `sources_x.rs`, `sources_reddit.rs`), unified routing consistency (`docs/ROUTE_CONSISTENCY_MATRIX.md`), eliminated silent empty-success paths, and verified zero regressions (`docs/REFACTOR_350_BENCHMARKS.md`).
- **Production Operations Audit (#96, PR #360)**: Audited the live `research-stack` deployment (`750` daemon requests, `98.93%` success) and completed 60-trial head-to-head verification against upstream Scrapling v0.5 (`docs/RESEARCH_OPS_AUDIT_v0.1.4.md`).

---

## 7. Distribution & Reproducibility

`v0.2.0` ships four zero-dependency static-`libxml2` release archives (`linux-x86_64`, `linux-aarch64`, `darwin-aarch64`, `windows-x86_64`) accompanied by CycloneDX `SBOM.cdx.json` and `SHA256SUMS`, verified by `cargo fmt --check`, `cargo clippy -- -D warnings`, full unit/integration/PBT suites, and automated cross-platform install smoke tests.
