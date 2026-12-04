# THREAT_MODEL.md — Plan 7.1 / G-11 対応表

対象：Plan 7.1 の攻撃面 (a)〜(f) と重要資産（cookie/token/proxy認証、ホストファイル、ブラウザprofile、ログ、AIエージェントの判断）。
各行は「脅威 → 実装上の対策 → 回帰テスト（ファイル::テスト名）」。テストは特記なき限り `cargo test --workspace` で実行される決定的テスト（ネットワーク不要、localhostのみ）。
**この表はG-11のPASS宣言ではない。** 状態は `docs/archive/GA_GATES.md` が正。未対策・部分対策は末尾「既知の残余リスク」に列挙する。

## (a) 不正HTML/JSとページ本文

| 脅威 | 対策 | 回帰テスト |
|---|---|---|
| 抽出結果で`<script>`等の実行要素が復活／隠し要素の命令がAIに渡る | 本文抽出はnoise/hidden要素を除去、Markdown化で実行要素を出さない。取得本文は命令権限を持たない（ツール出力はデータとして返す） | `extract/tests/stage3_fixtures.rs::malicious_markup_is_inert_and_hidden_instructions_are_removed`、`extract/tests/compat_oracle.rs`（本家Convertorと240/240一致） |
| 抽出メタデータに資格情報付きURL・内部IDが混入 | canonical/記事URLの資格情報を出力しない、JSON-LD循環参照を打ち切る | `stage3_fixtures.rs::credential_bearing_urls_are_not_emitted_in_article_or_canonical_metadata`、`::jsonld_author_cycle_or_unresolved_reference_does_not_leak_ids`、`::protocol_relative_credentials_and_backslash_authorities_are_rejected` |
| パーサ/セレクタ/adaptive/Markdownのクラッシュ・ハング（DoS） | libFuzzer 4ターゲット×1時間（G-09）、発見不具合は回帰テスト化 | `select/tests/fuzz_regressions.rs::trailing_backslash_in_css_identifier_is_not_a_panic`、`adaptive/tests/fuzz_regressions.rs`（relocateデッドロック） |
| ブラウザページから自動化を検知・妨害 | `Runtime.enable`を自動送信しない（D-007）、隔離worldでのみ評価 | `browser/tests/actions_chrome_e2e.rs::real_chrome_click_and_unicode_input_without_implicit_runtime`（実Chrome、opt-in） |

## (b) HTTP応答・redirect・URL

| 脅威 | 対策 | 回帰テスト |
|---|---|---|
| 資格情報付きURL・protocol-relative・backslash authority・制御文字 | URL受理を明示schemeに限定し拒否、エラーに秘密値を出さない | `http/tests/http_local.rs::embedded_url_credentials_are_rejected_without_leaking_secret_values`、`spider/src/lib.rs::rejects_unsafe_urls_and_dedupes_fragments` |
| 資格情報付きLocation・内部アドレスへのredirect（SSRF） | redirectを手動処理、資格情報付きLocationは接続前に拒否。`safe`モードは全hopを名前解決しloopback/private/link-local/CGNAT等を拒否、検査に通ったアドレスを固定して接続（D-023）、cross-originでAuthorization/Cookieを落とす | `http_local.rs::redirects_with_embedded_credentials_never_contact_destination`、`dns_rebinding.rs::redirects_to_rebound_names_are_refused_before_connecting`、`mcp/tests/http_options.rs::http_tools_honour_upstream_arguments`（follow_redirects=safe） |
| DNSリバインディング（検査時と接続時の名前解決が異なる） | 宛先は1回だけ解決して判定し、通ったアドレスを固定表に入れる。接続側のリゾルバはその固定表だけを見るため再解決しない。リダイレクトhopも1回だけ解決する。HTTP/3も固定済みアドレスへ接続。許可ホストも固定し判定だけ免除（D-014、D-023、D-024）。pin表のRwLockが毒化しても回復し、未検査の再解決へは落とさない | `dns_rebinding.rs::checked_addresses_are_the_dialled_addresses`、`::a_public_answer_is_pinned_and_never_replaced_by_the_rebound_one`、`::internal_answers_are_refused_before_any_connection`、`::clients_without_the_policy_do_not_pin_or_check`、`::each_redirect_hop_is_resolved_exactly_once`、`guard.rs::tests::a_poisoned_pin_table_still_pins_and_resolves`、`mcp/src/backend.rs::destination_policy_tests::the_destination_policy_reaches_the_http_client` |
| プロキシ引数による内部宛先への迂回 | プロキシは宛先を自分で解決するため、`block_private`時は呼び出し元指定のproxyを全経路（per-call・セッション作成・ブラウザの文字列/辞書）で拒否する。HTTP層も`block_internal_destinations`と`proxy`/`proxies`/`proxy_rotator`の併用を拒否し、どちらの層でも同じ判断にする（D-024） | `mcp/tests/network_policy.rs::exposed_servers_refuse_caller_supplied_proxies`、`http/tests/dns_rebinding.rs::the_policy_refuses_clients_with_a_proxy` |
| TLS検証の無効化 | 既定で検証、無効化は明示opt-in（本家`verify`）、独自CAは`--ca-bundle` | `http/tests/tls_local.rs::tls_rejects_untrusted_cert_and_accepts_explicit_ca_bundle` |
| 巨大本文・無限再試行 | 本文上限（既定32MiB）、再試行回数の上限、Retry-Afterの上限 | `http_local.rs::limits_work_with_content_length_and_streamed_body`、`::excessive_retry_count_is_rejected_before_requests`、`spider/src/lib.rs::retry_after_seconds_and_http_date_are_bounded` |
| 巨大ヘッダ・無制限リダイレクト・圧縮爆弾（gzip/brotli/zstd）・不正chunked・遅延応答（slowloris） | ヘッダ読込はHTTPスタックの上限で打ち切り、リダイレクトはhop上限（既定10、最大100）、本文上限は展開後のバイト数で判定、読込・接続・総所要時間に期限。すべて型付きエラー（D-023） | `hostile_inputs.rs::oversized_response_headers_are_typed_errors`、`::redirect_chain_length_is_capped_with_a_typed_error`、`::compression_bombs_are_stopped_by_the_body_limit`、`::malformed_chunked_bodies_are_typed_errors`、`::stalled_and_trickling_servers_time_out_within_the_budget`、`mcp/tests/security_redaction.rs::hostile_servers_end_in_typed_errors_within_the_budget` |
| プロキシ資格情報・Cookie・Authorization・URL userinfo・トークン風queryの露出 | エラーは種別ごとの定型文だけを返し、リクエストURL・ヘッダ・プロキシURLを連結しない。プロキシは資格情報をURLから外して`basic_auth`へ渡す。セッション設定にも載せない（D-023） | `secret_redaction.rs::proxy_credentials_in_the_proxy_url_are_never_echoed`、`::upstream_proxy_auth_credentials_are_never_echoed`、`::request_credentials_in_headers_are_never_echoed`、`::url_credentials_and_tokens_are_never_echoed`、`mcp/tests/security_redaction.rs::proxy_and_request_credentials_never_appear_in_tool_output`、`::url_userinfo_and_token_queries_never_appear_in_tool_output`、`mcp/src/backend.rs::destination_policy_tests::cdp_sessions_report_no_settings_and_never_echo_the_endpoint` |
| クロールの無制限拡大 | frontier/リンク抽出/ペイロード予算を上限化、危険な正規表現を事前拒否 | `spider/src/lib.rs::large_link_pages_do_not_grow_queue_beyond_max_pages`、`::frontier_payload_budget_is_bounded_and_preserves_state_on_failure`、`::unsafe_link_regex_is_rejected_before_fetch` |

## (c) CDP・ブラウザ状態

| 脅威 | 対策 | 回帰テスト |
|---|---|---|
| 任意の外部CDP endpointへの接続 | `ws`/`wss`のみ、URL内資格情報・制御文字を拒否、loopback以外は`RUSTSCRAPLING_CDP_ALLOWED_HOSTS`の明示allowlistが必要（D-012） | `browser/src/lib.rs::cdp_endpoint_tests::only_loopback_or_allowlisted_websocket_endpoints` |
| ブラウザが自分で追うリダイレクト・ページ内サブリソース・JS遷移・iframeから内部アドレスへ到達する | ポリシー有効時はブラウザを`127.0.0.1`の検査付きプロキシだけ経由で外向きさせる（Chromeは`--proxy-bypass-list=<-loopback>`で暗黙のloopbackバイパスも外し、QUIC・WebRTC・DNS prefetchを無効化）。要求は必ず`CONNECT host:port`かabsolute-formで届くので、文書・リダイレクトhop・`<img>`・`<script>`・`<iframe>`・`fetch()`/XHR・`location=`がすべて同じ検査を受ける（D-027） | `browser/tests/net_guard_proxy.rs::connect_tunnels_only_to_checked_addresses`、`::absolute_form_requests_are_checked_and_forwarded_in_origin_form`、`browser/tests/net_guard_browser_e2e.rs::chrome_sends_every_request_through_the_guard`（`https://`＝`CONNECT`・`ws://`・`wss://` を含む）、`::obscura_sends_every_request_through_the_guard` |
| ブラウザ側の名前解決が検査時と異なる（DNSリバインディング） | ブラウザは宛先名を解決しない。プロキシが名前を1回だけ解決して判定し、**通ったアドレスへdialする**（ブラウザの`--host-resolver-rules`を変えても接続先は変わらない）。許可ホストも固定する。ポリシー有効時に`connect()`（外部CDP）は使わない | `net_guard_proxy.rs::a_rebinding_name_is_resolved_once_and_the_checked_answer_is_dialled`、`net_guard_browser_e2e.rs::chrome_sends_every_request_through_the_guard`（ガード無しの対照では同じ名前が内部アドレスへ到達することを確認） |
| ブラウザ経由の内部宛先到達が無言の空ページになる | 拒否した宛先はホスト名だけを記録し、`browser_open`/`browser_fetch`/`browser_fetch_once`/`browser_evaluate`/`browser_actions`が`blocked_by_policy`を返す（fail-closed、URL・path・queryは出さない）。記録は上限で打ち切らず**最新32件を残す**ので、拒否が33件以上あっても記録が空にならない（D-027レビュー対応） | `mcp/src/backend.rs::destination_policy_tests::refused_browser_destinations_are_a_policy_error`、`::the_browser_guard_classifies_with_the_http_rule`、`browser/tests/net_guard_proxy.rs::the_newest_refusals_survive_a_flood_of_names` |
| 悪意あるページがガードの資源（fd・メモリ）を使い切る（多数のサブリソース接続・無通信トンネル・多アドレスdial） | 同時接続は定数（`MAX_CONCURRENT_CONNECTIONS=256`）で、超過分は`503`で型付きに拒否する（relayタスクも上流ソケットも作らない）。relayは無通信120秒・全体15分で閉じ、dialは全アドレス合計30秒の予算で打ち切る。上限は定数、テストは`RelayLimits`で短縮する（D-027レビュー対応） | `browser/tests/net_guard_proxy.rs::connections_beyond_the_ceiling_are_refused_and_released`、`::a_silent_tunnel_is_closed_by_the_idle_budget`、`::a_busy_tunnel_survives_the_idle_budget`、`::the_dial_budget_bounds_a_long_answer_list` |
| ページがガード自身のポートを特定してself-dialさせ、接続を保持させる | ガードのlistenerアドレスは宛先として拒否する（許可ホストでも）。403で拒否し、拒否記録には入れない（同じホスト名が別ポートの正規fixtureで使われるため） | `browser/tests/net_guard_proxy.rs::the_guard_never_dials_its_own_listener` |
| 同一ホストの他ユーザー・他プロセスがガードのプロキシを使い、公開宛先への無認証リレーや許可済み内部ホストへの到達に使う | 接続元uidを確認し、自プロセスと違えば403で切る（Linux。TCPは`SO_PEERCRED`非対応なので、acceptした相手のローカルアドレスと、相手から見たリモートアドレス（ガードの待ち受け）の組を`/proc/net/tcp`で引き、その`uid`列＝ソケット所有者と比較する。同じ一時ポートの以前の接続が残した`TIME_WAIT`の行は所有者がない（uid 0）ので照合から除く。クライアント側ソケットの所有者は偽装できない）。加えて起動ごとの32バイト乱数トークンを要求でき（`with_proxy_token`）、`Proxy-Authorization`不一致は`407`で宛先解決もdialもせず拒否する（定数時間比較）。ただし同梱の起動経路はトークンを送れない：Chromeの`--proxy-server`は資格情報を運べず、Obscura v0.2.7のstealthビルドは素のhttp要求に`Proxy-Authorization`を付けない（CIで407を観測）ため、両方とも所有者照合のみ（残余リスクに記載） | `browser/src/net_guard.rs::tests::peer_credentials_report_the_running_user`、`browser/tests/net_guard_proxy.rs::a_token_guard_requires_its_own_credential`、`browser/tests/net_guard_browser_e2e.rs::obscura_sends_every_request_through_the_guard`（トークン認証つきの既定経路） |
| 呼び出し元の起動引数でガードを外す（`--proxy-server`等の後勝ち上書き） | ガード使用時は`--proxy-server`・`--proxy-bypass-list`・`--proxy-pac-url`・`--no-proxy-server`・`--proxy-auto-detect`・`--enable-quic`を`extra_args`で渡すと`InvalidArgument`。ガードのフラグは`extra_args`の後に並べ、同じスイッチの重複でも勝たないようにする（WebRTC系は本家互換の`block_webrtc`が渡すため拒否しない。ガード自身が最後に同じ値を置く） | `browser/tests/net_guard_proxy.rs::a_guarded_launch_refuses_switches_that_would_disable_the_guard` |
| 利用者の通常Chromeプロファイルの使用・改変 | 自前起動は常に起動ごとの一時プロファイル（終了時削除）、`--password-store=basic`はこの使い捨てプロファイルに限る（D-010） | `browser/tests/local_chrome.rs`（opt-in） |
| 悪意ある状態ファイル（symlink、巨大、深いネスト、型不正、IndexedDB） | 状態ファイル名は単純名のみ（パス区切り不可）、状態ディレクトリはsymlink不可・0700必須、読込は通常ファイル・4MiB以下・`O_NOFOLLOW`、`deny_unknown_fields`、IndexedDBはページ内APIで収集・復元(D-035追記)。JSONで表せない値とPlaywrightの`keyEncoded`/`valueEncoded`は型付き拒否、件数・サイズは副作用前に検証 | `browser/src/lib.rs::state_file_tests::malicious_state_files_are_refused`、`mcp/tests/runtime.rs`（`invalid_state_path`） |
| 状態ファイル書込で既存資格情報の上書き・symlink追従 | `create_new`（既存・symlinkに書かない）、0600、失敗時削除 | `browser/src/lib.rs::state_file_tests::state_writes_are_private_and_never_overwrite_or_follow_links` |
| ネットワーク履歴・本文・URL・ヘッダーの漏えい | 本文はXHR/Fetchテキストのみ・件数/総量上限・session-local ID、URLのquery/機密JSONキーを伏せる（ヒューリスティックで万能ではない） | `browser/src/lib.rs::credential_values_in_json_and_urls_are_redacted`、`::network_history_is_bounded_and_old_ids_are_not_reused`、`browser/tests/network_bodies_mock.rs::text_api_bodies_are_bounded_and_scoped_to_the_page_session`、`mcp/tests/network_cdp.rs::response_bodies_are_redacted_and_ids_survive_evictions`、`mcp/src/backend.rs::total_body_limit_is_enforced_without_reassigning_ids` |
| CDP応答待ちの無限待機 | 遷移・CDPコマンドに期限 | `browser/tests/navigation_timeout.rs::navigation_deadline_also_bounds_the_cdp_command_ack` |

## (d) MCPクライアント引数

| 脅威 | 対策 | 回帰テスト |
|---|---|---|
| スキーマ外の引数・境界外の数値・型不正 | 本家と同一のinputSchemaで検証（enum/型/範囲/必須）、outputSchemaも検証 | `mcp/src/lib.rs::validates_required_enums_types_and_bounds`、`mcp/src/backend.rs::numeric_network_arguments_require_exact_bounded_integers`、`mcp/tests/actions_runtime.rs::actions_are_validated_like_upstream_before_the_session_is_used` |
| 存在しないsessionでの操作・偽成功 | 実sessionが無ければtyped error、IDを捏造しない | `mcp/tests/runtime.rs::browser_session_operations_require_a_real_session` |
| 未実装機能の偽成功 | `unsupported` typed error（未対応の引数・操作。認証付きブラウザproxyは実装済み: 資格情報はCDP `Fetch.authRequired`で供給し、`Fetch.enable`は資格情報がある時のみ・`urlPattern *`） | `mcp/tests/browser_options.rs::browser_session_and_fetch_options_take_effect`（opt-in Chrome） |

| MCP streamable-HTTPの無認証公開 | `mcp --http`はtoken（`--auth-token`/`SCRAPLING_MCP_AUTH_TOKEN`）が無ければ本家同文で起動拒否、`--no-auth`で明示解除。Bearer tokenを定数時間比較、`/mcp`以外は404 | `cli/tests/mcp_command.rs::mcp_streamable_http_requires_token_and_checks_hosts`、`mcp/src/http_transport.rs::tests` |
| 外部公開MCP経由のSSRF（内部ネットワーク読み取り） | 非loopbackの`--host`では既定で`NetworkPolicy.block_private`：URLのホストがloopback/private/link-local/CGNAT/NAT64/6to4等（名前解決後）なら`blocked_by_policy`、明示許可は`--allow-internal-host`/`--allow-private-network`。HTTPリダイレクトは常に`safe`扱い、per-callの`cdp_url`/`executable_path`とproxyは拒否（D-014、D-024。本家は無制限）。HTTP層は検査済みアドレスを固定して接続するため再解決では回避できない（D-023）。許可リストの照合はHTTP層と同じ`normalize_host`（D-024） | `mcp/tests/network_policy.rs::exposed_servers_refuse_internal_destinations`、`::exposed_servers_refuse_caller_supplied_proxies`、`dns_rebinding.rs::checked_addresses_are_the_dialled_addresses`、`http/tests/internal_addresses.rs`、`mcp/src/backend.rs::destination_policy_tests::the_allowlist_uses_the_shared_host_normalization` |
| 外部公開MCPの`timeout: null`・全hop・再試行による長時間保持 | 外部公開時はサーバ側上限`CallLimits`（hop 120秒、呼び出し全体300秒）で打ち切り、型付き`timeout`を返す。`timeout: null`（本家86,400秒）もhop上限に丸める（D-024） | `mcp/tests/network_policy.rs::exposed_servers_bound_the_hop_and_whole_call_time`、`mcp/src/backend.rs::destination_policy_tests::exposed_calls_have_server_side_time_limits` |
| DNSリバインディング | loopback bind時はloopback Hostのみ受理、`--allowed-host`指定時はHostとOriginを許可リストで検査（本家`TransportSecuritySettings`相当）。加えて取得先は接続時点で固定済みアドレスに限定（D-023） | 同上（`Host: evil.example`→403）、`dns_rebinding.rs::checked_addresses_are_the_dialled_addresses` |
| セッション一覧からのCDP endpoint・資格情報の漏えい | 本家`_session_settings`どおりCDPセッションは`settings`を空で返す。HTTPセッションの設定にプロキシ資格情報を載せない（D-023） | `mcp/src/backend.rs::destination_policy_tests::cdp_sessions_report_no_settings_and_never_echo_the_endpoint`、`mcp/tests/security_redaction.rs::proxy_and_request_credentials_never_appear_in_tool_output` |

## (e) daemon IPCとstate file

| 脅威 | 対策 | 回帰テスト |
|---|---|---|
| 未認証の呼び出し（tool/fetch/stop） | loopback bindのみ、32バイト乱数トークン、定数時間比較。誤り・空・前方一致・欠落トークンはtool hostにもfetch backendにも到達しない | `daemon/tests/ipc_security.rs::unauthenticated_malformed_oversized_and_stalled_requests_are_refused`、`daemon/tests/local_e2e.rs::localhost_authenticated_ipc_singleflight_revalidation_rate_and_shutdown` |
| 不正・巨大・深いネスト・送信途中で止まるフレーム | 16MiB上限、JSON再帰上限、要求タイムアウトで切断、daemonは継続稼働 | `daemon/tests/ipc_security.rs`（同上） |
| 改ざんされたdiscovery state（非loopback宛） | 非loopbackアドレスを拒否し、トークンを出力しない | `cli/tests/daemon_commands.rs::daemon_rejects_non_loopback_state_without_echoing_token` |
| state fileの乗っ取り・権限 | create-new（既存を上書きしない）、0600、共有ディレクトリをchmodしない | `local_e2e.rs::existing_shared_directory_is_not_chmodded` |
| キャッシュ/学習の永続化で資格情報が残る・破損行の復元 | 資格情報付きは永続化しない、期限切れ・破損行は復元しない | `local_e2e.rs::cache_and_learning_survive_restart_but_credentials_do_not`、`::expired_and_corrupted_persistent_rows_are_not_restored` |
| Spider checkpointの秘密保存・symlink | checkpointは所有者限定、symlinkを読まない、body/header付きRequestは明示opt-in | `spider/src/lib.rs::checkpoint_is_private_and_never_reads_a_state_symlink`、`::sensitive_requests_require_explicit_checkpoint_opt_in`、`::header_case_identity_and_debug_redaction` |
| CLIの一時出力（`shell view`）が他ユーザーに読まれる | 0600・create-new | `cli/tests/shell_command.rs::errors_are_typed_and_scripts_from_stdin_work` |

## (f) 第三者依存・配布物

| 脅威 | 対策 | 回帰テスト／証跡 |
|---|---|---|
| 既知脆弱性のある依存 | RustSec DBで`cargo audit --deny warnings`（CI `supply-chain`ジョブ）。初回走査で`zip 2.6.1`の4件（RUSTSEC-2026-0367/0368/0369/0429、いずれも未使用の`extract()`系）とunmaintainedの`rustls-pemfile`を検出→zip 9.3.0へ更新・PEM読込を`rustls-pki-types`へ置換し0件 | CI `supply-chain` |
| 依存のライセンス違反・不明 | `Cargo.lock`固定、CycloneDX SBOM、copyleft/ライセンス欠落でCI失敗 | `scripts/sbom.py`（CI step）、`SBOM.cdx.json` |
| 改ざんされたブラウザ配布物 | `install`は固定SHA-256・サイズ照合、staging展開、パス走査・逸脱symlink拒否、失敗時cleanup | `cli/src/install.rs::tests::extraction_rejects_traversal_and_keeps_modes`、`cli/tests/install_command.rs::pinned_checksum_mismatch_installs_nothing` |
| 移植コードの出典・ライセンス | NOTICE / `licenses/` に記録（Scrapling BSD-3、patchright Apache-2.0、markdownify MIT） | `NOTICE` |

## 既知の残余リスク（G-11をPASSにしない理由）

- 外部公開（非loopback bind）のMCP HTTPでは内部宛先を拒否する（D-014）。HTTP取得は初回要求も全リダイレクトhopも、検査したアドレスを固定して接続するためDNS再解決（TOCTOU）では回避できない（D-023）。呼び出し元指定のproxyは全経路で拒否し、宛先範囲・hop解決・pin毒化・時間上限も締めた（D-024）。
- **ブラウザ経路（D-027で閉塞）**：ポリシー有効時はブラウザの外向き経路を検査付きloopbackプロキシだけにした。文書・リダイレクトhop・サブリソース・iframe・`fetch()`/XHR・`location=`は届いた時点で宛先を1回解決して判定し、通ったアドレスへdialするので、DNSリバインディングでも内部アドレスへ接続しない（ChromeとObscuraのE2Eで内部側の受信0件を確認）。残る限界は次の3点。
  - プロキシはTLSトンネル（`CONNECT`）の中身を見ない。HTTPSのリダイレクトは「新しい接続先`CONNECT`」として再検査されるが、同一オリジン内の遷移は同一接続先のままであり、その中で何を取得するかはブラウザとサーバの責務（オリジンは検査済み）。
  - `connect()`で外部の既存ブラウザへ接続する場合、egressを起動後に差し替えられないためガードできない。外部公開MCPは`cdp_url`自体を拒否する（D-014、D-027）ので到達しない。**外部公開MCPはObscuraを起動しない**（MCPの起動経路はChromeのみ）ため、外部公開時のブラウザはChromeに限られる。
  - プロキシを迂回し得る非HTTPトランスポートは起動引数で無効化している（QUIC・非プロキシUDPのWebRTC・DNS prefetch）が、ブラウザ実装が将来増やす経路までは保証しない。ポリシー有効時に増えたら`net_guard_browser_e2e.rs`の内部受信0件テストが落ちる。
  - ガードの資源上限（同時256接続・無通信120秒・relay全体15分・dial合計30秒）は定数で、攻撃者が正当な長い転送を切らせる可能性は残る（可用性のtrade-offとして受け入れる）。上限が効いていることはlocalhostの回帰テストで確認するが、実ブラウザでの負荷試験はしていない。
  - **同一ユーザーの他プロセスは信頼済み**：uidゲートは他ユーザーを閉じるが、同一uidのプロセスは`/proc/<pid>/mem`や`/proc/<pid>/environ`（トークン付きproxy URLを環境変数で渡した場合）を読めるため、トークンもuidも境界にならない。プロキシのenforcementは「他ユーザー・別uid」に対してのみ意味を持つ。
  - uidゲート（`/proc/net/tcp`の所有者照合）は**Linuxのみ**。macOS/Windowsでは同等の仕組みを使っていないため、ガードのプロキシは同じホストの他ユーザーからも到達できる（外部公開MCPはLinuxを前提とする。他OSでは`docs/THREAT_MODEL.md`のこの行が残余リスク）。
  - 同梱の検査付きガード経路は`Fetch`ドメインを有効化しない（D-027の設計どおり、回帰試験で固定）。資格情報付きproxyはユーザー設定のproxyに対してのみCDP `Fetch.authRequired`で供給され（`Fetch.enable`は資格情報がある時のみ・`urlPattern *`）、ガード経路では資格情報付きproxyは型付き拒否する。Chromeの`--proxy-server`は資格情報を運ばず、Obscura v0.2.7のstealthビルドは資格情報つきproxy URLでも素のhttp要求に`Proxy-Authorization`を付けない（CI run 46210478439で407を観測）。どちらも所有者照合だけに依存し、トークンは資格情報を送れるクライアント向けの機能として残す。
  - `https`/`wss` のブラウザレベル証拠は「ブラウザが内部アドレスへ直結しないこと（拒否側）」に限る。信頼された証明書を持つTLS fixtureを置かないため、ガード経由で**成功する**https取得のブラウザE2Eは無い（TLSトンネルは中身を検査しないので、オリジン検査は`CONNECT`時点で完了している）。`ws`/`wss` のE2EはChromeのみ（ObscuraのWebSocket実装は対象外）。
- **残る限界2（プロキシ）**：プロキシを使えるのはポリシー無効時だけなので、外部公開構成でプロキシ経由の宛先解決（プロキシ側での再解決）は起きない。ただし運用者が環境変数（`HTTPS_PROXY`等）で設定したプロキシは呼び出し元の入力ではないため許容しており、その構成では宛先レグの解決がプロキシ側で行われ、固定表（pin）の保証はプロキシの接続先までに留まる。プロキシ自体の接続先・転送先は運用者とプロキシの責務。
- ネットワーク秘匿はヒューリスティック（URL query・既知キー名）であり、アプリ固有の秘密を完全には伏せない（ブラウザのネットワーク履歴）。HTTP層の秘匿範囲は「エラー・ログ・セッション設定に資格情報を出さない」で、成功応答の`url`は本家どおり要求URLを返す（呼び出し元自身の入力。D-023）。
- 認証付きブラウザproxyは実装済み（D-035、`agent/w32-proxy`）。資格情報はargv・`Debug`・エラー文言・`Network`履歴・セッション設定・CDP履歴へ出さない回帰試験で固定する。
- Chrome サンドボックス：root実行環境ではChromeが`--no-sandbox`無しで起動しない。テスト用ラッパーのみで付与し、本番起動では付与しない（Playwright/本家は既定で`--no-sandbox`）。
- 24時間連続稼働での資源回収（G-10）は未実施。
