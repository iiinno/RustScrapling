# RustScrapling

Rust-native web acquisition and extraction for research agents, following [Plan.md](Plan.md) (v4, production-first; the GA contract is frozen in docs/PLAN_GA_CONTRACT.md). It uses the original Python Scrapling only for differential testing; production code is Rust.

> **Development status:** This is an integration build, not a claim that all Plan.md stage-8 requirements are complete. In particular, bot-evasion success rates, the 200-URL corpus, 24-hour stability test and some compatibility/performance thresholds need further evidence. See [docs/RESULTS.md](docs/RESULTS.md), [docs/QA_AUDIT.md](docs/QA_AUDIT.md), and [docs/INTEGRATION.md](docs/INTEGRATION.md).

## Installation (Ubuntu 24.04 / Debian 12, from source)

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

Release binaries are reproducible: the same commit built in two different
directories on two different machines must produce the same SHA-256. The
settings that make that true live in `.cargo/config.toml` and in the environment
shown in [docs/REPRODUCIBLE_BUILDS.md](docs/REPRODUCIBLE_BUILDS.md).

## Verify the installation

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

## Optional browser tier (Obscura)

The browser commands need a Chromium-compatible CDP browser; this block downloads
the Obscura release the test suite uses and renders a localhost page with
JavaScript.

```sh
mkdir -p "$HOME/.local/opt/obscura"
curl -fsSL -o /tmp/obscura.tar.gz https://github.com/h4ckf0r0day/obscura/releases/download/v0.2.7/obscura-x86_64-linux-stealth.tar.gz
tar -xzf /tmp/obscura.tar.gz -C "$HOME/.local/opt/obscura"
OBSCURA="$(find "$HOME/.local/opt/obscura" -type f -name obscura -perm -u+x | head -n1)"
mkdir -p /tmp/install-site
printf '<html><body><main><h1>Obscura check</h1><p id="js"></p><script>document.getElementById("js").textContent="rendered by JavaScript"</script></main></body></html>' > /tmp/install-site/index.html
python3 -m http.server 8766 --bind 127.0.0.1 --directory /tmp/install-site &
SERVER=$!
sleep 1
rustscrapling fetch http://127.0.0.1:8766/ --format md --obscura-path "$OBSCURA" | grep -q 'rendered by JavaScript'
kill "$SERVER"
```

## Development builds

Recommended development environment: Ubuntu 24.04, Rust stable, Clang, libxml2
and libclang development headers.

```sh
sudo apt-get install -y build-essential pkg-config libxml2-dev clang libclang-dev cmake nasm
cargo build --release --locked
cargo test --workspace --locked --lib --tests
```

The Windows native build requires a libxml2 installation discoverable by the `libxml` crate (the CI job uses `vcpkg` with the `x64-windows-static-md` triplet), `cmake` and `NASM` for the native crypto backends (BoringSSL through `btls-sys`, aws-lc-rs), and a Rust toolchain with the MSVC linker. Building on WSL Ubuntu is a supported development path. Where available, Chrome for Testing is recommended for reproducible CDP tests; you can use an existing browser-level websocket with `--cdp-url` instead.

## CLI

The CLI defaults to versioned JSON output and returns typed JSON errors on stderr. Common commands:

```sh
rustscrapling select page.html --css 'article h1' --compat
rustscrapling select page.html --xpath '//article//a/@href' --format ndjson
rustscrapling select page.html --css '.product' --id product --auto-save --url https://example.com
rustscrapling relocate changed.html --id product --compat --url https://example.com
rustscrapling get https://example.com --format json
rustscrapling md page.html --format md
rustscrapling auto https://example.com --format md
rustscrapling fetch https://example.com --obscura-path /path/to/obscura
rustscrapling fetch https://example.com --chrome-path /path/to/chrome
rustscrapling crawl examples/crawl.toml --out pages.jsonl
rustscrapling install --dry-run            # Chrome for Testing, pinned SHA-256
rustscrapling install
rustscrapling shell                        # interactive console (scrapling shell)
rustscrapling shell -c $'get https://example.com\ncss h1::text'
rustscrapling mcp                          # upstream-compatible MCP server (stdio)
rustscrapling daemon start && rustscrapling session open --session-id s1
```

`install` downloads Chrome for Testing into a per-user directory and verifies its size and SHA-256 against the pinned manifest (or `--sha256`); it never installs OS packages and reports missing shared libraries instead. `mcp` serves the pinned upstream `tools/list` catalog: 16 tools with the upstream titles, descriptions and input/output JSON schemas (`crates/rustscrapling-mcp/src/tools.json`). The CLI and MCP use that browser after explicit configuration (`--chrome-path`, `RUSTSCRAPLING_CHROME_PATH`) and before system browsers. `shell` offers `get/post/put/delete/fetch/load`, `page`/`pages`, `css/xpath/find-text/re/similar/selector-gen`, `text/md/html`, `uncurl`/`curl2fetcher` and `view`; type `help` for details (differences from the IPython-based upstream shell are listed in [docs/COMPAT.md](docs/COMPAT.md)).

`--out FILE` saves the full output and prints a compact JSON receipt; `--max-chars N` limits the standard output without cutting JSON in the middle of a token. Network commands use `wreq` with certificate verification enabled. If HTTP/3 fails or is unsupported behind a proxy, the negotiated `protocol` records the actual HTTP/2 or HTTP/1.x outcome.

The browser path uses a low-level Chrome DevTools Protocol transport. It never sends `Runtime.enable`, including for the explicit `evaluate()` call (decision D-007), but this alone does not guarantee resistance to bot detection. Browser sessions are separate from a user's normal Chrome profile.

The browser can be Obscura, Chrome/Chromium, or any CDP server. `--obscura-path` starts `obscura --stealth --allow-private-network serve` on a loopback port chosen by the kernel, with a temporary storage directory, and stops it when the command ends. `--chrome-path` does the same with Chrome and a temporary profile; `--cdp-url` attaches to a browser you manage yourself. Without any of these, the CLI looks for Obscura in `RUSTSCRAPLING_OBSCURA_PATH` and `PATH` first, then for Chrome in `RUSTSCRAPLING_CHROME_PATH` and the usual install locations. Obscura has no headed mode, so a `--headed` tier is reported as an error instead of launching a second browser. Its CDP server also implements no `DOMStorage` domain and returns no storage key from `Storage.getStorageKeyForFrame`, so browser state files keep cookies but cannot save or restore `localStorage`; `Emulation.setTimezoneOverride` is accepted without effect, so `timezone_id` is verified by reading `Intl.DateTimeFormat().resolvedOptions().timeZone` back and becomes a `browser_protocol` error instead of a false success. These unsupported operations return typed errors rather than reporting success. Unsupported authentication/DoH and Cloudflare-solver features must not be assumed to work.

## Crawler specification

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

`obey_robots` defaults to false to preserve the original tool's behavior. Enabling it checks robots.txt, with a conservative failure policy. `auto_throttle` also defaults to false; enable it for per-host adaptive pacing based on observed latency and throttling errors such as 429/503. The configured `delay_ms` remains the lower bound for the adaptive interval. The crawler emits NDJSON incrementally and writes compact visited-URL fingerprints and pending URLs to its checkpoint directory. Do not assume a live network crawl has exactly-once output semantics under sudden process failure without verifying the resumed output.

## Verification

The `tests/e2e_local.py` suite serves test pages on `127.0.0.1` without external network access. It verifies CLI HTTP, Markdown, selection, POST, typed errors and crawl resume:

```sh
cargo build -p rustscrapling-cli --locked
python3 tests/e2e_local.py target/debug/rustscrapling
```

The pinned upstream Scrapling commit is `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`; reference fixtures and the upstream-compatible SQLite files live in `fixtures/`. Actual performance and bot-detection claims must be established against that exact commit on the same machine and day, as specified in the plan.

## License

Project code is BSD-3-Clause. See [NOTICE](NOTICE) and audit third-party dependency licenses before redistribution.
