# Changelog

All notable changes to RustScrapling. The project has not made a release:
everything below is **Unreleased** on the integration branch, and GA is not
claimed (see `docs/archive/GA_GATES.md`). Upstream reference: Scrapling v0.5
(`95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`).

## Unreleased

Releases are cut by pushing a `v<version>` tag that matches the
`rustscrapling-cli` crate version. `.github/workflows/release.yml` then builds
the locked Linux and Windows binaries, runs `scripts/release_smoke.sh` on
Linux, installs both archives with the install scripts, and attaches the
archives (each with its third-party license texts), the CycloneDX SBOM and
`SHA256SUMS` to a draft GitHub release that the owner publishes by hand.

### Installation (release preparation, #95)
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
  and Mozilla's roots.

### Acquisition since 2026-11-03 (decisions D-041 to D-060 in `docs/DECISIONS.md`)
- LimitBreak (`extensions/limitbreak/`, migrated from `RustScrapling-LimitBreak` `28619e5`) is now bundled as an opt-in mode, disabled by default with zero overhead when off (#106, #47, #48, D-060). Enable with `--limitbreak` or `RUSTSCRAPLING_LIMITBREAK=1` and select `--profile speed|reliability|low-load|research` across `fetch`, `auto`, `daemon`, `mcp`, `crawl`, and `research`; output JSON records the active state and profile. Playbook matching uses a pre-built index (`PlaybookIndex`), weighted proxy selection and reporting run natively in Rust with `private_file` (`0600`, `O_NOFOLLOW`, under `$XDG_STATE_HOME/limitbreak/` rather than `/tmp`), and `challenge_hook` runs only when a challenge is detected (returning typed errors on failure). `speed`'s `obey_robots = false` applies only when explicitly selected.
- Obscura is the default browser; Chrome is started only for pages that show
  a Cloudflare challenge, and the headed tier likewise (#56, #71, D-041,
  D-044).
- A Cloudflare clearance that Chrome obtained is replayed over plain HTTP with
  the same user agent, so later requests to the host stay on the HTTP tier
  (#78, #82, D-049, D-052).
- The daemon learns the working tier per host and re-probes from HTTP after a
  restart and every 10 minutes (#79, D-050). It prestarts Chrome only when it
  has already learned a Cloudflare host (#99, D-059).
- Browser fetches run in a process pool that is recycled when its memory
  grows (#76, D-047); Chrome stays in its owner's cgroup and exits with it
  (#84, D-053).
- Content waits: a thin page is read once its content appears (#77, D-048);
  a page reached by solving a challenge is read once it is still (#88,
  D-056), with event-driven solver waits instead of fixed sleeps (#99,
  D-059). Cold Cloudflare fetches went from about 22 s to about 7 s
  (upstream: 18.5 s on the same page).
- `RUSTSCRAPLING_PUBLIC_ONLY` restricts fetches to public addresses (#58).
- `metadata.language` reports the page language as BCP 47 (#55).
- A fair benchmark harness against upstream and similar tools (`bench/fair`,
  #97).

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
