# G-07 real-page corpus: sources and licences

This directory holds the frozen snapshot of the real-page part of the G-07
evaluation (Plan.md 6.1/6.2: main-content extraction must keep at least 95% of
the evaluation words and produce no more characters than the pinned upstream
`main_content_only`, with no article loss and no injected script text).

- `sources.json` — the declared corpus: URL, site, licence, category, language
  and the selector *profile* used to compute the reference text.
- `MANIFEST.json` — what the workflow actually fetched: date, status, byte
  size, SHA-256, final URL, and exclusions.
- `pages/<slug>.html` — the frozen HTML used by every later evaluation.

Nothing here was downloaded from the development PC. The pages are fetched by
`.github/workflows/g07-extraction.yml` (GitHub Actions, Ubuntu runner), which
also produces the upstream output, the RustScrapling output and the result
JSON. The snapshot is then committed so that the measurement is reproducible
without network access.

## How a page may enter this corpus

1. The licence allows redistribution of the HTML, with attribution kept next
   to the file (see the table below and `pages/ATTRIBUTION.md`).
2. The page needs no login, no paywall and no JavaScript execution.
3. The site's terms do not forbid automated retrieval of a single public page.
   No site receives more than one request, with at least 1.5 s between
   requests, using a descriptive `User-Agent` that names this project.
4. The response body is at most 512,000 bytes. Larger responses are recorded
   in `MANIFEST.json` as `excluded` and are not stored: truncating HTML would
   change the task for every extractor. The corpus therefore lists more
   candidates than it needs, and the evaluation requires at least 40 usable
   pages.

## Categories

`article`, `listing`, `techdoc` (documentation with code), `table`, `forum`,
`product`, `news`, `gov`, `japanese`. The evaluation reports the spread so that
a regression on one page shape cannot hide behind a good average.

## Licences

| Site | Pages | Licence | Why redistribution is allowed |
| --- | --- | --- | --- |
| Wikipedia / Wikipedia portals and talk pages | 23 | CC BY-SA 4.0 | Free redistribution with attribution and share-alike; retrieved through the public `api/rest_v1` HTML endpoint or the normal article URL. |
| Project Gutenberg | 8 | Public domain (US) | The book pages and texts are public domain; Gutenberg allows downloading and redistributing the texts. |
| docs.python.org | 7 | PSF-2.0 | The Python documentation licence permits reproduction with the PSF notice retained. |
| doc.rust-lang.org (Book, Reference, Cargo) | 5 | MIT OR Apache-2.0 | The Rust books are dual-licensed for reuse with attribution. |
| MDN Web Docs | 4 | CC BY-SA 2.5 | MDN content is CC BY-SA 2.5; reuse with attribution. |
| RFC Editor | 2 | IETF Trust BSD-style | RFC texts may be reproduced freely with the IETF Trust notices. |
| PyPI project pages | 3 | Project licences (Apache-2.0, BSD-3-Clause) | PyPI serves project descriptions publicly; the descriptions keep their own permissive licences. |
| USGS, NOAA | 2 | Public domain (17 USC 105) | Works of the US federal government are not subject to copyright. |
| 総務省統計局, 気象庁, 国土交通省, 環境省 | 4 | 政府標準利用規約(第2.0版) | Japanese government standard terms, compatible with CC BY 4.0. |
| sqlite.org, lua.org, postgresql.org, kernel.org | 4 | Public domain / MIT / PostgreSQL / GPL-2.0 | Documentation pages whose reuse is permitted by the project's own licence. |

`pages/ATTRIBUTION.md` repeats the per-file attribution. If a page is later
found to be non-redistributable, delete its entry from `sources.json`, its file
and its attribution line, then re-run the workflow.
