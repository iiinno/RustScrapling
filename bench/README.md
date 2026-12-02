# RustScrapling Phase 0 Benchmark Suite

`bench/phase0_suite.py` は、`RustScrapling`（現 `main`）、`RustScrapling`（PR #9 統合前 `4f4de08`）、および本家 Python `Scrapling` を同一マシン・同一対象・同一条件で計測し、再現可能な生データと集計表を出力する Phase 0 ベンチマークです。

## 実行方法（1コマンド）

```bash
python3 bench/phase0_suite.py
```

既定では以下を自動検出し、結果を `bench/results/` に出力します。
- `bench/results/phase0_raw.json` — 全試行の成否・失敗理由・レイテンシ・CPU時間・ピークRSSの生データ
- `bench/results/phase0_summary.json` — エンジン別の集計サマリー
- `bench/results/phase0_report.md` — 比較表付きの Markdown レポート

## 計測項目と「成功した 1 ページあたりのコスト」の定義

1. **取得成功率と失敗理由分類**:
   - 成功の定義: `HTTP 2xx` かつ期待する本文マーカーが抽出結果に含まれること。
   - 失敗理由分類: `connection_error` / `blocked_response` / `challenge_page` / `timeout` / `empty_extraction` / `selector_mismatch`
2. **抽出品質（カテゴリ別 Token F1）**:
   - `fixtures/extraction/` の 5 カテゴリ（`article` / `ec` / `forum` / `docs` / `japanese`）に対し、共通トークナイザ（NFKC小文字化 + 3文字以上の英数字 + CJKバイグラム）で Token F1 を算出。
3. **速度と資源**:
   - `p50` / `p95` レイテンシ（ms）、CPU 時間（`user + sys` ms）、ピークメモリ RSS（MiB）、150ページ並列クロール（`concurrency=8`）のスループット。
4. **成功した 1 ページあたりのコスト（Cost per Successful Page）**:
   $$\text{Cost per Successful Page} = \frac{\sum_{\text{all trials}} \left( w_{\text{tier}} \cdot \text{attempts} + \frac{\text{latency\_ms}}{1000} + 0.5 \cdot \frac{\text{cpu\_ms}}{1000} + 0.01 \cdot \text{peak\_rss\_mib} \right)}{N_{\text{success}}}$$
   - `w_tier`: HTTP 取得 = `1.0`、Browser 取得 = `5.0`
   - `attempts`: リトライを含む試行回数
   - `N_success`: 成功条件を満たした試行数（0 の場合は `inf`）
