# 実運用テーマ比較レポート（Issue #96）

- **調査テーマ**: Rust 非同期ランタイム・Web クローリング・ブラウザ自動化エコシステム調査
- **計測日時**: `2026-12-07T15:17:20Z`
- **RustScrapling SHA**: `5b885f5`
- **条件メモ**: 稼働中 research-stack daemon/binary には未接触。ローカルビルド済み main (5b885f5) の auto --direct と _workspace/bench-venv の本家 scrapling 0.5 (Fetcher / StealthyFetcher) を各 URL でツール順回転して 1 回ずつ比較。

## ツール別サマリ

| ツール | 成功 (ok/n) | 経路失敗 | 成功 p50 / p90 (s) | 本文中央値 (chars) | ノイズ兆候 (ok内) | 非ok内訳 |
|---|---:|---:|---|---:|---:|---|
| `rustscrapling_auto` | 10/12 (83.3%) | 0 | 0.61 / 2.84 | 3,516 | 0 | empty=1, timeout=1 |
| `scrapling_fetcher` | 11/12 (91.7%) | 0 | 0.61 / 1.67 | 4,764 | 0 | captcha=1 |
| `scrapling_stealthy` | 8/12 (66.7%) | 0 | 7.92 / 12.71 | 8,976 | 0 | block=1, timeout=3 |

## URL 別結果（最終試行）

| ID | 分類 | 対象 | `rustscrapling_auto` | `scrapling_fetcher` | `scrapling_stealthy` |
|---|---|---|---|---|---|
| R01 | docs | The Rust Book (Ownership) | ok 0.09s / 24,346c h=12 (http) | ok 0.44s / 25,524c (http) | ok 7.64s / 29,052c (stealth-browser) |
| R02 | docs | Tokio Tutorial | ok 0.80s / 6,066c h=11 (http) | ok 1.03s / 6,771c (http) | ok 7.64s / 6,978c (stealth-browser) |
| R03 | docs | MDN HTTP 403 | ok 0.13s / 1,499c h=6 (http) | ok 0.37s / 11,538c (http) | ok 7.59s / 10,975c (stealth-browser) |
| R04 | github | GitHub D4Vinci/Scrapling | ok 0.77s / 22,294c h=39 (http) | ok 0.39s / 28,273c (http) | ok 11.50s / 30,707c (stealth-browser) |
| R05 | github | GitHub RustScrapling Releases | ok 0.16s / 12,545c h=12 (http) | ok 1.54s / 16,614c (http) | ok 8.20s / 17,488c (stealth-browser) |
| R06 | jp_tech | Zenn Rust Topics | ok 2.84s / 3,066c h=1 (browser) | ok 0.61s / 302c (http) | ok 8.45s / 3,464c (stealth-browser) |
| R07 | jp_tech | Qiita Rust Tag | ok 0.24s / 907c h=11 (http) | ok 0.45s / 2,480c (http) | timeout 33.04s / 0c |
| R08 | jp_tech | GIGAZINE Top | empty 0.13s / 2,867c h=40 (http) | ok 0.45s / 3,703c (http) | timeout 33.04s / 0c |
| R09 | community | Hacker News | ok 0.45s / 3,967c (http) | ok 0.75s / 4,046c (http) | ok 7.09s / 4,046c (stealth-browser) |
| R10 | community | Reddit r/rust | ok 1.02s / 776c (http) | ok 1.68s / 4,764c (http) | block 7.17s / 143c (stealth-browser) |
| R11 | bot | ScrapingCourse CF Challenge | timeout 22.61s / 0c | captcha 0.63s / 58c (http) [js_required,bot_check] | ok 12.71s / 120c (stealth-browser) |
| R12 | bot | nowsecure.nl | ok 12.21s / 43c h=4 (browser) | ok 1.67s / 56c (http) | timeout 33.04s / 0c |

## 検出された課題・観察点（自動抽出）

- **R08 (GIGAZINE Top)**: `rustscrapling_auto` が `empty`（0.13s, status=200, tier=http）
- **R11 (ScrapingCourse CF Challenge)**: `rustscrapling_auto` が `timeout`（22.61s, status=None, tier=None） — `source_refused: Source refused the request (WAF: cloudflare); then browser tier failed (stage_timeout): browser tier timed out after 22000ms; headed tier failed (transport): Obscura has no headed mode`
- **R12 (nowsecure.nl)**: 成功したが遅延あり（12.21s, tier=browser）
