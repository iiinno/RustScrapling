# RustScrapling (`rscr`) v{{VERSION}} — 14-Command Web Acquisition CLI
1. Web research: `rscr research "<q>" --max-urls 6 --md` (uses `$RUSTXNG_ENDPOINT` or swarm; cited Markdown).
2. Single URL / file: `rscr auto <URL|FILE> --md` (`--tier auto|http|browser|stealth`, `--method GET|POST|PUT|DELETE`; shorthand `rscr <URL> --md`).
3. Vertical sources (no login): `rscr source <x|reddit|social|media|images|official> ...`
   - X bulk: `rscr source x search "<q>" --broad --posts-only --limit 25 --sort likes --md`
4. Batch & long docs: `printf '%s\n' U1 U2 | rscr auto --stdin --query "<terms>" --md --max-chars 1500`; `--outline --md` -> `--section s1,s2 --md`.
5. Crawl/DOM/Playbook: `rscr crawl <spec|map|replay>`, `rscr select`, `rscr playbook <distill|adapter|list|run>`, `rscr auth [vault]`, `rscr daemon [session|network|learning]`.
6. Discipline: ALWAYS use `--md` & `--max-chars N` (`-o FILE`); NEVER pipe `| head`/`tail`/`grep`/`jq`; `rscr <cmd> --help-json`.
