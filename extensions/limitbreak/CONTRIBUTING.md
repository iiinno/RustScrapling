# Contributing to LimitBreak (`extensions/limitbreak/`)

## 新規プレイブックの追加手順
1. 実在サイト向けは `extensions/limitbreak/playbooks/<site>.playbook.json` に `contract_version: 1` 形式で作成します（`id`, `domain_pattern`, `preferred_tier`, `wait_selector`, `headers`, `extract_selectors`）。例示ドメイン向けテンプレートは `extensions/limitbreak/examples/playbooks/<name>.playbook.example.json` へ置きます。
2. 対象サイトまたはローカルフィクスチャに対して `rustscrapling auto <URL> --limitbreak` で抽出が成立することを確認します。
3. `python3 extensions/limitbreak/scripts/verify_plugins.py` と `cargo test` が通ることを確認します。

## 新規プロバイダー／セッションプラグインの追加手順
1. `<dir>/<name>.plugin.json`（`contract_version: 1`）と実行可能スクリプトを追加します。
2. 標準入力から `{"contract_version":1,"action":"...","payload":{...}}` を受け取り、標準出力へ `{"contract_version":1,"ok":true,"data":{...}}` を返す契約を実装します。失敗時は必ず `"ok": false` と `"error"` を返し、偽の成功を返しません。
3. 資格情報・Cookie・プロキシ認証情報・API キーをリポジトリや出力に含めないでください。状態ファイルは `/tmp` ではなく `$XDG_STATE_HOME` 配下に `0600` で保存します。
