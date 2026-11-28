# Reproducible builds (Plan G-13)

G-13 requires that a third party can rebuild the release binary and get the same
artifact. Two GitHub Actions jobs build the same commit in **two different
checkout directories on two different runners** and compare SHA-256
(`.github/workflows/g13-reproducible.yml`, jobs `release-build` and `compare`).
The clean-install jobs in the same workflow execute the README installation
blocks in fresh `ubuntu:24.04` and `debian:12` containers.

## What is fixed, and where

| Input | Value | Where |
| --- | --- | --- |
| Commit | the pushed SHA | `actions/checkout` |
| Dependencies | `Cargo.lock` (`--locked`) | repository |
| Rust toolchain | the `stable` channel, version recorded in `manifest.json` | workflow |
| Runner image | `ubuntu-24.04` (recorded as `runner_image`) | workflow |
| Cargo profile | `lto = true` (Cargo.toml), `debug = 0`, `strip = "debuginfo"`, `codegen-units = 16` | `.cargo/config.toml` |
| Embedded paths | `--remap-path-prefix=<checkout>=/build/rustscrapling` and `--remap-path-prefix=$HOME/.cargo=/cargo` | `RUSTFLAGS` in the workflow |
| Embedded C/C++ paths | `-ffile-prefix-map=<checkout>=/build/rustscrapling` through `CFLAGS`, `CXXFLAGS` and an `cc`/`c++` wrapper (`CC`, `CXX`) | workflow |
| Timestamps | `SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)` | workflow |
| Environment | `TZ=UTC`, `LC_ALL=C.UTF-8`, `CARGO_INCREMENTAL=0` | workflow |

`.cargo/config.toml` cannot interpolate the checkout path, so the path remapping
and the timestamp stay in the environment. Every other reproducible-build
setting is part of the repository, so a local `cargo build --release` uses the
same profile as CI.

## Reproducing a build locally

```sh
git checkout <sha>
export SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export CARGO_INCREMENTAL=0
export TZ=UTC LC_ALL=C.UTF-8
export RUSTFLAGS="--remap-path-prefix=$PWD=/build/rustscrapling --remap-path-prefix=$HOME/.cargo=/cargo"
export CFLAGS="-ffile-prefix-map=$PWD=/build/rustscrapling"
export CXXFLAGS="$CFLAGS"
export REPRO_SOURCE_ROOT=$PWD
mkdir -p /tmp/toolwrap
printf '#!/bin/sh\nexec /usr/bin/cc -ffile-prefix-map=${REPRO_SOURCE_ROOT}=/build/rustscrapling "$@"\n' > /tmp/toolwrap/cc
printf '#!/bin/sh\nexec /usr/bin/c++ -ffile-prefix-map=${REPRO_SOURCE_ROOT}=/build/rustscrapling "$@"\n' > /tmp/toolwrap/c++
chmod +x /tmp/toolwrap/cc /tmp/toolwrap/c++
export CC=/tmp/toolwrap/cc CXX=/tmp/toolwrap/c++
cargo build --release --locked -p rustscrapling-cli
sha256sum target/release/rustscrapling
```

The path remapping is what lets a build from `/home/alice/src/rustscrapling`
match a build from `/opt/build/rustscrapling`: without it, panic locations,
debug info and any `file!()`-derived string record the builder's own path.  The
C and C++ dependencies (BoringSSL through `btls-sys`, aws-lc, sqlite, zstd) also
put the compiler's file name into `__FILE__` strings, which end up in
`.rodata`; those are compiled with `-ffile-prefix-map` because Cargo's
`--remap-path-prefix` only reaches rustc.  Both `CFLAGS`/`CXXFLAGS` and the
wrapper are set: the variables reach `cc`-crate builds, the wrapper makes the
flag survive CMake's own flag handling.  The virtual
root `/build/rustscrapling` is arbitrary but must be the same everywhere.

## What the comparison job checks

`scripts/compare_repro_builds.py` requires exactly two artifact directories and
fails unless:

1. both builds report the same `git_sha`, `rustc` version and `--version`;
2. the two binaries have the same byte length and the same SHA-256.

When the binaries differ, the script reports the first differing offset, the ELF
sections whose size or type differ (`readelf -SW`), the strings that appear in
only one binary, and any absolute builder path found in them.  Sections whose
size changes while the strings stay clean point at codegen or toolchain drift;
differing strings that contain a builder path point at path remapping that did
not cover that compiler.

## Known limits

- The Rust toolchain is the `stable` channel, not a pinned version: a repair
  release of `stable` can change codegen. The job records `rustc -Vv` in both
  manifests and fails when the two builds disagree, but a rebuild months later
  may need `rustup toolchain install <exact version>` to match an old artifact.
- The runner image (`ubuntu-24.04`) supplies libxml2, clang and libclang. A
  different distribution version can change the libxml2 object code linked into
  the binary.
- The SBOM (`scripts/sbom.py`), `NOTICE` and `licenses/` are audited separately
  by the main CI workflow; this workflow does not regenerate them.

## Latest result

See the G-13 section of [RESULTS.md](RESULTS.md) for the run IDs, the two
SHA-256 values and the clean-install results.
