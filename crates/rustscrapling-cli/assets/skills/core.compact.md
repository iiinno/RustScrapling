# RustScrapling (`rscr`) v{{VERSION}} — Research-First Web & X CLI
1. Web research: `rscr research "<q>" --max-urls 6 --md` (uses `$RUSTXNG_ENDPOINT`; fetches & ranks cited Markdown).
2. X research (no login, auto-uses `$RUSTXNG_ENDPOINT`):
   - Bulk (20-50 posts): `rscr x search "<q>" --broad --posts-only --limit 25 --sort likes --md` (`--from @u`, `--since/--until YYYY-MM-DD`, `--lang ja`, `--exclude w`, `--min-likes N`).
   - Profile/thread/trends: `rscr x profile <handle> --md`; `rscr x read <url> --unroll --md`; `rscr x comments <url> --md`; `rscr x trends --md`.
3. Batch drill-down: `printf '%s\n' U1 U2 | rscr auto --stdin --query "<terms>" --md --max-chars 1500`.
4. Long docs: `rscr auto <URL> --query "<terms>" --md` or `--outline --md` -> `--section s1,s2 --md`.
5. Discipline: ALWAYS use `--md` & `--max-chars N` (`-o FILE`); NEVER pipe `| head`/`tail`/`grep`/`jq` or Python to trim; never re-fetch a URL.
6. More: `rscr <cmd> --help-json`; `rscr skills get <research|memory|sources>`.
