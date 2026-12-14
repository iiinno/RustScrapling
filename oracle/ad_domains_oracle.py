#!/usr/bin/env python3
"""Check the Rust port's `block_ads` domain list against the pinned upstream.

Upstream `scrapling/engines/toolbelt/ad_domains.py` (Scrapling v0.5) carries the
ad/tracker domains that `block_ads=True` unions into `blocked_domains`. The port
carries the same data in two places, both regenerated from here:

  - `fixtures/oracle/ad_domains_v05.txt`   (one domain per line)
  - `crates/rustscrapling-browser/src/ad_domains.rs` (`AD_DOMAINS_RAW` / `AD_DOMAINS`)

  python3 oracle/ad_domains_oracle.py --upstream /tmp/scrapling-v05-reference
  python3 oracle/ad_domains_oracle.py --upstream /tmp/scrapling-v05-reference --write

The check needs no Scrapling install and no network after the clone. It verifies
the commit id itself instead of trusting the checkout:
`git rev-parse HEAD` must equal the pin and `scrapling/` must be unmodified.
"""
import argparse
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
PIN = "95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0"
UPSTREAM_FILE = "scrapling/engines/toolbelt/ad_domains.py"
FIXTURE = ROOT / "fixtures" / "oracle" / "ad_domains_v05.txt"
RUST = ROOT / "crates" / "rustscrapling-browser" / "src" / "ad_domains.rs"

HEADER = """//! Upstream browser-fetcher `block_ads=True`: the built-in ad/tracker domain
//! list (`scrapling/engines/toolbelt/ad_domains.py`, Scrapling v0.5).
//!
//! The data comes from Peter Lowe's ad and tracking server list
//! (https://pgl.yoyo.org/adservers/) and is carried here so the Rust port can
//! apply the same union upstream's `PlaywrightConfig.__post_init__` builds.
//! Upstream is BSD-3-Clause; see `NOTICE`.
//!
//! Stored as a single newline-delimited string literal (avoiding 3,526
//! dynamic-linker relocations on every CLI startup) and materialized lazily on
//! first access. `crates/rustscrapling-browser/tests/ad_domains.rs` compares
//! this table with `fixtures/oracle/ad_domains_v05.txt` entry for entry.

use std::collections::{BTreeSet, HashSet};
use std::sync::{LazyLock, OnceLock};
"""


def git(path: pathlib.Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(path), *args], check=True, capture_output=True, text=True
    ).stdout.strip()


def upstream_domains(clone: pathlib.Path) -> list[str]:
    try:
        head = git(clone, "rev-parse", "HEAD")
    except (subprocess.CalledProcessError, FileNotFoundError) as error:
        raise SystemExit(f"{clone} is not a git checkout: {error}") from error
    if head != PIN:
        raise SystemExit(f"{clone} is at {head}, the pin is {PIN}")
    if git(clone, "status", "--porcelain", "scrapling"):
        raise SystemExit(f"{clone}/scrapling has local changes; refusing to read it")
    source = (clone / UPSTREAM_FILE).read_text(encoding="utf-8")
    domains = re.findall(r'^\s*"([^"]+)",\s*$', source, re.MULTILINE)
    if not domains:
        raise SystemExit(f"no domains parsed from {UPSTREAM_FILE}")
    if len(set(domains)) != len(domains):
        raise SystemExit(f"{UPSTREAM_FILE} repeats a domain")
    # resolve_blocked_domains returns AD_DOMAINS_RAW lines as-is when no extra domain is given.
    if domains != sorted(domains):
        raise SystemExit(f"{UPSTREAM_FILE} is not sorted; resolve_blocked_domains relies on it")
    return domains


def rust_domains() -> list[str]:
    source = RUST.read_text(encoding="utf-8")
    marker = 'const AD_DOMAINS_RAW: &str = "\\\n'
    if marker not in source:
        return []
    body = source.split(marker, 1)[1].split('\n";', 1)[0]
    return [line for line in body.splitlines() if line]


def render_fixture(domains: list[str]) -> str:
    return "\n".join(domains) + "\n"


def render_rust(domains: list[str]) -> str:
    lines = HEADER.splitlines()
    lines += [
        "",
        'const AD_DOMAINS_RAW: &str = "\\',
    ]
    lines += domains
    lines += [
        '";',
        "",
        f"/// The {len(domains)} domains upstream blocks when `block_ads` is set, lazily split from",
        "/// the single-literal table on first access to avoid startup relocations.",
        "pub static AD_DOMAINS: LazyLock<Vec<&'static str>> =",
        "    LazyLock::new(|| AD_DOMAINS_RAW.lines().collect());",
        "",
        "static AD_DOMAIN_SET: OnceLock<HashSet<&'static str>> = OnceLock::new();",
        "",
        "/// The upstream list as a slice.",
        "pub fn ad_domains() -> &'static [&'static str] {",
        "    &AD_DOMAINS",
        "}",
        "",
        "/// Fast O(1) membership test against the built-in ad/tracker domain list,",
        "/// backed by a lazily initialized [`HashSet`].",
        "pub fn is_ad_domain(domain: &str) -> bool {",
        "    AD_DOMAIN_SET",
        "        .get_or_init(|| AD_DOMAINS_RAW.lines().collect())",
        "        .contains(domain)",
        "}",
        "",
        "/// Upstream `block_ads` semantics: the caller's `blocked_domains` are unioned",
        "/// with [`AD_DOMAINS`] (`PlaywrightConfig.__post_init__`). A leading dot and",
        "/// upper case are normalised the way [`crate::BrowserPage::set_blocked_domains`]",
        "/// accepts them, and the result is sorted so the command payload is stable.",
        "pub fn resolve_blocked_domains(blocked: Option<&[String]>, block_ads: bool) -> Vec<String> {",
        "    let extra: Vec<String> = blocked",
        "        .into_iter()",
        "        .flatten()",
        "        .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())",
        "        .filter(|d| !d.is_empty())",
        "        .collect();",
        "    if !block_ads {",
        "        let mut out = extra;",
        "        out.sort();",
        "        out.dedup();",
        "        return out;",
        "    }",
        "    if extra.is_empty() {",
        "        // AD_DOMAINS_RAW is already sorted and deduplicated.",
        "        return AD_DOMAINS_RAW.lines().map(str::to_owned).collect();",
        "    }",
        "    let mut domains = BTreeSet::new();",
        "    domains.extend(AD_DOMAINS_RAW.lines().map(str::to_owned));",
        "    domains.extend(extra);",
        "    domains.into_iter().collect()",
        "}",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--upstream", required=True, type=pathlib.Path)
    parser.add_argument("--write", action="store_true", help="rewrite the fixture and the Rust table")
    args = parser.parse_args()

    domains = upstream_domains(args.upstream)
    fixture = render_fixture(domains)
    rust = render_rust(domains)
    if args.write:
        FIXTURE.parent.mkdir(parents=True, exist_ok=True)
        FIXTURE.write_text(fixture, encoding="utf-8")
        RUST.write_text(rust, encoding="utf-8")
        print(f"wrote {len(domains)} domains to {FIXTURE.relative_to(ROOT)} and {RUST.relative_to(ROOT)}")
        return 0

    problems = []
    if FIXTURE.read_text(encoding="utf-8") != fixture:
        problems.append(f"{FIXTURE.relative_to(ROOT)} is stale or edited")
    if RUST.read_text(encoding="utf-8") != rust:
        problems.append(f"{RUST.relative_to(ROOT)} is stale or edited")
    table = rust_domains()
    if table != domains:
        missing = sorted(set(domains) - set(table))[:5]
        extra = sorted(set(table) - set(domains))[:5]
        problems.append(f"AD_DOMAINS differs from upstream (missing {missing}, extra {extra})")
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print("run with --write to regenerate from the pinned checkout", file=sys.stderr)
        return 1
    print(f"ad domains: {len(domains)} entries match the pinned upstream")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
