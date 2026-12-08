# リサーチスタック実運用比較・v0.1.3 総括レポート（Issue #96）

- **更新日**: `2026-12-09`
- **対象ベースライン**: `main` @ `85c946d`（`v0.1.3`）
- **比較対象**: 本家 `D4Vinci/Scrapling` v0.5（pin `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`、`Fetcher` / `StealthyFetcher`）
- **安全境界**: 稼働中の `/home/inouemasaki/services/research-stack/` バイナリ・daemon・設定は一切変更せず、公開済み実測アーティファクト（`bench/results/public/`・`docs/AGENT_EVAL_REPORT_v0.1.3.md`）と再現スクリプト（`bench/compare_research_ops.py`）に厳密に根拠を限定しています。

---

## 1. Issue #96 達成項目と証跡の対応

| 要件（Issue #96） | 状況 | 根拠・関連 PR / Issue |
|---|---|---|
| テーマを決めて実運用調査を行い、失敗・遅延・本文の質を記録 | **完了** | PR #260（`b90bdd0`）、`bench/results/public/research-ops-20261207.{jsonl,md}`（12 URL × 3 ツール = 36 試行） |
| 同一 URL を本家 Scrapling v0.5 でも取得し結果を並べる | **完了** | `bench/compare_research_ops.py`、`research-ops-20261207.md`、公開公平 39 URL（`REPORT-20261204.md`）、50 URL 比較（`docs/STATUS.md`） |
| 見つかった改善点を Issue 化・修正検証 | **完了** | R11/R12 → **#261**（PR #262 `c45abce` で修正・`issue-110-261-c01-c02-c04-20261208.jsonl` で 5/5 検証済）、R12 cold 遅延 → **#110**（PR #259/#262 で解決）、Reddit Obscura 遅延 → **#85**（継続追跡）、R08 判定ノイズ → 本 PR で `title_expected_found` 診断を追加 |
| `v0.1.3`（`rscr` AI-Native 改善）を踏まえた比較と再現手順の整備 | **完了** | 本文書、`docs/AGENT_EVAL_REPORT_v0.1.3.md`、`bench/compare_research_ops.py`（`--with-ai-native` / `--meta-out` / `--compare-jsonl`） |

---

## 2. 本家 Scrapling v0.5 との実測比較サマリ

### 2.1 実運用テーマ比較（12 URL × 3 ツール = 36 試行、PR #260 `5b885f5`）

テーマ: **「Rust 非同期ランタイム・Web クローリング・ブラウザ自動化エコシステム調査」**（`bench/results/public/research-ops-20261207.md`、timeout 25 s、URL ごとにツール順回転、経路失敗 0）。

| ツール | 成功 (ok/n) | 成功 p50 / p90 (s) | 本文中央値 (chars) | 非 ok 内訳 |
|---|---:|---|---:|---|
| `rustscrapling_auto` (`5b885f5`) | 10/12 (83.3%) | **0.61 / 2.84** | 3,516 | `empty=1` (R08), `timeout=1` (R11) |
| `scrapling_fetcher` (`0.5`) | 11/12 (91.7%) | 0.61 / 1.67 | 4,764 | `captcha=1` (R11) |
| `scrapling_stealthy` (`0.5`) | 8/12 (66.7%) | 7.92 / 12.71 | 8,976 | `block=1` (R10), `timeout=3` (R07, R08, R12) |

### 2.2 既存の大規模比較ベースライン（`docs/STATUS.md` / `bench/results/public/REPORT-20261204.md`）

| 比較スイート | RustScrapling | 本家 Scrapling v0.5 (`StealthyFetcher`) | 本家 Scrapling v0.5 (`Fetcher`) |
|---|---|---|---|
| 公開公平ベンチマーク（39 URL × 5 回 = 195 試行） | **97.4% (190/195)** | 87.2% (170/195) | 79.0% (154/195) |
| リサーチスタック経由 50 URL 比較（`75b79ec` run12 vs run1） | **45/50**（p50 **0.62s** / p90 **5.9s**） | 44/50（p50 8.8s / p90 12.6s） | — |

---

## 3. PR #260 で検出された課題の追跡と `v0.1.3`（`85c946d`）時点の解決状況

PR #260（`5b885f5`）で抽出された 4 つの観察点は、`v0.1.3`（`85c946d`）までに以下のように解消・切り分けされました。

| 対象 URL / 事象 | `5b885f5` 時点の症状 | `v0.1.3`（`85c946d`）時点の状態と根拠 |
|---|---|---|
| **R11** (`scrapingcourse.com/cloudflare-challenge`) | `browser` 段が `22,000 ms` で `stage_timeout`、続く `headed` 段も `Obscura has no headed mode` にマスク（本家 `scrapling_stealthy` は `12.71s` ok） | **解決済（#261 / PR #262 `c45abce`）**。`bench/results/public/issue-110-261-c01-c02-c04-20261208.jsonl` の 5 回実測で `rustscrapling_cold` が **5/5 ok、p50 6.17s**（本家 `scrapling_stealthy` `12.71s` 比約 2.06 倍高速、素の Playwright は `0/5 block`）。C02（`antibot-challenge`）も **5/5 ok、p50 6.67s**。 |
| **R12** (`nowsecure.nl`) | `12.21s`（成功だが 10 秒超遅延。本家 `scrapling_stealthy` は `33.04s` timeout） | **解決済（#110 / PR #259・#262）**。`issue-110-261-c01-c02-c04-20261208.jsonl` で `rustscrapling_cold` が **5/5 ok、p50 6.27s**（約半減）。 |
| **R08** (`gigazine.net/`) | `0.13s` で 2,867 文字・見出し 40 件を取得したが、本文抽出器が `<header>` ロゴ `"GIGAZINE"` を除去したため `expected_text` 判定で `empty` 扱い（本家 `scrapling_stealthy` は `33.04s` timeout） | **診断改善済（本 PR）**。ベンチマークの公平性（`verdict.decide`）を維持しつつ、`bench/compare_research_ops.py` に `title_expected_found` 診断を追加し、`<header>` 除去による偽 `empty` と真の空取得を自動区別できるようにした。 |
| **R06 / R07 / R10**（Zenn / Qiita / Reddit） | Zenn は `scrapling_fetcher` が 302 文字の薄いシェルだったのに対し `rustscrapling_auto` は自動でブラウザ段へ昇格（`2.84s` / 3,066 文字）。Qiita・GIGAZINE は `scrapling_stealthy` が `33.04s` timeout、Reddit は `block`（`rustscrapling_auto` は `1.02s` HTTP ok） | RustScrapling の自動段上げが有効。Obscura 経由で Reddit が 22–30 秒かかるエッジケースは **#85** で継続追跡。 |

---

## 4. `v0.1.3`（`rscr`）AI-Native 改善の運用価値（本家 Scrapling v0.5 との構造差）

PR #260（`5b885f5`）以降の **PR #264–#276**（`v0.1.3` @ `85c946d`）により、リサーチスタック・AI エージェント運用における「取得後のコンテキスト消費と探索ターン数」が大きく改善しました。

### 4.1 機能・運用面の構造比較

| 観点 | RustScrapling `v0.1.3`（`rscr`） | 本家 Scrapling v0.5 |
|---|---|---|
| 自動ティア昇格（HTTP → Browser → Stealth） | `rscr auto` 単一コマンドで自動昇格・ホスト学習・CF clearance 再利用 | `Fetcher` / `StealthyFetcher` を呼び分け（`StealthyFetcher` は全 URL ブラウザ起動で p50 `7.92s`） |
| 段階的開示（Progressive Disclosure） | `--outline --md`（slug ID + 推定トークン付見出し一覧）→ `--section <id1,id2>` 複数セクション抽出 | 未搭載（全文 HTML/text 取得後に呼び出し側で加工） |
| リンク・構造抽出とバッチ圧縮 | `--fields links`（`<nav>` 含む重複除去リンク）、`--stdin --md --max-chars` コンパクト NDJSON、`rscr research --md`（来歴・重複除去） | 未搭載（生 HTML / テキスト出力） |
| エラー回復とセキュリティ境界 | 4xx/5xx `FetchError::body_excerpt`（500 文字）、`--wrap-untrusted` プロンプトインジェクション隔離、MCP `auto_fetch` / `auth_status` / `auth_request` | 例外／HTTP ステータスのみ |

### 4.2 `v0.1.3` 実サイトリサーチ・トークン効率実測（`docs/AGENT_EVAL_REPORT_v0.1.3.md`、`main` @ `6894596`）

同一モデル（Magpie DeepSeek `temperature=0.0`）・同一ハーネス（`mini-swe-agent 2.4.6`、ネットワーク有効 Arch Linux サンドボックス）での Loop 1–5 A/B 結果:

| ベンチマークスイート | 初期ベースライン | `v0.1.3` 最適化後 | トークン削減 | 主な運用改善 |
|---|---:|---:|---:|---|
| Standard (`T01`–`T06`) | 77,434 tok (34 turns) | **19,108 tok (15 turns)** | **-75.32%** | `body_excerpt`、コンパクト `--outline --md`・`--stdin --md`、`rscr skills get --compact` |
| Hard / Scale (`T07`–`T10`) | 50,367 tok (21 turns) | **31,292 tok (16 turns)** | **-37.87%** | 複数 `--section`、`-o` レシート行数・先頭プレビュー（`T10` `-53.79%`） |
| Live Deep Research (`T11`) | 58,536 tok (8 turns, 2 err) | **24,952 tok (6 turns, 0 err)** | **-57.37%** | `--fields links` で 404 推測を排除（`5,321.5 -> 2,495.2` tok/page） |
| Cross-Domain Research (`T12`) | 124,852 tok (11 turns, 12 dup) | **71,066 tok (8 turns, 7 dup)** | **-43.08%** | `--stdin --md --max-chars` 空 Markdown 修正（`6,242.6 -> 4,180.4` tok/page） |

統合 12 タスク回帰（`full_suite_t01_t12_6894596`）では、シェル実行 **61/62（98.4%）が `rscr`**、`curl`/`wget` 等へのフォールバック **0 件**、**10 ドメイン・57 ユニークページ**取得で `4,697.8` tok/page、プロンプトキャッシュヒット率 `68.21%`、総推定コスト `$0.01659` を確認済みです。

---

## 5. 再現手順と本番 `research-stack` 切替チェックリスト

### 5.1 ローカル実機での `v0.1.3` 再計測（`research-stack` 非接触）

Chrome for Testing・Obscura・`_workspace/bench-venv`（本家 Scrapling v0.5）が揃った Linux 環境で、以下を実行すると `v0.1.2`（`research-ops-20261207.jsonl`）との差分表および `.meta.json` 再現メタデータまで一括生成できます。

```bash
# 1. 12 URL × 5 ツール（auto / auto --md / auto --outline --md / scrapling_fetcher / scrapling_stealthy）
RUSTSCRAPLING_BIN="$HOME/.cache/rs-target/release/rustscrapling" \
  _workspace/bench-venv/bin/python bench/compare_research_ops.py \
    --with-ai-native \
    --iterations 1 \
    --timeout 25 \
    --git-sha "$(git rev-parse --short HEAD)" \
    --note "v0.1.3 refresh; research-stack untouched" \
    --jsonl-out bench/results/public/research-ops-v013.jsonl \
    --meta-out bench/results/public/research-ops-v013.meta.json \
    --md-out bench/results/public/research-ops-v013.md

# 2. PR #260 ベースライン（5b885f5）との A/B 差分レポート生成
python3 bench/compare_research_ops.py \
  --compare-jsonl \
    bench/results/public/research-ops-20261207.jsonl \
    bench/results/public/research-ops-v013.jsonl
```

### 5.2 本番 `research-stack` への `v0.1.3` 切替チェックリスト（運用時）

本 PR では安全境界として `/home/inouemasaki/services/research-stack/` を一切触っていません。本番更新時は以下を順に行います。

1. `v0.1.3` リリースバイナリ（または `main` @ `85c946d` 以降）を `~/services/research-stack/bin/rustscrapling` へ配置し、`rustscrapling.VERSION` を更新する。
2. `systemctl --user restart research-rustscrapling.service` 後に `rustscrapling doctor` と daemon `status`（`MemoryMax=5G`、`TasksMax=1024`）を確認する。
3. 上記 5.1 の `--compare-jsonl` で R11/R12 の `ok` 維持・p50 劣化なし・経路失敗 0 を確認したうえで Issue #96 をクローズする。
