# RustScrapling Phase 0 Benchmark Report

## 1. 取得成功率・レイテンシ・資源・成功1ページあたりコスト

| エンジン | 成功率 (成功/試行) | p50 (ms) | p95 (ms) | 平均CPU (ms) | ピークRSS (MiB) | 成功1ページあたりコスト |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| python_scrapling | 58.3% (21/36) | 217.66 | 228.02 | 217.97 | 51.61 | 3.3008 |
| rust_main | 58.3% (21/36) | 5.7 | 6.1 | 4.65 | 21.7 | 2.2429 |

## 2. 失敗理由内訳

| エンジン | 失敗理由分類 |
| :--- | :--- |
| python_scrapling | `{"blocked_response": 3, "challenge_page": 3, "selector_mismatch": 6, "timeout": 3}` |
| rust_main | `{"blocked_response": 3, "challenge_page": 3, "empty_extraction": 3, "selector_mismatch": 3, "timeout": 3}` |

## 3. 抽出品質 (カテゴリ別 Token F1)

| エンジン | article | ec | forum | docs | japanese | japanese_ec | japanese_forum | macro_avg |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| python_scrapling | 0.8294 | 0.6555 | 0.6483 | 0.7273 | 0.8889 | 0.8346 | 0.9182 | 0.786 |
| rust_main | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 |

## 4. 150ページ並列クロール (concurrency=8)

| エンジン | 取得ページ数 | Wall (ms) | CPU (ms) | ピークRSS (MiB) | pages/s |
| :--- | ---: | ---: | ---: | ---: | ---: |
| python_scrapling | 150 | 1498.27 | 389.78 | 54.66 | 100.1 |
| rust_main | 150 | 1027.01 | 27.88 | 21.95 | 146.1 |
