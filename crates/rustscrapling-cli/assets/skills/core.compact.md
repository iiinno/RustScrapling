# RustScrapling (`rscr`) v{{VERSION}} — 14-Command Web Acquisition CLI
1. Research: `rscr research "<q>" --max-urls 6 --max-chars 4000 --md` (uses `$RUSTXNG_ENDPOINT` or swarm; cited Markdown).
2. Single URL/file: `rscr auto <URL|FILE> --md --max-chars 2000` (`--query "<terms>"`, `--tier auto|http|browser|stealth`; shorthand `rscr <URL> --md`).
3. Vertical (no login): `rscr source <x|reddit|social|media|images|official> ...`
   - X bulk: `rscr source x search "<q>" --broad --posts-only --limit 25 --sort likes --md`
4. Batch/long: `printf '%s\n' U1 U2 | rscr auto --stdin --query "<terms>" --md --max-chars 1500` (NDJSON); `--outline --md` -> `--section s1,s2 --md`.
5. Crawl/DOM/Playbook: `rscr crawl <spec|map|replay>`, `rscr select`, `rscr playbook <distill|adapter|list|run>`, `rscr auth [vault]`, `rscr daemon`.
6. Discipline: `--md --max-chars N` caps stdout cleanly (`-o FILE`); NEVER append `2>&1 | head`/`tail`/`grep`/`jq`; `rscr <cmd> --help-json`.
