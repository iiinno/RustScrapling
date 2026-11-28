# G-02 網羅表 — 公開操作 × 経路（CLI単発 / CLI→daemon / MCP stdio / MCP HTTP）

受け入れ条件 G-02「CLI・daemon・MCP が 1 つのバージョンから同一コアを呼び、全公開操作・主要な異常系を実 E2E で通す」の証跡表。
各行が公開操作、各列が入口。セルは実バイナリを**別プロセス**で起動する実 E2E テストのキー（下表 `T01`〜）。
`—` はその入口に当該操作が存在しない（構造的な欠落）ことを示す。すべて localhost のみ、外部ネットワーク不要。

- 実行ジョブ: `linux`（`cargo test --workspace --lib --tests`）、`chrome-e2e`、`chrome-matrix`（実 Chrome のみ）。`T*` は `linux` ジョブ。
- ブラウザ: `T02`・`T04`・`T05`・`T06` は CI が導入する Obscura（`RUSTSCRAPLING_OBSCURA_PATH`）に CDP 接続する。未設定の環境では同じ呼び出しを**型付きエラー**で検証する（テストは緑のまま）。
- 同時実行: `T07` が 8 クライアント × 4 操作を 1 daemon に並列投入し、結果の取り違え・デッドロック・FD 増加が無いことを検査する。件数・所要時間・エラー 0 はテストが実 stderr に書くため CI ログに残る。
- 直近の緑: workflow run `46176436926`（SHA `671c99e`、Ubuntu 24.04、全ジョブ success）。同ログの `g02_matrix` は 7 passed、`[G-02 concurrency] clients=8 operations=32 errors=0 elapsed=3.13s daemon_requests=16 fds=Some(13)->Some(13)`。
- 最終コミット（本表のみ更新）SHA `655fc4a` も run `46177488730` で全ジョブ success（`linux` ジョブは `crates/rustscrapling-daemon/tests/local_e2e.rs` の既知の単発フレーク 1 件のため再実行）。同ログの同時実行行は `clients=8 operations=32 errors=0 elapsed=3.05s daemon_requests=16 fds=Some(13)->Some(13)`。

## テストキー

| キー | テスト ID |
| --- | --- |
| T01 | `crates/rustscrapling-cli/tests/g02_matrix.rs::cli_single_shot_operations_and_typed_errors` |
| T02 | `crates/rustscrapling-cli/tests/g02_matrix.rs::cli_browser_tier_commands_use_obscura` |
| T03 | `crates/rustscrapling-cli/tests/g02_matrix.rs::daemon_ipc_operations_and_restart_are_typed` |
| T04 | `crates/rustscrapling-cli/tests/g02_matrix.rs::daemon_hosts_browser_session_tools` |
| T05 | `crates/rustscrapling-cli/tests/g02_matrix.rs::mcp_stdio_serves_all_tools` |
| T06 | `crates/rustscrapling-cli/tests/g02_matrix.rs::mcp_http_serves_all_tools_and_rejects_bad_auth` |
| T07 | `crates/rustscrapling-cli/tests/g02_matrix.rs::concurrent_clients_share_one_daemon_without_crosstalk` |
| E01 | `crates/rustscrapling-cli/tests/daemon_commands.rs::daemon_process_lifecycle_auto_ipc_and_fallback` |
| E02 | `crates/rustscrapling-cli/tests/daemon_commands.rs::daemon_rejects_non_loopback_state_without_echoing_token` |
| E03 | `crates/rustscrapling-cli/tests/daemon_commands.rs::daemon_cli_restart_restores_disk_cache_and_learned_tier` |
| E04 | `crates/rustscrapling-cli/tests/daemon_commands.rs::daemon_cli_startup_failure_is_typed_and_never_claims_success` |
| E05 | `crates/rustscrapling-cli/tests/daemon_commands.rs::network_search_cli_queries_daemon_across_processes` |
| E06 | `crates/rustscrapling-cli/tests/daemon_commands.rs::session_cli_without_daemon_fails_instead_of_inventing_sessions` |
| E07 | `crates/rustscrapling-cli/tests/daemon_commands.rs::daemon_hosted_sessions_survive_between_cli_processes` |
| M01 | `crates/rustscrapling-cli/tests/mcp_command.rs::mcp_subcommand_lists_the_upstream_tools` |
| M02 | `crates/rustscrapling-cli/tests/mcp_command.rs::mcp_streamable_http_requires_token_and_checks_hosts` |
| S01 | `crates/rustscrapling-mcp/tests/stdio.rs::stdio_initialize_list_and_tool_calls` |
| O01 | `crates/rustscrapling-mcp/tests/obscura_cdp_e2e.rs::fetch_once_renders_javascript` |
| O02 | `crates/rustscrapling-mcp/tests/obscura_cdp_e2e.rs::session_open_fetch_extract_and_screenshot` |
| O03 | `crates/rustscrapling-mcp/tests/obscura_cdp_e2e.rs::unsupported_local_storage_is_a_typed_error` |
| R01 | `crates/rustscrapling-mcp/tests/runtime.rs::real_http_and_http_session_round_trip` |
| K01 | `crates/rustscrapling-mcp/tests/mock_cdp.rs::state_roundtrip_and_screenshots_via_mock_cdp` † |
| A01 | `crates/rustscrapling-mcp/tests/actions_runtime.rs::actions_are_validated_like_upstream_before_the_session_is_used` |
| A02 | `crates/rustscrapling-mcp/tests/actions_runtime.rs::browser_actions_chain_on_real_chrome_if_available` |
| N01 | `crates/rustscrapling-mcp/tests/network_cdp.rs::response_bodies_are_redacted_and_ids_survive_evictions` |
| P01 | `tests/e2e_local.py` — `test_http_get` |
| P02 | `tests/e2e_local.py` — `test_markdown_and_metadata` |
| P03 | `tests/e2e_local.py` — `test_auto_tier_and_blocked_error` |
| P04 | `tests/e2e_local.py` — `test_post_body` |
| P05 | `tests/e2e_local.py` — `test_crawl_resume` |
| P06 | `tests/e2e_local.py` — `test_local_selector_and_receipt` |
| C01 | `crates/rustscrapling-cli/tests/shell_command.rs::fetch_select_extract_and_history_loop` |
| C02 | `crates/rustscrapling-cli/tests/shell_command.rs::errors_are_typed_and_scripts_from_stdin_work` |
| C03 | `crates/rustscrapling-cli/tests/shell_command.rs::fetch_renders_javascript_in_chrome`（chrome-matrix） |
| X01 | `crates/rustscrapling-cli/tests/extract_command.rs::extract_matches_pinned_upstream_cli_outputs` |
| X02 | `crates/rustscrapling-cli/tests/extract_command.rs::extract_rejects_unknown_extensions_and_bodies_on_get_without_writing` |
| X03 | `crates/rustscrapling-cli/tests/extract_command.rs::extract_fetch_renders_javascript_with_real_chrome`（chrome-matrix） |
| U01 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_get_sends_headers_cookies_and_params` |
| U02 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_post_and_put_keep_falsy_json_bodies` |
| U03 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_delete_sends_no_body` |
| U04 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_fetch_matches_the_upstream_option_surface_and_typed_errors` |
| U05 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_mcp_http_honours_no_auth_and_allowed_hosts` |
| U06 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_shell_runs_code_and_accepts_upstream_loglevels` |
| U07 | `crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_install_keeps_the_upstream_force_flag_and_reports_a_plan` |
| G01 | `crates/rustscrapling-cli/tests/stage2_commands.rs::select_similar_relocate_and_adaptive_fallback_match_oracle` |
| N02 | `crates/rustscrapling-cli/tests/install_command.rs::user_pinned_version_installs_records_and_is_used` |
| N03 | `crates/rustscrapling-cli/tests/install_command.rs::pinned_checksum_mismatch_installs_nothing` |
| N04 | `crates/rustscrapling-cli/tests/install_command.rs::dry_run_reports_plan_without_side_effects` |
| CH1 | `.github/workflows/ci.yml` `chrome-matrix`: `rustscrapling install` で CfT 156/155 を実導入 |
| CH2 | `.github/workflows/ci.yml` `chrome-matrix`: `scripts/chrome_e2e_matrix.sh` |
| D01 | `crates/rustscrapling-daemon/tests/local_e2e.rs::localhost_authenticated_ipc_singleflight_revalidation_rate_and_shutdown` |
| D02 | `crates/rustscrapling-daemon/tests/local_e2e.rs::network_search_tracks_completed_fetches_without_query_strings` |
| D03 | `crates/rustscrapling-daemon/tests/local_e2e.rs::cache_and_learning_survive_restart_but_credentials_do_not` |
| D04 | `crates/rustscrapling-daemon/tests/local_e2e.rs::expired_and_corrupted_persistent_rows_are_not_restored` |
| D05 | `crates/rustscrapling-daemon/tests/local_e2e.rs::revalidation_with_no_store_removes_old_disk_entry` |
| I01 | `crates/rustscrapling-daemon/tests/ipc_security.rs::unauthenticated_malformed_oversized_and_stalled_requests_are_refused` |
| B01 | `crates/rustscrapling-browser/tests/local_chrome.rs::local_browser_navigation_reuse_external_connection_and_shadow_dom` † |

† 成功パスが実ブラウザではなく mock CDP / 実 Chrome 前提のテスト（下の「既知の制約」参照）。

## 1. CLI サブコマンド（`crates/rustscrapling-cli/src/main.rs`）

| 操作 | CLI単発 | CLI→daemon（認証付き IPC） | MCP stdio（相当ツール） | MCP HTTP（相当ツール） |
| --- | --- | --- | --- | --- |
| `daemon start` | T03, E01, E04 | — | — | — |
| `daemon status` | T03, E01 | T03, E02 | — | — |
| `daemon stop` | T03, E01, E03 | T03 | — | — |
| `session open`（HTTP） | T03, E07 | T03, T07 | T05（`open_request_session`） | T06（同） |
| `session open`（browser） | T04, E07, O02 | T04 | T05（`browser_open`） | T06（同） |
| `session fetch`（browser） | T04 | T04 | T05（`browser_fetch`） | T06（同） |
| `session request`（HTTP） | T03, T07, E07 | T03, T07 | T05（`session_make_request`） | T06（同） |
| `session list` | T03, T04, T07, E07 | T03, T07 | T05（`list_sessions`） | T06（同） |
| `session close` | T03, T04, E07 | T03 | T05（`close_session`） | T06（同） |
| `session save-state` / `load-state` | T04（Obscura は型付き拒否）, B01 † | T04 | T05, O03 † | T06, O03 † |
| `session tool <name>`（16 ツール） | T03, T04 | T03, T04 | T05 | T06 |
| `mcp`（stdio） | M01, T05, S01 | — | T05, S01 | — |
| `mcp --http` | M02, T06, U05 | — | — | T06, M02 |
| `extract get` | T01, X01, X02 | — （`extract` は前面の executor を直接使う設計） | T05（`make_request`） | T06（同） |
| `extract post` / `put` / `delete` | T01, X01, U02, U03 | — | T05（`make_request`） | T06（同） |
| `extract fetch` | X03（chrome-matrix）, C03 | — | T05（`browser_fetch`） | T06（同） |
| `install` | N02, N03, N04, U07, CH1 | — | — | — |
| `shell` | T01, C01, C02, U06 | — | — | — |
| `network search` | T01（未起動）, T03, E05 | T03, E05 | — | — |
| `get` | T01, P01, U01 | T03, E01, E03 | T05（`make_request`） | T06（同） |
| `post` / `put` / `delete` | T01, P04, U02, U03 | T03（`--data` は daemon 非対応→直接取得） | T05（`make_request`） | T06（同） |
| `auto` | T01, P03, P01 | T03, T07 | T05（`make_request`） | T06（同） |
| `fetch`（browser） | T02, O01 | T03（daemon がブラウザを保持） | T05（`browser_fetch_once`） | T06（同） |
| `stealth`（browser） | T02 | T03 と同一経路（`FetchTier::Browser`） | T05（`browser_fetch`） | T06（同） |
| `md` | T01, P02 | T03 （URL を daemon 経由） | T05（`make_request`） | T06（同） |
| `crawl` | T01, P05 | — | — | — |
| `select` | T01, P06, G01 | — | — | — |
| `similar` | T01, G01 | — | — | — |
| `relocate` | T01, G01 | — | — | — |
| `selector-gen` | T01, P06 | — | — | — |

## 2. MCP 16 ツール（`docs/compat/MCP_ACTIONS_V05.json`）

| ツール # | 名前 | CLI→daemon（`session tool`） | MCP stdio | MCP HTTP |
| --- | --- | --- | --- | --- |
| 1 | `browser_open` | T04, E07 | T05, O02, S01（起動失敗は型付き） | T06 |
| 2 | `browser_save_state` | T04（型付き拒否）, B01 † | T05, O03 †, K01 † | T06, O03 † |
| 3 | `browser_load_state` | T04（型付き拒否）, B01 † | T05, O03 †, K01 † | T06, O03 † |
| 4 | `open_request_session` | T03, T07 | T05, R01 | T06, R01 |
| 5 | `close_session` | T03, T04 | T05 | T06 |
| 6 | `list_sessions` | T03, T04, T07 | T05 | T06 |
| 7 | `make_request` | T03, T07 | T05, S01 | T06 |
| 8 | `browser_fetch_once` | T04 | T05, O01 | T06 |
| 9 | `browser_fetch` | T04 | T05, O02 | T06 |
| 10 | `session_make_request` | T03, T07 | T05 | T06 |
| 11 | `browser_extract` | T04 | T05, O02 | T06 |
| 12 | `browser_actions` | T04 | T05, A01, A02 | T06 |
| 13 | `browser_evaluate` | T04 | T05 | T06 |
| 14 | `browser_network_requests` | T04 | T05, N01 | T06 |
| 15 | `browser_network_request` | T04 | T05, N01 | T06 |
| 16 | `browser_screenshot` | T04 | T05, O02, K01 † | T06 |

## 3. daemon IPC 操作（`crates/rustscrapling-daemon/src/protocol.rs`）

| 操作 | CLI 入口 | 直接クライアント | 認証・負例 |
| --- | --- | --- | --- |
| `status` | T03, E01 | D01 | I01 |
| `stop` | T03, E01, E03 | D01 | I01 |
| `fetch` | T03（HTTP/auto）, E01（ETag 再検証）, E03（再起動後） | D01, D03, D05 | I01, E02 |
| `network_search` | T03, E05 | D02 | I01 |
| `tool`（16 ツール） | T03, T04 | T03（CLI 経由のみ） | I01 |

## 4. 異常系

| 異常系 | CLI単発 | CLI→daemon | MCP stdio | MCP HTTP |
| --- | --- | --- | --- | --- |
| daemon 未起動 | T01（`not_running`）, E06 | T01, E06（`get` は直接取得へ退避：E01） | —（daemon 不要） | —（同） |
| 認証トークン不一致 | — | T03（`session`/`status`/`get` が `unauthorized`）, E01, E02 | — | T06（`401`） |
| 不正・巨大・深いネスト・停止フレーム | — | I01（`parse`/`size`/切断） | — | — |
| daemon 停止後・再起動中の状態ファイル | T03（`not_running`/`stale_state`） | T03 | — | — |
| 同一セッションへの同時呼び出し | — | T07（8 並列、直列化され取り違え 0） | — | — |
| 不正引数（スキーマ違反・未知引数・不正 JSON） | T01（`invalid_request`/`invalid_arguments`）, E07 | T03（`invalid_arguments`, `invalid_request`） | T05 | T06 |
| 未知ツール | — | T03（`invalid_request`） | T05（JSON-RPC エラー） | — |
| 未知セッション | — | T03（`session_not_found`） | T05 | T06 |
| 重複セッション | — | T03（`duplicate_session`） | T05 | T06 |
| ブラウザ起動失敗 | T02（`browser`） | T03（未設定時 `browser_unavailable`） | T05（`invalid_arguments`/`session_not_found`）, S01 | T06 |
| 認証なし MCP HTTP 起動 | T01（`invalid_arguments`）, M02 | — | — | T06（`401`/`403`） |
| Host 検査（DNS リバインディング） | — | — | — | T06（`403`）, M02, U05 |
| HTTP 4xx | T01（`http_status`） | — | — | — |
| 入力ファイル・パーサ・セレクタ不正 | T01（`io`/`parse`/`invalid_arguments`）, C02 | — | — | — |
| 問題のある状態ファイル・SQLite 破損 | E02, E04 | D04 | — | — |

## 5. 同時実行

| 項目 | 内容 | 判定 |
| --- | --- | --- |
| クライアント数 | 8 スレッド × 4 操作（`get`・`session request`・`session tool make_request`・`auto`）= 32 プロセス | T07 |
| 取り違え | 各クライアントは自分だけの URL パスを要求し、応答本文にそのパスが含まれることを要求する | T07 |
| デッドロック | 全呼び出しに 180 秒の上限。全体の所要時間も 180 秒未満を要求 | T07 |
| リソースリーク | daemon の `/proc/<pid>/fd` 数がクライアント数以上に増えないこと、`daemon status` のリクエスト数が期待以上であること | T07 |
| ログ | `[G-02 concurrency] clients=8 operations=32 errors=0 elapsed=… daemon_requests=… fds=…->…` を実 stderr へ出力（libtest の取り込みを回避） | T07 の CI ログ |
| 単発 API の単一化・レート制御 | 同一 URL の同時要求が 1 回の上流要求に集約され、ホスト毎レート制御と 304 再検証が機能する | D01 |
| MCP サーバー内のセッション共有 | 1 プロセス内で HTTP/browser セッションを跨いで再利用 | R01, O02 |

## 既知の制約（†）

1. `browser_save_state` / `browser_load_state` の**成功パス**は、CI の `linux` ジョブに入る Obscura が CDP の storage-key を実装していないため、`browser_protocol` / `browser_io` の型付き拒否としてのみ実 E2E で確認している（T04・T05・T06・O03）。成功パスは mock CDP の K01 と、実 Chrome がある環境での B01 で検証する。実 Chrome を `linux` ジョブへ入れる変更（CI 定義）は本表の範囲外。
2. Obscura を起動する `T02`・`T04`・`T05`・`T06` は 1 本の Mutex で直列化する。小さい runner で複数の headless ブラウザが同時に走ると、同じジョブ内の他のブラウザ試験（`crates/rustscrapling-mcp`）が起動待ちでタイムアウトするため。
3. `extract fetch` と `shell fetch` はブラウザ必須のため `chrome-matrix` ジョブの実 Chrome テスト（X03・C03）で確認する。
4. `install` の実ダウンロードは `chrome-matrix` ジョブ（CH1）で確認し、単体では引数検証・チェックサム不一致・dry-run（N02〜N04、U07）を確認する。
