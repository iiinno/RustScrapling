# RustScrapling Compatibility Matrix

## 1. Python Scrapling (v0.5) CLI & Selector Semantics

| 機能 | Python Scrapling | RustScrapling | 備考 |
| :--- | :--- | :--- | :--- |
| HTML5 / libxml2 パース | `Selector(html)` | `rustscrapling select` (`--parser html5` / `--compat`) | `html5ever` 既定、`--compat` で libxml2 |
| CSS / XPath 抽出 | `.css()` / `.xpath()` | `--css` / `--xpath` | `::text` / `::attr(...)` 擬似要素対応 |
| Adaptive 再特定 | `save()` / `relocate()` | `select --auto-save` / `relocate` | SQLite 互換形式 + `--report` 確信度・棄権拡張 |
| 記事抽出・Markdown | `extract` | `md` / `get --format md` | サニタイズ + メタデータ + BM25 順位付け |
| クローラ | `Spider` | `crawl <spec.toml>` | 中断・再開・HostCircuitBreaker 対応 |

## 2. Firecrawl `/scrape` Compatible Adapter

`rustscrapling scrape <URL>` は Firecrawl v1 `/scrape` 互換の JSON 構造（`success`, `data.markdown`, `data.html`, `data.metadata.sourceURL`, `data.metadata.statusCode`）を返します。
