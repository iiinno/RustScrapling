# RustScrapling

[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](LICENSE)

## What it is

RustScrapling is a single-binary web acquisition and extraction tool for research agents, written in Rust. It reimplements [Scrapling](https://github.com/D4Vinci/Scrapling) v0.5 (pinned to commit `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`) and provides:

- three fetch tiers: plain HTTP, a headless browser over the Chrome DevTools Protocol, and a headed browser;
- a CSS/XPath selector engine with Scrapling's adaptive relocation of elements saved under an id;
- a bounded, resumable crawler driven by a TOML spec;
- a CLI, a local daemon that holds reusable sessions, and an MCP server (16 tools, the same catalog as upstream).

The original Python Scrapling is used only as a test oracle; production code is Rust. Options that are not implemented return typed errors instead of pretending to succeed. Design principles are in [docs/PRINCIPLES.md](docs/PRINCIPLES.md), the plan in [Plan.md](Plan.md) (v5), and the current state in [docs/STATUS.md](docs/STATUS.md).

## How it differs from upstream Scrapling

- **Obscura by default, Chrome only for Cloudflare.** The browser tier uses [Obscura](https://github.com/h4ckf0r0day/obscura) by default. Chrome is started only for pages that show a Cloudflare challenge, and the headed tier is likewise used only for Cloudflare (decisions D-041, D-044 in [docs/DECISIONS.md](docs/DECISIONS.md)). A clearance that Chrome obtained is reused over plain HTTP for later requests to the same host.
- **Automatic escalation HTTP, Browser, Headed.** `rustscrapling auto` starts with HTTP and moves up a tier when the body is thin or the request is blocked.
- **A daemon that learns the tier per host.** The daemon remembers which tier worked for each host, and retries from HTTP after a restart and every 10 minutes (D-050). `rustscrapling learning` exports and imports these domain-level statistics (no URLs or bodies).
- **MCP server.** `rustscrapling mcp` serves the pinned upstream `tools/list` catalog over stdio or streamable HTTP.
- **Compatibility and its limits.** Seven upstream options are deliberately unsupported (for example the IPython-based shell internals and the Scrapy integration); each is listed with its reason in [docs/compat/EVIDENCE.md](docs/compat/EVIDENCE.md). Behavior differences are in [docs/COMPAT.md](docs/COMPAT.md). Bot-evasion success depends on the site and is not guaranteed.

## Install

Install a release binary (recommended) or build from source. Either way,
`rustscrapling install obscura` then installs the default browser.

### Release binary, Linux x86_64 (recommended)

**No release is published yet: this works once v0.1.0 is published.** Until
then, build from source (below).

```sh
curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh
```

[scripts/install.sh](scripts/install.sh) downloads the archive of the latest
GitHub release, checks it against the release's `SHA256SUMS`, checks that the
binary runs on your machine, puts it in `~/.local/bin` and runs
`rustscrapling install obscura`. It does not use `sudo`. Set
`RUSTSCRAPLING_VERSION=v0.1.0` for a particular release and
`RUSTSCRAPLING_INSTALL_DIR` for another directory.

The Linux binary is built on Ubuntu 24.04. It needs glibc 2.39 or newer and
`libxml2.so.2` (`sudo apt-get install libxml2` if it is missing). It does not
run on Debian 12 (older glibc) or on a distribution that ships only
`libxml2.so.16` (for example Arch Linux without `libxml2-legacy`); build from
source there. There are no release binaries for macOS or Linux on ARM.

### Release binary, Windows x86_64

**No release is published yet: this works once v0.1.0 is published.** In
PowerShell:

```powershell
irm https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.ps1 | iex
```

[scripts/install.ps1](scripts/install.ps1) does the same checks, puts
`rustscrapling.exe` in `%LOCALAPPDATA%\rustscrapling\bin` and runs
`rustscrapling install obscura`. It needs no administrator rights and does not
change `PATH`; it prints the command that does. The binary needs the Microsoft
Visual C++ 2015-2022 x64 runtime, which most Windows installations already
have.

To build on Windows yourself, install the `x64-windows-static-md` triplet of
`libxml2` with vcpkg, NASM and CMake, and set `VCPKG_ROOT` and
`VCPKGRS_TRIPLET=x64-windows-static-md`, as
[.github/workflows/windows-build.yml](.github/workflows/windows-build.yml)
does. Linux is the main tested platform; on Windows, CI builds the CLI,
installs Obscura and renders a localhost page.

### Browsers

```sh
rustscrapling install obscura   # Obscura 0.2.7, the default browser
rustscrapling install           # Chrome for Testing, used for Cloudflare challenges
```

Both download a pinned release, check its size and SHA-256 and unpack it into a
per-user directory (`RUSTSCRAPLING_BROWSERS_PATH`; by default
`~/.local/share/rustscrapling/browsers` on Linux,
`~/Library/Application Support/rustscrapling/browsers` on macOS and
`%LOCALAPPDATA%\rustscrapling\browsers` on Windows). Obscura is a separate
project under its own license.

The browser is chosen in this order:

1. `--cdp-url`, `--obscura-path` or `--chrome-path`: only the named browser is
   used.
2. Otherwise Obscura, taken from the first of `RUSTSCRAPLING_OBSCURA_PATH`,
   the installation made by `rustscrapling install obscura`, and `PATH`.
3. Chrome, taken from the first of `RUSTSCRAPLING_CHROME_PATH`, the
   installation made by `rustscrapling install`, and the usual system
   locations. It handles Cloudflare challenges and takes over when Obscura
   cannot answer; without Obscura it is the only browser.

When no browser is found, the browser commands fail with a typed error that
names `rustscrapling install obscura`. A running daemon looks for browsers when
it starts, so restart it after installing one.

### Installation (Ubuntu 24.04 / Debian 12, from source)

These steps assume nothing is installed yet: no Rust, no browser, no Python
package. A minimal `ubuntu:24.04` or `debian:12` image additionally needs `git`,
`curl`, `ca-certificates`, `sudo` and `python3` (the last one only for the local
test server below); when you run as root you can drop `sudo`. CI executes the
blocks in this section and the next verbatim, in both images; see
[docs/REPRODUCIBLE_BUILDS.md](docs/REPRODUCIBLE_BUILDS.md).

```sh
# 1. Rust toolchain from rustup; a distribution rustc is usually too old
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

# 2. Native build dependencies: libxml2 headers plus libclang for bindgen,
#    and cmake and NASM for the native crypto backends (BoringSSL, aws-lc-rs)
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libxml2-dev clang libclang-dev cmake nasm

# 3. Build and install the CLI
cargo build --release --locked -p rustscrapling-cli
sudo install -D -m0755 target/release/rustscrapling /usr/local/bin/rustscrapling
rustscrapling --version
```

The build is designed to be reproducible: the same commit built in two
different directories must produce the same SHA-256 (checked in CI, see
[docs/REPRODUCIBLE_BUILDS.md](docs/REPRODUCIBLE_BUILDS.md)).

### Verify the installation

```sh
printf '<html><body><main><article><h1>Install check</h1><p class="note">Local file extraction.</p></article></main></body></html>' > /tmp/install-check.html
rustscrapling md /tmp/install-check.html --format md
rustscrapling select /tmp/install-check.html --css 'h1::text' --format text
```

```sh
mkdir -p /tmp/install-site
cp /tmp/install-check.html /tmp/install-site/index.html
python3 -m http.server 8765 --bind 127.0.0.1 --directory /tmp/install-site &
SERVER=$!
sleep 1
rustscrapling get http://127.0.0.1:8765/ --format json | grep -q 'Install check'
rustscrapling extract get http://127.0.0.1:8765/ /tmp/install-check.md
grep -q 'Install check' /tmp/install-check.md
kill "$SERVER"
```

### Optional browser tier (Obscura)

The browser commands need a browser. This block installs the pinned Obscura
release and renders a localhost page with JavaScript, without naming the
browser on the command line.

```sh
rustscrapling install obscura
mkdir -p /tmp/install-site
printf '<html><body><main><h1>Obscura check</h1><p id="js"></p><script>document.getElementById("js").textContent="rendered by JavaScript"</script></main></body></html>' > /tmp/install-site/index.html
python3 -m http.server 8766 --bind 127.0.0.1 --directory /tmp/install-site &
SERVER=$!
sleep 1
rustscrapling fetch http://127.0.0.1:8766/ --format md | grep -q 'rendered by JavaScript'
kill "$SERVER"
```

## Quick start

```sh
rustscrapling get https://example.com --format md      # HTTP only, article as Markdown
rustscrapling auto https://example.com --format md     # HTTP first, a browser tier if needed
rustscrapling select page.html --css 'article h1::text' --format text
rustscrapling extract get https://example.com page.md  # like `scrapling extract get`
```

The CLI prints versioned JSON by default and returns typed JSON errors on stderr. `--out FILE` saves the full output and prints a compact JSON receipt; `--max-chars N` limits what is printed to stdout.

## CLI overview

Run `rustscrapling --help`, or `rustscrapling <command> --help`, for every option. The commands that exist are:

| Group | Commands |
|---|---|
| Fetch | `get`, `post`, `put`, `delete` (HTTP, no browser); `auto` (HTTP or a configured browser tier); `fetch` (render in the browser); `stealth` (browser stealth path, no unconditional `Runtime.enable`) |
| Extract | `select`, `similar`, `relocate`, `selector-gen`, `md`, `extract`, `scrape` (Firecrawl v1 `/scrape`-compatible JSON) |
| Crawl and research | `crawl` (bounded TOML spec, NDJSON/JSON/CSV/XML, optional WARC), `research` (search through RustXNG/SearXNG, fetch concurrently, cited Markdown/JSONL), `replay` (deterministic replay from a WARC) |
| Daemon and sessions | `daemon start/stop/status`, `session` (open/close/list/save-state/load-state/fetch/request/tool), `network`, `learning` |
| Integration | `mcp` (stdio or `--http`), `shell` (interactive console), `skills` (print the bundled agent `SKILL.md`), `plugin`, `vault` (AEAD-encrypted local credentials) |
| Setup | `install` (Chrome for Testing) and `install obscura`, both size and SHA-256 verified; never installs OS packages |

Examples:

```sh
rustscrapling select page.html --css '.product' --id product --auto-save --url https://example.com
rustscrapling relocate changed.html --id product --compat --url https://example.com
rustscrapling fetch https://example.com --obscura-path /path/to/obscura
rustscrapling fetch https://example.com --chrome-path /path/to/chrome
rustscrapling install obscura --dry-run
rustscrapling daemon start
rustscrapling session open --session-id s1
rustscrapling mcp
```

The order in which browsers are looked for is under [Browsers](#browsers). Obscura has no headed mode, no `localStorage` save/restore and ignores `Emulation.setTimezoneOverride`; these operations return typed errors instead of reporting success. Browser sessions are separate from your normal Chrome profile.

A crawl spec looks like this (save it as `crawl.toml`, then run `rustscrapling crawl crawl.toml --out pages.jsonl`):

```toml
start_urls = ["https://example.com/"]
allowed_domains = ["example.com"]
max_pages = 150
max_depth = 2
concurrency = 8
delay_ms = 200
auto_throttle = true
obey_robots = true
crawldir = ".rustscrapling-crawl"
```

`obey_robots` and `auto_throttle` default to false (the original tool's behavior). The crawler writes NDJSON incrementally and keeps a checkpoint in `crawldir`; exactly-once output after a sudden process failure is not guaranteed.

## Measured results

From [docs/STATUS.md](docs/STATUS.md): a fixed set of 50 URLs (including Japanese sites and sites with bot protection), fetched through the author's research stack. A fetch counts as a success with a 2xx status, at least 120 visible characters and no bot-check wording.

| Target | Success | Time on success (median / p90) |
|---|---|---|
| RustScrapling (2026-12-04, run9, main 6e885f7) | 45/50 | 0.65 s / 4.7 s |
| RustScrapling (2026-12-04, run12, main 75b79ec) | 45/50 | 0.62 s / 5.9 s |
| Upstream Scrapling v0.5 StealthyFetcher (2026-12-03, run1) | 44/50 | 8.8 s / 12.6 s |

About 7 in 10 successful fetches stay on the HTTP tier (34 of 45 in run12). Both tools fail on nowsecure.nl and g2.com; RustScrapling is unreliable on amazon.co.jp and slow on reddit.com (issue #85).

These numbers come from one machine, one network and a small URL set, and the two tools were not run on the same day. They are not a controlled comparison. A fair benchmark (`bench/fair`, issue #94) is in preparation; this section will be replaced with its results.

## Development

```sh
cargo build --release --locked
cargo test --workspace --locked --lib --tests
bash scripts/quick_checks.sh          # formatting, parity audit, M0 tests, evidence check
```

`tests/e2e_local.py` serves test pages on `127.0.0.1` and checks CLI HTTP, Markdown, selection, POST, typed errors and crawl resume:

```sh
cargo build -p rustscrapling-cli --locked
python3 tests/e2e_local.py target/debug/rustscrapling
```

Chrome for Testing is recommended for reproducible browser tests; `--cdp-url` attaches to a browser you manage yourself. Reference fixtures and the upstream-compatible SQLite files live in `fixtures/`.

## License and attribution

Project code is BSD-3-Clause ([LICENSE](LICENSE)). RustScrapling is a reimplementation of Scrapling by Karim Shoair (BSD-3-Clause); upstream and other third-party notices, with the license texts under [licenses/](licenses/), are listed in [NOTICE](NOTICE). Obscura and Chrome for Testing are downloaded separately and keep their own licenses. A software bill of materials is in `SBOM.cdx.json`; review third-party dependency licenses before redistributing binaries.
