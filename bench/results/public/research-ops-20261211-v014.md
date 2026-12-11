# 実運用テーマ比較レポート（Issue #96）

- **調査テーマ**: Rust 非同期ランタイム・Web クローリング・ブラウザ自動化エコシステム調査
- **計測日時**: `2026-12-11T10:27:25Z`
- **RustScrapling SHA**: `1b895f0`
- **条件メモ**: v0.1.4 production binary audit (research-stack untouched, read-only)

## ツール別サマリ

| ツール | 成功 (ok/n) | 経路失敗 | 成功 p50 / p90 (s) | 本文中央値 (chars) | 推定トークン中央値 | ノイズ兆候 (ok内) | 非ok内訳 |
|---|---:|---:|---|---:|---:|---:|---|
| `rustscrapling_auto` | 10/12 (83.3%) | 0 | 0.34 / 6.93 | 3,417 | 2,769 | 0 | empty=2 |
| `scrapling_fetcher` | 11/12 (91.7%) | 0 | 0.54 / 1.47 | 6,500 | 1,625 | 0 | captcha=1 |
| `scrapling_stealthy` | 8/12 (66.7%) | 0 | 8.24 / 14.34 | 8,987 | 2,247 | 0 | block=1, timeout=3 |
| `rustscrapling_auto_md` | 12/12 (100.0%) | 0 | 0.43 / 7.00 | 11,074 | 2,769 | 0 | - |
| `rustscrapling_outline` | 9/12 (75.0%) | 0 | 0.58 / 9.11 | 827 | 207 | 0 | block=1, empty=2 |

## URL 別結果（最終試行）

| ID | 分類 | 対象 | `rustscrapling_auto` | `scrapling_fetcher` | `scrapling_stealthy` | `rustscrapling_auto_md` | `rustscrapling_outline` |
|---|---|---|---|---|---|---|---|
| R01 | docs | The Rust Book (Ownership) | ok 0.13s / 24,346c h=12 (http) | ok 0.49s / 25,524c (http) | ok 7.60s / 29,052c (stealth-browser) | ok 0.12s / 27,962c h=12 (auto-md) | ok 0.08s / 926c (auto-outline) |
| R02 | docs | Tokio Tutorial | ok 1.36s / 6,066c h=11 (http) | ok 0.88s / 6,771c (http) | ok 8.66s / 6,978c (stealth-browser) | ok 0.37s / 7,193c h=11 (auto-md) | ok 0.58s / 707c (auto-outline) |
| R03 | docs | MDN HTTP 403 | ok 0.14s / 1,499c h=6 (http) | ok 0.49s / 11,559c (http) | ok 7.72s / 10,996c (stealth-browser) | ok 0.08s / 2,482c h=6 (auto-md) | block 0.12s / 360c (auto-outline) |
| R04 | github | GitHub D4Vinci/Scrapling | ok 0.15s / 22,052c h=39 (http) | ok 0.36s / 28,027c (http) | ok 10.63s / 30,458c (stealth-browser) | ok 0.71s / 32,691c h=39 (auto-md) | ok 0.21s / 2,306c (auto-outline) |
| R05 | github | GitHub RustScrapling Releases | ok 0.16s / 18,518c h=18 (http) | ok 0.39s / 23,825c (http) | ok 9.13s / 24,699c (stealth-browser) | ok 0.19s / 31,254c h=18 (auto-md) | ok 1.23s / 1,055c (auto-outline) |
| R06 | jp_tech | Zenn Rust Topics | ok 2.72s / 3,036c h=1 (browser) | ok 0.56s / 302c (http) | ok 7.82s / 3,461c (stealth-browser) | ok 2.23s / 20,770c h=1 (auto-md) | ok 2.14s / 43c (auto-outline) |
| R07 | jp_tech | Qiita Rust Tag | ok 0.24s / 907c h=11 (http) | ok 0.53s / 2,492c (http) | timeout 33.04s / 0c | ok 0.24s / 1,996c h=11 (auto-md) | ok 0.22s / 827c (auto-outline) |
| R08 | jp_tech | GIGAZINE Top | empty 0.11s / 2,664c h=40 (http) | ok 0.54s / 3,500c (http) | timeout 33.04s / 0c | ok 0.10s / 15,516c h=40 (auto-md) | ok 0.12s / 5,059c (auto-outline) |
| R09 | community | Hacker News | ok 0.44s / 3,798c (http) | ok 0.79s / 3,879c (http) | ok 7.54s / 3,879c (stealth-browser) | ok 0.49s / 14,955c (auto-md) | empty 0.55s / 0c (auto-outline) |
| R10 | community | Reddit r/rust | empty 0.99s / 3,806c (http) | ok 1.47s / 6,500c (http) | block 7.34s / 143c (stealth-browser) | ok 1.03s / 1,964c (auto-md) | empty 0.92s / 0c (auto-outline) |
| R11 | bot | ScrapingCourse CF Challenge | ok 9.98s / 62c h=2 (browser) | captcha 0.49s / 58c (http) [js_required,bot_check] | ok 14.34s / 120c (stealth-browser) | ok 7.38s / 133c h=2 (auto-md) | ok 8.02s / 173c (auto-outline) |
| R12 | bot | nowsecure.nl | ok 6.93s / 43c h=4 (browser) | ok 4.58s / 56c (http) | timeout 33.04s / 0c | ok 7.00s / 60c h=4 (auto-md) | ok 9.11s / 193c (auto-outline) |

## 検出された課題・観察点（自動抽出）

- **R08 (GIGAZINE Top)**: `rustscrapling_auto` が `empty`（0.11s, status=200, tier=http）
- **R10 (Reddit r/rust)**: `rustscrapling_auto` が `empty`（0.99s, status=200, tier=http）
