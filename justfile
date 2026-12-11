# RustScrapling developer task runner.
# Uses scripts/cargo-safe (cgroup MemoryMax, per-worktree target, sccache, mold).

set shell := ["bash", "-euo", "pipefail", "-c"]

# Show available recipes
default:
    @just --list

# Fast workspace type-check (pass e.g. `-p rustscrapling-dom` to scope)
check *args:
    @scope=(--workspace); for a in {{args}}; do [[ "$a" == "-p" || "$a" == "--package" ]] && scope=(); done; \
    scripts/cargo-safe check "${scope[@]}" --all-targets --locked {{args}}

# Format all Rust crates
fmt:
    scripts/cargo-safe fmt --all

# Check Rust formatting without modifying files
fmt-check:
    scripts/cargo-safe fmt --all -- --check

# Run Clippy with warnings denied (pass e.g. `-p rustscrapling-dom` to scope)
clippy *args:
    @scope=(--workspace); for a in {{args}}; do [[ "$a" == "-p" || "$a" == "--package" ]] && scope=(); done; \
    scripts/cargo-safe clippy "${scope[@]}" --all-targets --locked {{args}} -- -D warnings

# Run unit & integration tests via cargo test (pass `-p <crate>` to scope)
test *args:
    @scope=(--workspace); for a in {{args}}; do [[ "$a" == "-p" || "$a" == "--package" ]] && scope=(); done; \
    scripts/cargo-safe test "${scope[@]}" --lib --tests --locked --no-fail-fast {{args}}

# Run tests with cargo-nextest when available, falling back to cargo test
test-fast *args:
    @scope=(--workspace); for a in {{args}}; do [[ "$a" == "-p" || "$a" == "--package" ]] && scope=(); done; \
    if command -v cargo-nextest >/dev/null 2>&1; then \
        scripts/cargo-safe nextest run "${scope[@]}" --locked --no-fail-fast {{args}}; \
    else \
        scripts/cargo-safe test "${scope[@]}" --lib --tests --locked --no-fail-fast {{args}}; \
    fi

# Run pre-PR checks (pass --full or --no-cargo as needed)
pre-pr *args:
    scripts/pre_pr.sh {{args}}

# Verify compatibility parity artifacts are up to date
parity:
    python3 oracle/audit_parity.py --check

# Audit unused dependencies (cargo-machete) and advisories/licenses (cargo-deny)
audit:
    @if command -v cargo-machete >/dev/null 2>&1; then \
        cargo-machete; \
    else \
        echo "skip: cargo-machete not installed (cargo-binstall -y cargo-machete)"; \
    fi
    @if command -v cargo-deny >/dev/null 2>&1; then \
        cargo-deny check advisories bans sources; \
    else \
        echo "skip: cargo-deny not installed (cargo-binstall -y cargo-deny)"; \
    fi

# Remove orphaned ~/.cache/rs-target/* worktree caches (pass --dry-run to preview)
gc *args:
    scripts/cargo-safe gc {{args}}

# Show persistent sccache server statistics
sccache-stats:
    SCCACHE_SERVER_PORT="${SCCACHE_SERVER_PORT:-4226}" sccache --show-stats
