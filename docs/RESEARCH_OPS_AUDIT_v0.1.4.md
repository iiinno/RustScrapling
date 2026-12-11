# リサーチスタック実運用監査・本家 Scrapling v0.5 最終比較レポート（Issue #96 / v0.1.4）

- **監査日**: `2026-12-11`
- **本番配備版**: `rustscrapling 0.1.4`（`main` @ `1b895f0`、2026-12-10 配備済）
- **比較対象**: 本家 `D4Vinci/Scrapling` v0.5（`_workspace/bench-venv`、`Fetcher` / `StealthyFetcher`）
- **安全境界**: `/home/inouemasaki/services/research-stack/` のファイル・設定・稼働中 systemd サービスは一切変更・再起動せず、読み取り専用診断（`doctor` / `daemon status` / `systemctl status` / `journalctl`）および `--direct` モードの公開 12 URL 比較のみを実施した。

## 1. 本番 `research-stack` 稼働状態監査（読み取り専用）

`docs/RESEARCH_OPS_COMPARISON_v0.1.3.md` Section 5.2 の切替チェックリスト項目を、2026-12-10 に `v0.1.4`（`1b895f0`）へ更新済みの本番環境で読み取り専用検証した。

| チェック項目 | 実測結果（2026-12-11 19:26 JST） | 判定 |
|---|---|---|
| 配備バイナリ・版 | `~/services/research-stack/bin/rustscrapling` → `rustscrapling 0.1.4`（`rustscrapling.VERSION`: `main 1b895f0`, 2026-12-10 配備） | OK |
| systemd ユニット稼働 | `research-rustscrapling.service`: `active (running)`（`2026-12-10 16:29:54 JST` から 26 時間超連続稼働、`research-router.service` / `research-rustxng.service` も稼働中） | OK |
| リソース上限・実消費 | `Memory: 141.6M`（peak `1.3G` / `MemoryMax=5G`、`MemorySwapMax=0`）、`Tasks: 1`（`TasksMax=1024`）、`CPUQuota=400%` | OK |
| `rustscrapling doctor` | 本番環境変数（`RUSTSCRAPLING_OBSCURA_PATH` / `RUSTSCRAPLING_CHROME_PATH`）指定で `ok: true`、`chrome.installed: true`、`obscura.installed: true`、`chrome_sandbox.usable: true`、`missing_libraries: []` | OK |
| `daemon status`（稼働統計） | `running: true`（`127.0.0.1:43379`）、`requests: 750`、`fetch_errors: 8`（**実運用成功率 98.93%**）、`learned_sites: 49`、`cache_entries: 32`、`browsers_closed_idle: 8`、`browser_idle_relaunches: 6`、`public_only: true`、`limitbreak: speed` | OK |
| `journalctl` 障害履歴 | `2026-12-10 16:29:54 JST` 以降クラッシュ・パニック・エラー 0 件（2026-12-06 に旧版で発生していた `sanitize.rs:807` の UTF-8 境界パニックは `v0.1.4` の `.get(split_at..)` で解消済みを確認） | OK |

## 2. 本番配備 `v0.1.4` vs 本家 Scrapling v0.5 実機 12 URL 比較

`bench/compare_research_ops.py --with-ai-native --iterations 1 --timeout 25` により、本番配備バイナリ（`1b895f0`, `--direct`）と本家 `Scrapling v0.5` を 12 URL × 5 ツール = **60 試行**で比較した。

- 生ログ: [`bench/results/public/research-ops-20261211-v014.jsonl`](../bench/results/public/research-ops-20261211-v014.jsonl)
- 再現メタデータ: [`bench/results/public/research-ops-20261211-v014.meta.json`](../bench/results/public/research-ops-20261211-v014.meta.json)
- URL 別詳細表: [`bench/results/public/research-ops-20261211-v014.md`](../bench/results/public/research-ops-20261211-v014.md)

### 2.1 ツール別サマリ（2026-12-11 実測、経路失敗 全ツール 0 件）

| ツール | 成功 (ok/n) | 成功 p50 / p90 (s) | 本文中央値 (chars) | 推定トークン中央値 | 非 ok 内訳 |
|---|---:|---|---:|---:|---|
| `rustscrapling_auto_md` (`v0.1.4`) | **12/12 (100.0%)** | **0.43 / 7.00** | 11,074 | 2,769 | なし |
| `rustscrapling_auto` (`v0.1.4`) | 10/12 (83.3%) | **0.34 / 6.93** | 3,417 | 2,769 | `empty=2`（R08 header 除去、R10 Reddit シェル揺れ） |
| `rustscrapling_outline` (`v0.1.4`) | 9/12 (75.0%) | 0.58 / 9.11 | 827 | **207**（本家 Stealthy 比 **-90.8%**） | `block=1`（R03 誤判定、本 PR で修正）、`empty=2`（R09/R10 見出しなしページ） |
| `scrapling_fetcher` (本家 v0.5) | 11/12 (91.7%) | 0.54 / 1.47 | 6,500 | 1,625 | `captcha=1`（R11）、R06 は 302 文字の薄いシェル |
| `scrapling_stealthy` (本家 v0.5) | 8/12 (66.7%) | 8.24 / 14.34 | 8,987 | 2,247 | `block=1`（R10）、`timeout=3`（R07, R08, R12 各 33.04s） |

### 2.2 ベースライン（2026-12-07 / PR #260 `5b885f5`）からの A/B 差分

`python3 bench/compare_research_ops.py --compare-jsonl bench/results/public/research-ops-20261207.jsonl bench/results/public/research-ops-20261211-v014.jsonl` の主な変化:

- **`rustscrapling_auto` p50**: `0.61s → 0.34s`（**-0.27s、約 1.79 倍高速化**）
- **R11（ScrapingCourse Cloudflare Challenge）**: `timeout (22.61s)` → **`ok`（`7.38s` `auto-md` / `9.98s` `auto` / `8.02s` `outline`、本家 `scrapling_stealthy` は `14.34s`、`scrapling_fetcher` は `captcha`）**
- **R12（nowsecure.nl）**: `ok (12.21s)` → **`ok`（`6.93s` `auto` / `7.00s` `auto-md`、約 1.76 倍高速化。本家 `scrapling_stealthy` は `33.04s` タイムアウト）**
- **R06（Zenn Rust Topics）**: 本家 `scrapling_fetcher` が 302 文字の薄いシェルにとどまる中、`rustscrapling_auto` / `auto-md` は自動でブラウザ段へ昇格し `2.23s–2.72s` で全文取得（本家 `scrapling_stealthy` は `7.82s`）。

## 3. 実運用監査で検出した改善点と対処

| 検出事象 | 原因の切り分け | 対処・フォローアップ |
|---|---|---|
| **R03（MDN HTTP 403）で `rustscrapling_outline` が `block` 判定** | 出力自体は正常な 6 見出しのアウトライン（`- [1] 403 Forbidden ...`）だが、`compare_research_ops.py` が `outline` 評価時に `expected_text=""` を渡していたため、`verdict.decide` の `BLOCK_MARKERS`（`"forbidden"`）に誤該当した。 | **本 PR で修正済**（`bench/compare_research_ops.py` で `target.expected_text` を保持し、単体テストを追加）。 |
| **R08（GIGAZINE Top）で `title_expected_found` が常に `False`** | `rustscrapling auto` JSON はページタイトルを `metadata.title`（`GIGAZINE（ギガジン）`）へ格納するが、`compare_research_ops.py` が `payload.title` / `content.title` のみ参照していた。 | **本 PR で修正済**（`metadata.title` をフォールバック参照するよう修正）。 |
| **R09（Hacker News）・R10（old.reddit.com）で `--outline --md` が空出力（1 バイト）** | テーブル主体で見出しタグ（`<h1>`–`<h6>`）を持たないページでは `--outline --md` が空になる。 | 仕様上の挙動。AI エージェントが見出し無しページを空取得と誤認しないよう、`--outline` で見出し 0 件時に短い構造メモ（または `--md` への誘導）を返す改善候補として切り出し可能。 |
| **R10（old.reddit.com/r/rust/）の断続的なログインリダイレクト** | Reddit 側が未認証アクセスを `?reason=lor2` ログイン画面へ断続的にリダイレクトする。`v0.1.4` は発生時に `error.kind = "login_required"` および `suggested_command = "rustscrapling auth add old.reddit.com"` を正確に返却することを確認した。 | 想定どおりの動作（認証セッション追加で回避可能）。 |

## 4. Issue #96 クローズ判定

`docs/RESEARCH_OPS_COMPARISON_v0.1.3.md` Section 5.2 の残条件（① 本番配備、② `doctor`・`daemon status` 確認、③ `--compare-jsonl` で R11/R12 `ok` 維持・p50 劣化なし・経路失敗 0 の確認）をすべて満たしたため、本 PR をもって Issue #96 をクローズする。
