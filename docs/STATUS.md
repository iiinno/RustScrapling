# RustScrapling の現在地（2026-12-09）

この文書は、リポジトリと配備の今の状態を 1 か所にまとめたものです。方針は `docs/PRINCIPLES.md`、決定の経緯は `docs/DECISIONS.md` にあります。`docs/archive/HANDOFF.md`（2026-11-03）と `docs/archive/IMPLEMENTATION_STATUS.md`（2026-11-03）は当時の記録で、内容は古くなっています。

## リポジトリ・リリース

- 最新リリースは **[v0.2.0](https://github.com/iiinno/RustScrapling/releases/tag/v0.2.0)**（2026-12-12、ログイン不要 X 本格リサーチエンジン・AI Agent Tool-Use Mastery 10ループ最適化 `62.1 → 76.4/100`・所要時間 `-46.8%`・fat-LTO Peak RSS `26.9 MB`・Auto-API Distiller / HAR-to-API・TLS/H2 輸送層整合・Persona 一貫性・Read-Only Auth Vault・実プロファイル継承・アプリクライアント層・Semantic Web-Git・Local Research Brain・Cross-Document Dossier・`rscr verify`・公的統計/新興SNS/字幕/Canvas抽出・`tear-pbt` 12不変条件テスト・`#350` 全面リファクタを統合。詳細は [`docs/TECHNICAL_REPORT_v0.2.0.md`](TECHNICAL_REPORT_v0.2.0.md)）です。
- 開発は `main` だけで行います。変更は作業ごとのブランチとワークツリーで作り、PR を `main` へマージします。マージ済みのブランチは消します。
- 公式サイト（概要 `/` と技術レポート `/report/`）は `site/` と `.github/workflows/pages.yml` にあります（#116）。
- バージョン・edition・ライセンスはルート `Cargo.toml` の `[workspace.package]` で一元管理し、リリースワークフローでは `scripts/build_static_libxml2.sh` で `libxml2` 2.14.6 を静的リンクします。

## 構成

- クレートは 11 個です（adaptive、browser、cli、daemon、dom、extract、fetch、http、mcp、select、spider）。
- 取得の段は HTTP、ブラウザ、Headed の 3 つです。自動の段階上げ（`auto`）は HTTP から始め、本文が薄いときやブロックされたときに上の段へ上がります。学習済みホストの再試行では HTTP とブラウザを投機的に並走できます（#93、#103、#114、#216）。
- ブラウザの既定は **Obscura 0.2.8** です（#140）。Chrome は Cloudflare および対応 6 WAF ベンダーの challenge を見たページだけに使います（D-041、D-061）。`rustscrapling install all` で双方を一括導入、`rustscrapling doctor` で環境診断できます。
- Chrome が越えた Cloudflare の clearance は、同じ UA・同じ出口 `(host, egress)` の HTTP で再利用します（D-049、D-052、#69、#119）。
- daemon は取得の段と要求ごとのテレメトリをホストごとに覚え（#68、#120）、再起動の直後と 10 分ごとに HTTP から試し直します（D-050）。待機中のブラウザはアイドル時間超過で自動回収し、`status` に回収・再起動回数を出します（#109、#117）。大きい応答ボディは base64 符号化で 48 MiB まで返せます（#204、#214）。
- PDF 抽出は pure-Rust で R2–R6 空パスワード復号・CMap/Flate/サイクル耐性・64 KiB `chardetng` 上限を備え、`md` / `get` とも型付きエラー（`pdf_encrypted` / `pdf_image_only` / `output_too_large`）を返します（#202、#211、#212、#218、#223）。
- 抽出系は反復走査と深さ上限（`MAX_HTML_NESTING_DEPTH = 128`）、GitHub blob `rawLines` 抽出（#213）、独立仕様書 TOC 救済（#224）、`--max-chars` の `paragraphs`/`headings` 双方の切り詰め（#222）、オプトイン Tier 0 構造データ抽出（#67、#115、#215）を備えます。
- playbook・`low-load`/`reliability`/`research` プロファイル・`RUSTSCRAPLING_PROXIES` 切替を標準化し、LimitBreak は `speed` と challenge hook に限定（#121、PR #230、D-062）。`FetchError` / `FetchResponse` は `#[non_exhaustive]` かつビルダー生成に統一済み（#184、PR #227）、`fetch/src/lib.rs` は役割別モジュールへ分割済み（2,289 → 227 行、#187、PR #229）。

## 配備

- リサーチスタックの取得層は RustScrapling だけです。配備先は `~/services/research-stack/bin/rustscrapling` で、版は同じ場所の `rustscrapling.VERSION` に書いてあります。
- daemon は systemd のユーザーサービス `research-rustscrapling.service`（`MemoryMax=5G`、`TasksMax=1024`）です。Router は `iiinno/research-stack` の `router/` にあります。

## 取得の実測

### 公開公平ベンチマーク（2026-12-04、#94、#111）

`bench/results/public` の 39 URL × 8 ツール × 5 回（計 195 試行）の結果です。

| ツール | 取得率 | 成功数 |
|---|---:|---:|
| RustScrapling（cold / warm） | 97.4% | 190/195 |
| camoufox | 91.3% | 178/195 |
| 本家 Scrapling v0.5 StealthyFetcher | 87.2% | 170/195 |
| playwright | 87.2% | 170/195 |
| curl_cffi | 79.5% | 155/195 |
| 本家 Scrapling v0.5 Fetcher | 79.0% | 154/195 |
| crawl4ai | 77.9% | 152/195 |

### リサーチスタック経由の 50 URL 比較

固定の 50 URL（日本語のサイトと bot 対策のあるサイトを含む）で、リサーチスタック経由の取得を比べています。成功の判定は、2xx、見える文字が 120 字以上、ボット確認の文言なし、です。

| 対象 | 成功 | 成功時の所要時間（中央値 / 90 パーセンタイル） |
|---|---|---|
| RustScrapling（2026-12-04、run9、main 6e885f7） | 45/50 | 0.65 秒 / 4.7 秒 |
| RustScrapling（2026-12-04、run12、main 75b79ec） | 45/50 | 0.62 秒 / 5.9 秒 |
| 本家 Scrapling v0.5 StealthyFetcher（2026-12-03、run1） | 44/50 | 8.8 秒 / 12.6 秒 |

- 成功した取得のうち、約 7 割は HTTP 段です（run12 で 34 件、ブラウザ段 11 件）。
- 本家が落とし、RustScrapling が取れるもの: techcrunch.com、nytimes.com、asahi.com。
- 両方が落とすもの: nowsecure.nl、g2.com。reddit.com は本家が落とし、RustScrapling は Obscura で 22〜30 秒かかり、時間切れになることがあります（#85。RustScrapling 側の早期プローブは #113 で対応済み）。
- RustScrapling が時々落とすもの: amazon.co.jp（結果が揺れる）。
- scrapingcourse.com/cloudflare-challenge と stackoverflow.com は、Chrome の既定タブを使い回した後に 30 秒の制限に当たることがありました。#89（D-057）と #90（D-058）で直し、run12 ではどちらも約 12 秒で通りました。本家は cloudflare-challenge に 18.5 秒かかります。
- run10〜run12 では、Router の DNS 解決が 4 秒で時間切れになる失敗が毎回 1〜3 件出ています（run12 では nhk.or.jp、itmedia.co.jp、g2.com）。取得層に届く前の失敗で、原因は調べていません。

### 実運用テーマ比較・本番 `v0.1.4` 監査（#96）

- 12 URL × 3 ツール（36 試行）の初期比較は [`bench/results/public/research-ops-20261207.md`](../bench/results/public/research-ops-20261207.md)（PR #260）、`v0.1.3` 総括は [`docs/RESEARCH_OPS_COMPARISON_v0.1.3.md`](RESEARCH_OPS_COMPARISON_v0.1.3.md) にあります。
- 2026-12-10 に本番 `~/services/research-stack/` が `v0.1.4`（`1b895f0`）へ更新済みであることを受け、2026-12-11 に読み取り専用の本番稼働監査（`daemon status` 750 リクエスト / エラー 8 件・成功率 98.93%、`doctor` 正常）と 12 URL × 5 ツール（60 試行）の本家 Scrapling v0.5 再比較を完了しました（[`docs/RESEARCH_OPS_AUDIT_v0.1.4.md`](RESEARCH_OPS_AUDIT_v0.1.4.md)、[`bench/results/public/research-ops-20261211-v014.md`](../bench/results/public/research-ops-20261211-v014.md)）。`rustscrapling_auto_md` は **12/12 (100.0%)**（p50 `0.43s`）、`rustscrapling_auto` は p50 `0.34s`（R11 `ok` 9.98s / R12 `ok` 6.93s、本家 `StealthyFetcher` は 8/12・p50 `8.24s`）を確認しています。

## 主な開いている issue

- 性能・運用: #85（Obscura 側の再計算調査）。

## 作業の決まり

- 手元の cargo は `systemd-run --user --scope` でメモリを制限し、`nice` と `timeout` を付けて走らせます。ブラウザの試験はシェルの `LD_PRELOAD` を外すため `env -i` で環境を絞ります。
- pub fn を変えたら `python3 oracle/audit_parity.py` と `bash scripts/quick_checks.sh` を実行します。
- 試験は修正前に落ちることを確かめてから入れます。実 Chrome の試験は `#[ignore]` で、CI の Chrome ジョブが `--ignored` で走らせます。
