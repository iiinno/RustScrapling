# RustScrapling Phase 0 Benchmark Suite

`bench/phase0_suite.py` は、`RustScrapling`（現 `main` / PR #9 以前）と本家 Python `Scrapling` を同一マシン・同一モック対象・同一条件で比較計測するための再現可能なベンチマークスイートです。

## 計測項目
1. **取得成功率 & 失敗分類**（12 ターゲット × `N` 試行）
   - 成功条件: `HTTP 2xx` **かつ** 期待する本文マーカーの検出（ステータスコードのみでは成功としない）
   - 対象カテゴリ: `article`、`ec`、`forum`、`docs`、`japanese_portal`、`japanese_ec`、`japanese_forum`、およびエッジケース（`blocked_403`、`challenge_cf`、`empty_shell`、`selector_mismatch`、`timeout_slow`）
   - 失敗分類: `connection_error` / `blocked_response` / `challenge_page` / `timeout` / `empty_extraction` / `selector_mismatch`
2. **抽出品質（Token F1）**
   - `fixtures/extraction/` および日本語 EC・フォーラムを含むカテゴリ別 Token F1 とマクロ平均
3. **速度・資源消費・成功 1 ページあたりコスト**
   - `p50` / `p95` レイテンシ、`mean_cpu_ms`、`peak_rss_mib`
   - 単一コスト指標:
     $$\text{CostPerSuccess} = \frac{\sum_{i=1}^{N_{\text{trials}}} \left( w_{\text{tier},i} \cdot \text{attempts}_i + \frac{\text{wall\_ms}_i}{1000} + 0.5 \cdot \frac{\text{cpu\_ms}_i}{1000} + 0.01 \cdot \text{peak\_rss\_mib}_i \right)}{N_{\text{success}}}$$
4. **150 ページ並列クロール（`concurrency = 8`）**

## 1 コマンド再実行手順
```bash
cargo build --release --locked -p rustscrapling-cli
python3 bench/phase0_suite.py --trials 3 --crawl-pages 150 \
  --upstream-repo /path/to/Scrapling --upstream-python /path/to/venv/bin/python
```
出力は `bench/results/phase0_raw.json`、`bench/results/phase0_summary.json`、`bench/results/phase0_report.md` に生成されます。
本家と比べないときは `--upstream-*` を省きます。その場合、報告には「比較なし」と書かれます。

各出力には計測条件(`metadata`)を書き込みます。内容は、計測したコミットと未コミットの変更の有無、バイナリの sha256 と版、本家のコミット、OS・CPU 数、日時、試行数です。
計測条件の分からない数値は比べようがないため、`phase0_*` の結果はリポジトリに置きません(`.gitignore` 対象)。
数値を PR や文書で引くときは、生成した `phase0_summary.json` の `metadata` も一緒に示してください。
