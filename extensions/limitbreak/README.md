# LimitBreak (Bundled Extensions)

`extensions/limitbreak/` は、旧独立リポジトリ `iiinno/RustScrapling-LimitBreak`（`28619e5`）を本体へ取り込んだ拡張です（`docs/DECISIONS.md` の D-060、D-062）。

playbook、`low-load` / `reliability` / `research` のプロファイル、proxy の切り替えは標準の機能で、`--limitbreak` なしで効きます（D-062）。`--profile` でプロファイルを選び、`RUSTSCRAPLING_PROXIES` に proxy の一覧を書きます。

`--limitbreak` または環境変数 `RUSTSCRAPLING_LIMITBREAK=1` で有効になるのは、サイトの意思を越える2つだけです。robots.txt を無視する `--profile speed` と、challenge hook です。LimitBreak が無効のときは、challenge hook を読み込みません。

## 同梱内容

- `profiles/`: `speed.toml` / `reliability.toml` / `low-load.toml` / `rustxng-research.toml`
  - `speed` の `obey_robots = false` は、`--profile speed`（または `RUSTSCRAPLING_LIMITBREAK_PROFILE=speed`）を明示的に選んだときだけ有効になります。
- `playbooks/`: 実在サイト向けプレイブック（`docs-rs.playbook.json`、`github-repo.playbook.json`）
- `examples/playbooks/`: 例示ドメイン（`example.org` / `example.jp`）向けのテンプレート（自動読み込み対象外）
- `providers/`:
  - `weighted-proxy-rotator`: 取得ホットパスは Rust 実装（`rustscrapling_fetch::limitbreak::WeightedProxyRotator`）を使用し、サブプロセス起動なしに動作します。手動呼び出し用の参照スクリプト `proxy_rotator.py` も同梱します。状態ファイルは既定で `$XDG_STATE_HOME/limitbreak/proxy_state.json`（未設定時は `~/.local/state/limitbreak/proxy_state.json`）に `0600`・シンボリックリンク拒否で保存します（`/tmp` は使いません）。
  - `challenge-solver-hook`: 外部チャレンジ解決フックのテンプレート（既定 `enabled: false`、BYO API キー）。チャレンジ検出時のみ呼ばれ、失敗時は型付きエラーを返します。
  - `rustxng-search`: RustXNG / SearXNG 検索プロバイダ（`contract_version: 1`）。
- `sessions/`: `SessionHandoff` JSON ローダー（`session_handoff_loader.py`、`sessions/` 配下のみ読み込み可能、シンボリックリンクとディレクトリ外の参照を拒否）。
- `scripts/verify_plugins.py`: 全マニフェスト・プロファイル・プレイブックのスキーマ検証とプラグインの往復試験。

## 検証

```bash
python3 extensions/limitbreak/scripts/verify_plugins.py
```
