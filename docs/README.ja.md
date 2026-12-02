# RustScrapling 日本語ガイド

**RustScrapling** は、Python 製スクレイピングフレームワーク Scrapling を Rust で再実装し、AI エージェントおよび **RustXNG**（SearXNG の Rust 移植）との高親和な取得・抽出・クロール基盤として強化した単一バイナリ CLI / デーモン / MCP サーバです。

## 主な特徴
- **高速・省メモリな取得層**: Phase 0 ベンチマーク（`bench/phase0_suite.py`）で本家 Python Scrapling 比 **p50 約 38 倍高速（5.7 ms vs 217.66 ms）**・**ピーク RSS 約 2.4 分の 1（21.7 MiB vs 51.61 MiB）**・**150 ページクロール CPU 時間約 14 分の 1** を実測。
- **検証可能な来歴と決定的リプレイ**: 抽出ブロックごとに SHA-256 ハッシュ・DOM パス・HTML バイト位置を付与（Markdown 脚注 / JSONL）。`crawl --warc` / `research --warc` で ISO 28500 WARC/1.1（`.warc` / `.warc.gz`）を保存し、`rustscrapling replay` で再現可能。
- **失敗を誤魔化さない Adaptive 再特定**: 校正済み確信度と明示的棄権（`abstained`）、特徴別スコア内訳、JSONL 監査ログを提供。
- **RustXNG ネイティブ連携 (`research`)**: `RUSTXNG_ENDPOINT` を指定するだけで、検索 → 並列取得 → URL 正規化・SHA-256 重複排除 → 引用付き Markdown/JSONL 生成を 1 コマンドで実行。
- **本体と拡張の責任分離 (`RustScrapling-LimitBreak`)**: 外部プロバイダ・プロキシ・サイト別プレイブックは別リポジトリ `iiinno/RustScrapling-LimitBreak` に分離し、本体は型付きプラグイン契約（`contract_version: 1`）と `ring` ChaCha20-Poly1305 AEAD ローカル資格情報ボルトのみを保持。

## クイックスタート
```bash
# 記事を Markdown で取得
rustscrapling get https://example.com --format md

# Firecrawl v1 /scrape 互換 JSON で取得
rustscrapling scrape https://example.com

# RustXNG と連携して並列リサーチ＋引用付き Markdown 生成＋WARC 保存
RUSTXNG_ENDPOINT=http://127.0.0.1:8080/search \
  rustscrapling research "Rust async runtime" --concurrency 6 --warc run.warc.gz

# 保存済み WARC からの決定的リプレイ
rustscrapling replay run.warc.gz --format md

# AI エージェント向けスキル定義 (SKILL.md) を出力
rustscrapling skills get
```

## Python Scrapling からの移行
| Python Scrapling | RustScrapling CLI |
| :--- | :--- |
| `Fetcher.get(url)` | `rustscrapling get <URL>` / `rustscrapling auto <URL>` |
| `scrapling extract get <URL> out.md` | `rustscrapling extract get <URL> out.md` |
| `Selector.css()` / `.xpath()` | `rustscrapling select <HTML> --css ...`（`--compat` で libxml2 互換） |
| `Selector.relocate()` | `rustscrapling relocate <HTML> --id <ID> --report --min-confidence 0.5` |
| `Spider` | `rustscrapling crawl <spec.toml> --warc out.warc.gz` |
| `scrapling mcp` | `rustscrapling mcp` |

詳細は `docs/COMPAT.md` を参照してください。
