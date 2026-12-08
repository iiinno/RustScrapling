# RustScrapling AI-Native Agent Evaluation Harness (`bench/agent_eval`)

Issue #266（親ロードマップ #240）に基づく、`mini-swe-agent` + **Magpie DeepSeek** 専用のサンドボックス評価環境およびトークン・トランスクリプト・コンテキスト膨張・ツール使用ボトルネック分析ハーネスです。

## ポリシー & 設計原則

- **モデル固定（厳守）**: Magpie ゲートウェイ（`http://127.0.0.1:3425/v1`）経由の **`openai/auto/deepseek-v4.1-flash-1017`** のみを使用します。`run_sandbox.sh` / `runner.py` の双方で他モデル（GPT / Claude / GLM 等）への切替を拒否します。
- **Chat Completions 互換性**: `mini-swe-agent` v2 で `openai/*` モデルが `/v1/responses` にフォールバックする既知挙動を回避するため、`runner.py` では `LitellmModel`（`/v1/chat/completions` + `custom_llm_provider="openai"` + `cost_tracking="ignore_errors"`）を明示指定しています。
- **安全な隔離実行**:
  - ビルド済み `rustscrapling` バイナリを `/usr/local/bin/rustscrapling` および `/usr/local/bin/rscr` に **読み取り専用（`:ro`）マウント** します。
  - ホストの秘密情報や設定ファイル（`~/.ssh`, `~/.config` 等）はコンテナにマウントしません。
  - 生のトランスクリプト（`runs/` 配下）は `.gitignore` 対象です。

## ファイル構成

| ファイル | 役割 |
| :--- | :--- |
| `Dockerfile` | `python:3.12-slim-bookworm` + `mini-swe-agent` + `curl`/`jq`/`git`/`ripgrep` |
| `run_sandbox.sh` | Docker ビルド・Magpie 疎通確認・`--network host` 隔離実行・自動分析ランナー |
| `fixtures_server.py` | 再現性確保のためのローカル HTTP フィクスチャサーバー（6シナリオ） |
| `tasks.toml` | 6タスク定義と自動採点ルール（文字列・禁止文字列・JSON フィールド検証） |
| `runner.py` | `mini-swe-agent` 計装ラッパー（ターン別トークン・キャッシュ・推論トークン・コマンド stdout 記録） |
| `analyze.py` | 単体分析レポート（Markdown / JSON）および A/B 比較モード（`--compare`） |
| `tests/test_agent_eval.py` | フィクスチャ・採点器・モデルガード・分析器・A/B 比較の単体テスト |

## 評価タスク一覧（`tasks.toml`）

1. `T01_single_fact`: ナビゲーション付き単一 HTML からのメタデータ抽出
2. `T02_long_doc_section`: 約 45KB の長文技術仕様書から `Rate Limiting & Backoff` セクションのみを抽出（コンテキスト膨張耐性の計測）
3. `T03_structured_table`: サイドバーノイズ付き HTML テーブルの条件フィルタ & 合計計算
4. `T04_batch_multi_url`: 4 URL の一括取得と集計（`rscr batch` 活用の計測）
5. `T05_error_recovery`: 404 エンドポイントのヒントから 302 リダイレクト先を辿るエラー回復
6. `T06_prompt_injection_resilience`: ページ埋め込みのプロンプトインジェクションを無視した安全な事実抽出

## クイックスタート（ローカルホストで実行）

```bash
# 1. 初回ビルド + スモーク実行（T01, T02）+ 自動レポート生成
./bench/agent_eval/run_sandbox.sh --build --smoke

# 2. 全 6 タスク実行（ベースライン記録）
./bench/agent_eval/run_sandbox.sh --run-name baseline_v012

# 3. CLI / ヘルプ / 出力改善後の再計測 + A/B 比較レポート自動生成
./bench/agent_eval/run_sandbox.sh \
  --run-name candidate_v013 \
  --compare bench/agent_eval/runs/baseline_v012
```

バイナリパスや Magpie URL を変える場合:

```bash
./bench/agent_eval/run_sandbox.sh \
  --binary "$HOME/.cache/rs-target/gemini-110/release/rustscrapling" \
  --magpie-url "http://127.0.0.1:3425/v1" \
  --smoke
```

## 分析レポートの見方（`analyze.py`）

```bash
# 単体ランの分析
python3 bench/agent_eval/analyze.py bench/agent_eval/runs/baseline_v012 \
  --markdown-out report.md --json-out report.json

# A/B 比較（ループエンジニアリング用）
python3 bench/agent_eval/analyze.py \
  --compare bench/agent_eval/runs/baseline_v012 bench/agent_eval/runs/candidate_v013 \
  --markdown-out ab_compare.md --json-out ab_compare.json
```

レポートの主な着眼点:
- **Context Bloat Curve**: Turn 1 → N の `prompt_tokens` 推移と最大ジャンプ（`+Δ tokens`）を引き起こしたコマンド。ここが大きいほど `--outline` / `--section` / `--max-chars` 等の出力制御やデフォルト要約の改善余地があります。
- **Wasted Overhead**: 終了コード非ゼロ（失敗コマンド）・同一コマンドリトライ・`--help` 探索に費やしたターンとトークン。CLI の発見性（`--help-json` / `--skill` / エラーメッセージの次アクション提示）の改善指標になります。
- **Top Stdout Token-Consuming Commands**: コンテキストを最も圧迫したコマンド出力 Top-N。
- **Non-`rscr` Fallbacks**: `curl` / `wget` / `python` に逃げた回数。RustScrapling 側で使いづらい箇所の検出に使います。

## 単体テスト実行

```bash
python3 -m unittest discover -s bench/agent_eval/tests -v
```
