# RustScrapling — instructions for coding agents

Read **`docs/PRINCIPLES.md` first** (the design principles and the owner's
decisions), then **`Plan.md`** (v5). The former GA
acceptance contract is frozen in `docs/archive/PLAN_GA_CONTRACT.md`. The pinned Python upstream is `D4Vinci/Scrapling` at
`95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0` (Scrapling v0.5).
`docs/archive/HANDOFF.md` is a historical handoff note from 2026-11-03 (Plan v3) and is
out of date; prefer `docs/PRINCIPLES.md` and `Plan.md`. The current state of
the repository, the deployment and the measured results is in
`docs/STATUS.md`.

- Target: functionally complete Rust reimplementation of Scrapling v0.5,
  including Selector/Adaptive, HTTP, Browser, Spider, CLI, daemon and MCP.
  Unimplemented options must return typed errors, never fake success.
- Do not declare features, test suites, parity, performance or release gates
  complete without evidence from the exact integrated SHA. See `G-01`–`G-13`
  and stage acceptance IDs in `docs/archive/PLAN_GA_CONTRACT.md` (frozen; not required now).
- Work in a **separate Git branch/worktree**. Inspect `git status`, `git log`,
  unmerged changes and other active agents before editing or merging. Avoid
  overwriting anybody's local uncommitted files.
- **Never run Cargo/Rust builds on the existing Windows PC or WSL.** Use
  supported Linux CI or the VPS in an isolated worktree with `systemd-run
  --user --scope`, bounded memory, `nice`, `timeout` and low Cargo job count.
  Protect running services: never stop all services, run global `killall`,
  alter live deployment configs or use another agent's worktree as scratch.
- Prefer deterministic localhost tests and the pinned Python oracle. Live
  Chrome E2E must be separate from mocked tests. Distinguish `ignored`,
  `filtered`, `blocked`, `timeout` and actual `PASS`.
- Keep cookies, proxy credentials, API tokens, Chrome profiles and private
  data out of Git, fixtures and tool output; constrain network and IPC access.
- Respect the upstream BSD-3-Clause and referenced Rust MIT/Apache-2.0
  licenses. Record attribution in `NOTICE` / `licenses/` when reusing code.
- For each change report: branch/commit SHA, files, commands, exit codes,
  evidence, remaining acceptance IDs, known risks and next step. Prefer a
  reviewable PR against `main` rather than direct production changes.

## Pull request contract (dev-efficiency, #190)

Many agents open PRs at once; most integration failures on 2026-12-05 came
from stale bases, hand-edited generated files and several PRs rewriting the
same hot files. Every PR must follow these rules:

- **Branch from the latest `origin/main`**, and rebase onto it again right
  before opening the PR. The pre-check bot comments when a PR is 20 or more
  commits behind.
- **One issue per PR.** Put `Closes #N` in the body. Do not bundle unrelated
  fixes; open another PR.
- **Never hand-edit generated files.** `docs/compat/PARITY_AUDIT.json` and
  `docs/compat/PARITY_MATRIX.md` come from `python3 oracle/audit_parity.py`.
  Run `scripts/setup-git.sh` once per clone so merges regenerate them.
- **Run `scripts/pre_pr.sh` before opening the PR** when you have a shell
  (it runs cargo through `scripts/cargo-safe`, which enforces the memory
  limit on this PC). Agents without a shell (for example GitHub MCP only)
  must say so in the PR and rely on CI.
- **List the hot files you touched** in the PR template. Hot files are
  `crates/rustscrapling-fetch/src/lib.rs`, `crates/rustscrapling-fetch/src/learning.rs`,
  `crates/rustscrapling-cli/src/network.rs` and
  `crates/rustscrapling-cli/src/browser_adapter.rs`. Keep changes there as
  small as possible, and prefer constructors over struct literals for
  `FetchError` / `FetchResponse` so a new field does not break other PRs.
- **Heavy CI runs only on integration PRs** (`integrate/*`), on `main` and
  with the `full-ci` label. A normal PR is green when parity, RustSec and the
  `linux` job pass. Real-Chrome failures surface in the integration train,
  which drops the PR and labels it `needs-rebase`.
- Labels: `ready` (reviewed; may join the next integration train),
  `needs-rebase`, `full-ci`, `windows`, and the lanes `lane:fetch`,
  `lane:browser`, `lane:cli`, `lane:extract`, `lane:mcp`. Aim for at most one
  open PR per lane at a time.
