# RustScrapling 日本語ガイド

RustScrapling は Python 製スクレイピングフレームワーク Scrapling の高速・省メモリな Rust 再実装です。単一バイナリで CLI・常駐デーモン・MCP サーバとして動作します。

## 主なコマンド

- `rustscrapling get <URL>`: HTTP 取得と本文抽出（`--format json|md|text|html`）
- `rustscrapling auto <URL>`: HTTP → ブラウザの段階的自動選択とサイト別学習
- `rustscrapling scrape <URL>`: Firecrawl `/scrape` 互換 JSON 出力
- `rustscrapling crawl <spec.toml>`: 並列クローラ実行
- `rustscrapling skills get`: バイナリと版数一致した `SKILL.md` を出力
- `rustscrapling mcp`: 16 ツール搭載の MCP サーバを起動

## Python Scrapling からの移行手順

1. `rustscrapling` 単一バイナリをビルドまたは配布パッケージから導入します。
2. 既存の `Selector.css` / `xpath` / `adaptive` の SQLite DB（`--storage-file`）はそのまま引き継げます。
3. 高度なサイト別レシピや外部検索プロバイダは別リポジトリ `iiinno/RustScrapling-LimitBreak` のプラグインとして導入できます。
