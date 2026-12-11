# Route Consistency Matrix

This matrix documents which acquisition capabilities are wired across every RustScrapling execution route (`auto`, `get`, `fetch`, `stealth`, `research`, `crawl`, `daemon`, `mcp`), along with intentional architectural boundaries (Refs #350).

## Legend

- **Wired**: Active on this route (either by default when configured/present or via CLI flags/env vars).
- **Direct-bypass**: When the user supplies this flag or env var, CLI routes bypass the shared daemon (`daemon_compatible == false`) and execute locally so per-request overrides are never silently dropped.
- **Daemon-only / N/A**: Intentionally omitted on this route; see **Intentional Differences** below.

## Capability × Route Matrix

| Capability | `auto` | `get` (HTTP) | `fetch` (Browser) | `stealth` (Headed) | `research` | `crawl` | `daemon` | `mcp` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `distill_store` | Wired (default + `--distill-dir` / `RUSTSCRAPLING_DISTILL_DIR`; Direct-bypass on custom dir or `--no-distill`) | Wired (same) | Wired (same) | Wired (same) | Via daemon when active; direct `Fetcher` uses default options | N/A (raw HTTP spider) | Wired (attaches default `DistillStore` when dir exists) | N/A (parity-protected `backend.rs`) |
| `adapter_store` | Wired (default + `--adapter-dir` / `RUSTSCRAPLING_ADAPTER_DIR`; Direct-bypass on custom dir or `--no-adapter`) | Wired (same) | Wired (same) | Wired (same) | Via daemon when active; direct `Fetcher` uses default options | N/A (raw HTTP spider) | Wired (attaches default `AdapterStore` when dir exists) | N/A (parity-protected `backend.rs`) |
| `mirror` | Wired (`--mirror`, `--no-mirror`, `--mirror-config` / `RUSTSCRAPLING_MIRROR_CONFIG`; includes X syndication token `#303`; Direct-bypass) | Wired (same) | Wired (same) | Wired (same) | N/A (search-provider URLs fetched directly) | N/A (raw HTTP spider) | N/A (per-request mirror overrides bypass daemon) | N/A (parity-protected `backend.rs`) |
| `persona` | Wired (HTTP headers + TLS + CDP geo/locale + `Persona::browser_init_script()` prepended before `--init-script` `#310`; Direct-bypass) | Wired (HTTP headers + TLS; browser init script N/A) | Wired (same as `auto`) | Wired (same as `auto`) | N/A (uses `--language` / search presets) | N/A (raw HTTP spider) | N/A (per-request persona bypasses daemon) | `impersonate` profile parity only |
| `vault` | Wired (`--vault-profile` / `--vault`; vault-linked persona populates both `browser_init_script()` and `BrowserLaneOptions::fingerprint`; Direct-bypass) | Wired (HTTP auth + vault-linked HTTP persona; Direct-bypass) | Wired (same as `auto`) | Wired (same as `auto`) | N/A (unauthenticated public research) | N/A (raw HTTP spider) | N/A (credentials never cross daemon IPC) | N/A (parity-protected `backend.rs`) |
| `warmup` | Wired (`--warmup` -> `FetchPolicy::trust_warmup`; Direct-bypass) | Wired (same) | Wired (same) | Wired (same) | N/A | N/A | N/A (per-request warmup bypasses daemon) | N/A (parity-protected `backend.rs`) |
| `archive-fallback` | Wired (`--archive-fallback` -> `FetchPolicy::archive_fallback`; Direct-bypass) | Wired (same) | Wired (same) | Wired (same) | Wired (`--archive-fallback`; Direct-bypass) | N/A | N/A (per-request archive fallback bypasses daemon) | N/A (parity-protected `backend.rs`) |
| `unfold` | Wired (`--unfold` escalates `auto` -> browser with `PreExtractOptions::unfold`; Direct-bypass) | Refused (`--unfold` is browser-only) | Wired (`--unfold`; Direct-bypass) | Wired (`--unfold`; Direct-bypass) | N/A | N/A | N/A (browser pre-extract overrides bypass daemon) | N/A (parity-protected `backend.rs`) |
| `fetch_handler` | Wired (`fetch_handler::run_with_fetch_handler`, `always` / `prefer` / `fallback` `#314`) | Wired (same) | Wired (same) | Wired (same) | Wired on `ResearchBackend::Direct` (zero overhead when no `fetch_handler` plugins exist `#314`) | Wired on non-`/robots.txt` page fetches (zero overhead when no `fetch_handler` plugins exist `#314`) | N/A (CLI routes dispatch `fetch_handler` before/around daemon calls) | N/A (parity-protected `backend.rs`) |
| `crawl-delay` | N/A (single-URL fetch; batch uses `HostRateController`) | N/A (single-URL fetch) | N/A (single-URL fetch) | N/A (single-URL fetch) | N/A (bounded search concurrency) | Wired (`HttpBackend` parses `/robots.txt` and enforces `Crawl-delay` / `Request-rate` floor via `HostRateController::set_crawl_delay` `#302`) | Site-interval pacing via `DaemonConfig::site_interval` | N/A (parity-protected `backend.rs`) |
| `app_client` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` | Opt-in via `rscr app` |

## Intentional Differences

1. **`mcp` (`crates/rustscrapling-mcp/src/backend.rs`)**: Preserves upstream Scrapling MCP tool schemas and behavioral parity. CLI-only features (`distill_store`, `adapter_store`, `mirror`, `persona`, `vault`, `warmup`, `archive-fallback`, `unfold`, `fetch_handler`, `crawl-delay`) are intentionally kept out of `backend.rs` so MCP clients observe stable, upstream-compatible tool contracts.
2. **`app_client` (`rscr app`)**: Mobile/app-API reverse-engineered clients are strictly opt-in under the dedicated `rscr app` subcommand rather than silently intercepting generic web URLs on `auto`/`get`/`fetch`/`stealth`.
3. **`daemon` vs. Direct-bypass**: The shared daemon attaches default `DistillStore` and `AdapterStore` (when their directories exist) so default `rscr auto`/`get`/`fetch`/`stealth` requests benefit from distilled playbooks and learned HAR adapters without bypassing the daemon. Any per-request override that cannot travel safely over daemon IPC (`--distill-dir` / `RUSTSCRAPLING_DISTILL_DIR`, `--adapter-dir` / `RUSTSCRAPLING_ADAPTER_DIR`, `--mirror*` / `RUSTSCRAPLING_MIRROR_CONFIG`, `--persona`, `--vault-profile`, `--warmup`, `--archive-fallback`, `--unfold`, `--init-script`, custom proxies/headers) fails `daemon_compatible()` and executes directly so caller semantics are never silently dropped.
4. **`crawl` (`/robots.txt` boundary)**: `crawl` uses `HttpBackend` directly over `rustscrapling-spider` for high-throughput streaming crawls. `/robots.txt` requests always bypass `fetch_handler` plugins and feed `Crawl-delay` / `Request-rate` floors directly into `HostRateController` (even under `--quiet`).
