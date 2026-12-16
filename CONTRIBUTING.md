# Contributing to RustScrapling

Thanks for helping improve RustScrapling!

## Development Setup

- **Rust toolchain**: stable Rust (see `Cargo.toml` / `.github/workflows/ci.yml`)
- **Native dependencies**: `libxml2-dev`, `pkg-config`, `cmake`, `clang`
- **Safe Cargo wrapper**: Always use `./scripts/cargo-safe` instead of raw `cargo` so build jobs stay bounded and artifacts use the shared target cache:

```sh
CARGO_SAFE_JOBS=4 ./scripts/cargo-safe test --workspace
```

## Before Opening a Pull Request

1. **Format & lint**:
   ```sh
   ./scripts/cargo-safe fmt --all -- --check
   CARGO_SAFE_JOBS=4 ./scripts/cargo-safe clippy --workspace --all-targets -- -D warnings
   ```
2. **Upstream parity & documentation checks** (required when touching `rustscrapling-dom`, `rustscrapling-select`, `rustscrapling-extract`, `rustscrapling-adaptive`, `rustscrapling-mcp`, or CLI flags):
   ```sh
   python3 oracle/audit_parity.py --check
   python3 scripts/check_docs_cli_schema.py
   ```
3. **Dependencies**: Avoid adding new dependencies unless strictly necessary (`Cargo.lock` is tracked and audited via `cargo audit`).
4. **Scope**: Keep PRs focused, include regression tests for bug fixes, and never commit secrets, local databases, or generated artifacts.
