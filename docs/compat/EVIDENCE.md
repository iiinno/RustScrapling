# EVIDENCE.md: 本家公開機能 → Rust入口 → 試験（G-01）

`docs/compat/EVIDENCE.json`から`oracle/check_evidence.py`で生成。各行のテスト関数の実在は機械検査済み。
テストの合否はCI（参照テストを全て実行）で確認する：**緑のSHAでのみ証跡**。`unmapped`は未紐付け（未検証）であり、PASSではない。

| 種別 | 総数 | verified | partial | unsupported | unmapped |
| --- | ---: | ---: | ---: | ---: | ---: |
| mcp_tool | 16 | 9 | 7 | 0 | 0 |
| action | 12 | 12 | 0 | 0 | 0 |
| cli | 10 | 7 | 3 | 0 | 0 |
| module_function | 30 | 1 | 2 | 0 | 27 |
| method | 196 | 53 | 7 | 2 | 134 |
| inherited_method | 130 | 4 | 0 | 0 | 126 |
| **合計** | 394 | 86 | 19 | 2 | 287 |

| 種別 | ID | 判定 | Rust | テスト | 備考 |
| --- | --- | --- | --- | --- | --- |
| mcp_tool | `browser_actions` | verified | BrowserPage::run_actions | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome`<br>`actions_runtime.rs::actions_are_validated_like_upstream_before_the_session_is_used`<br>`actions_runtime.rs::browser_actions_chain_on_real_chrome_if_available` |  |
| mcp_tool | `browser_evaluate` | verified | BrowserPage::evaluate_expression | `browser_options.rs::browser_session_and_fetch_options_take_effect`<br>`chrome_data_e2e.rs::chrome_data_url_dom_screenshot_and_explicit_evaluation` |  |
| mcp_tool | `browser_extract` | verified | RuntimeBackend::browser_extract (ARIA snapshot port) | `aria_snapshot_chrome_e2e.rs::aria_snapshots_match_pinned_upstream_fixtures`<br>`runtime.rs::browser_get_and_session_if_chrome_is_available` | Snapshots byte-identical to upstream fixtures (6/6). |
| mcp_tool | `browser_fetch` | partial | RuntimeBackend::browser_fetch / fetch_on_page | `browser_options.rs::browser_session_and_fetch_options_take_effect`<br>`runtime.rs::browser_get_and_session_if_chrome_is_available` | solve_cloudflare=true is 'unsupported'. |
| mcp_tool | `browser_fetch_once` | partial | RuntimeBackend::browser_once | `browser_options.rs::browser_session_and_fetch_options_take_effect` | solve_cloudflare and additional_args are 'unsupported'. |
| mcp_tool | `browser_load_state` | partial | BrowserClient::restore_state_file_for_page | `mock_cdp.rs::state_roundtrip_and_screenshots_via_mock_cdp`<br>`lib.rs::malicious_state_files_are_refused` | IndexedDB unsupported. |
| mcp_tool | `browser_network_request` | partial | RuntimeBackend::network_request | `network_cdp.rs::response_bodies_are_redacted_and_ids_survive_evictions`<br>`network_bodies_chrome_e2e.rs::real_chrome_captures_sanitized_xhr_json_body` |  |
| mcp_tool | `browser_network_requests` | partial | RuntimeBackend::network_list | `network_cdp.rs::response_bodies_are_redacted_and_ids_survive_evictions` | 128 records / 1 MiB bodies (upstream 1000 / 20 MiB); URLs redacted. |
| mcp_tool | `browser_open` | partial | RuntimeBackend::browser_open | `browser_options.rs::browser_session_and_fetch_options_take_effect`<br>`session_reuse_chrome_e2e.rs::headed_session_is_reused_across_rounds` | additional_args and authenticated proxies return 'unsupported'. |
| mcp_tool | `browser_save_state` | partial | BrowserClient::save_state_file_for_page | `mock_cdp.rs::state_roundtrip_and_screenshots_via_mock_cdp`<br>`lib.rs::state_writes_are_private_and_never_overwrite_or_follow_links` | Cookies and active-origin localStorage; IndexedDB unsupported. |
| mcp_tool | `browser_screenshot` | verified | RuntimeBackend::browser_screenshot | `mock_cdp.rs::state_roundtrip_and_screenshots_via_mock_cdp`<br>`runtime.rs::browser_get_and_session_if_chrome_is_available` |  |
| mcp_tool | `close_session` | verified | RuntimeBackend::close_session | `runtime.rs::real_http_and_http_session_round_trip`<br>`browser_options.rs::browser_session_and_fetch_options_take_effect` |  |
| mcp_tool | `list_sessions` | verified | RuntimeBackend::list_sessions | `browser_options.rs::browser_session_and_fetch_options_take_effect`<br>`mcp_command.rs::mcp_streamable_http_requires_token_and_checks_hosts` |  |
| mcp_tool | `make_request` | verified | rustscrapling-mcp RuntimeBackend::http_request | `http_options.rs::http_tools_honour_upstream_arguments`<br>`runtime.rs::real_http_and_http_session_round_trip`<br>`extract_command.rs::extract_matches_pinned_upstream_cli_outputs` | Schema identical to the live upstream tools/list (MCP_RUNTIME_SCHEMA_LIVE_V05); content via the Convertor port (240/240). |
| mcp_tool | `open_request_session` | verified | RuntimeBackend::open_http | `runtime.rs::real_http_and_http_session_round_trip`<br>`http_options.rs::http_tools_honour_upstream_arguments` |  |
| mcp_tool | `session_make_request` | verified | RuntimeBackend::http_request (session cookie jar) | `http_options.rs::http_tools_honour_upstream_arguments`<br>`runtime.rs::real_http_and_http_session_round_trip` |  |
| action | `checkbox` | verified | BrowserAction::Checkbox | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `click` | verified | BrowserAction::Click | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome`<br>`session_reuse_chrome_e2e.rs::headed_session_is_reused_across_rounds` |  |
| action | `combobox` | verified | BrowserAction::Combobox | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `dialog` | verified | BrowserAction::Dialog | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `move` | verified | BrowserAction::Move | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `press_key` | verified | BrowserAction::PressKey | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `radio` | verified | BrowserAction::Radio | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `textbox` | verified | BrowserAction::Textbox | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `wait_element` | verified | BrowserAction::WaitElement | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `wait_load` | verified | BrowserAction::WaitLoad | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `wait_time` | verified | BrowserAction::WaitTime | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| action | `wheel` | verified | BrowserAction::Wheel | `all_actions_chrome_e2e.rs::every_upstream_action_variant_runs_on_real_chrome` |  |
| cli | `CLI.delete` | verified | rustscrapling extract delete | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs` |  |
| cli | `CLI.extract` | verified | rustscrapling extract | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs`<br>`extract_command.rs::extract_rejects_unknown_extensions_and_bodies_on_get_without_writing` |  |
| cli | `CLI.fetch` | partial | rustscrapling extract fetch | `extract_command.rs::extract_fetch_renders_javascript_with_real_chrome`<br>`extract_command.rs::extract_rejects_unknown_extensions_and_bodies_on_get_without_writing` | --block-ads, --dns-over-https and --solve-cloudflare are 'unsupported'. |
| cli | `CLI.get` | verified | rustscrapling extract get | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs` |  |
| cli | `CLI.install` | partial | rustscrapling install | `install_command.rs::pinned_checksum_mismatch_installs_nothing`<br>`install_command.rs::user_pinned_version_installs_records_and_is_used`<br>`install_command.rs::dry_run_reports_plan_without_side_effects` | Chrome for Testing with SHA-256 pins instead of playwright install; no OS packages (install-deps). |
| cli | `CLI.main` | verified | rustscrapling (clap root) | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs`<br>`mcp_command.rs::mcp_subcommand_lists_the_upstream_tools` |  |
| cli | `CLI.mcp` | verified | rustscrapling mcp | `mcp_command.rs::mcp_subcommand_lists_the_upstream_tools`<br>`mcp_command.rs::mcp_streamable_http_requires_token_and_checks_hosts` |  |
| cli | `CLI.post` | verified | rustscrapling extract post | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs` |  |
| cli | `CLI.put` | verified | rustscrapling extract put | `extract_command.rs::extract_matches_pinned_upstream_cli_outputs` |  |
| cli | `CLI.shell` | partial | rustscrapling shell | `shell_command.rs::uncurl_matches_upstream_curl_parser_oracle`<br>`shell_command.rs::fetch_select_extract_and_history_loop`<br>`shell_command.rs::errors_are_typed_and_scripts_from_stdin_work` | Command language instead of IPython (no arbitrary Python evaluation). |
| module_function | `scrapling.core.shell.show_page_in_browser` | partial | shell `view` | `shell_command.rs::errors_are_typed_and_scripts_from_stdin_work` | Writes a private temp file; opens $BROWSER only when set. |
| module_function | `scrapling.core.translator.css_to_xpath` | partial | rustscrapling_select::translator::css_to_xpath | `upstream_selector_parity.rs::css_to_xpath_matches_cssselect_output` | 型/universal/#id/.class/属性の存在・=・*=・4結合子・::text/::attr・カンマ結合を cssselect 形式で出力。擬似クラスや ^=/$=/~=/|= は型付きエラー。 |
| module_function | `scrapling.spiders.throttle.parse_retry_after` | verified | rustscrapling-spider Retry-After parsing | `lib.rs::retry_after_seconds_and_http_date_are_bounded` |  |
| method | `Selector.__contains__` | verified | rustscrapling_select::public_selector::Selector::contains | `upstream_selector_parity.rs::getitem_and_contains_read_attributes` |  |
| method | `Selector.__getitem__` | verified | rustscrapling_select::public_selector::Selector::getitem | `upstream_selector_parity.rs::getitem_and_contains_read_attributes` | テキスト選択では TypeError 相当の型付きエラー。 |
| method | `Selector.__init__` | partial | rustscrapling_dom::libxml_backend::parse_html + rustscrapling_select::public_selector::Selector::new | `upstream_selector_parity.rs::initialization_parses_content_and_keeps_comments` | content(str)/keep_comments/root(document) を確認。url/encoding/huge_tree/adaptive/storage 引数は未対応。 |
| method | `Selector.attrib` | partial | rustscrapling_select::public_selector::Attributes | `upstream_selector_parity.rs::attrib_reads_attributes_in_document_order` | 読み取り専用ビュー（get/contains/iter/len）。AttributesHandler の更新・search_values・json は別項目。 |
| method | `Selector.below_elements` | verified | rustscrapling_select::public_selector::Selector::below_elements | `upstream_selector_parity.rs::below_elements_lists_descendants` | XPath `.//*` 相当（自身を含まない）。 |
| method | `Selector.body` | partial | rustscrapling_select::public_selector::Selector::body | `upstream_selector_parity.rs::body_returns_the_attached_raw_body` | str の raw body を `with_body` で保持する形のみ。bytes body は未対応。 |
| method | `Selector.children` | verified | rustscrapling_select::public_selector::Selector::children | `upstream_selector_parity.rs::parent_children_and_siblings_navigation` |  |
| method | `Selector.css` | verified | rustscrapling_select::css::css | `stage1_fixtures.rs::stage1_compat_fixtures` |  |
| method | `Selector.find` | verified | rustscrapling_select::public_selector::Selector::find | `upstream_selector_parity.rs::find_all_matches_class_tokens`<br>`upstream_selector_parity.rs::find_all_matches_values_needing_css_escapes` |  |
| method | `Selector.find_all` | verified | rustscrapling_select::public_selector::Selector::find_all | `upstream_selector_parity.rs::find_all_matches_class_tokens`<br>`upstream_selector_parity.rs::find_all_keeps_filtering_on_a_blank_class`<br>`upstream_selector_parity.rs::find_all_matches_values_needing_css_escapes`<br>`upstream_selector_parity.rs::find_all_without_arguments_is_a_type_error` | class の複数トークン・空 class・CSS エスケープを要する属性値を上流テストどおり確認。 |
| method | `Selector.find_ancestor` | verified | rustscrapling_select::public_selector::Selector::find_ancestor | `upstream_selector_parity.rs::find_ancestor_matches_upstream_cases` |  |
| method | `Selector.find_by_regex` | verified | rustscrapling_select::text_search::find_by_regex | `stage2_fixtures.rs::find_results_match_oracle` |  |
| method | `Selector.find_by_regex@overload:1152` | verified | rustscrapling_select::text_search::find_by_regex | `upstream_selector_parity.rs::find_by_regex_first_and_all` | first_match=true を確認。 |
| method | `Selector.find_by_regex@overload:1161` | verified | rustscrapling_select::text_search::find_by_regex | `upstream_selector_parity.rs::find_by_regex_first_and_all` | first_match=false を確認。 |
| method | `Selector.find_by_text` | verified | rustscrapling_select::text_search::find_by_text | `stage2_fixtures.rs::find_results_match_oracle` |  |
| method | `Selector.find_by_text@overload:1084` | verified | rustscrapling_select::text_search::find_by_text | `upstream_selector_parity.rs::find_by_text_first_and_all` | first_match=true（単一結果）を確認。 |
| method | `Selector.find_by_text@overload:1094` | verified | rustscrapling_select::text_search::find_by_text | `upstream_selector_parity.rs::find_by_text_first_and_all` | first_match=false（全件）を確認。 |
| method | `Selector.find_similar` | verified | rustscrapling_adaptive::find_similar | `stage2_fixtures.rs::find_results_match_oracle`<br>`stage2_commands.rs::select_similar_relocate_and_adaptive_fallback_match_oracle` |  |
| method | `Selector.get` | verified | rustscrapling_select::public_selector::Selector::get | `upstream_selector_parity.rs::get_and_getall_serialise_the_node` | 要素は outer HTML、テキスト結果は文字列。 |
| method | `Selector.get_all_text` | verified | rustscrapling_select::public_selector::Selector::get_all_text | `upstream_selector_parity.rs::get_all_text_keeps_interleaved_text_nodes`<br>`upstream_selector_parity.rs::get_all_text_keeps_text_after_comment`<br>`upstream_selector_parity.rs::get_all_text_honours_separator_ignore_tags_and_valid_values` | separator/strip/ignore_tags/valid_values と、コメント後ろの tail テキストを確認。 |
| method | `Selector.getall` | verified | rustscrapling_select::public_selector::Selector::getall | `upstream_selector_parity.rs::get_and_getall_serialise_the_node` | 1要素の Vec を返す。 |
| method | `Selector.has_class` | verified | rustscrapling_select::public_selector::Selector::has_class | `upstream_selector_parity.rs::has_class_checks_class_tokens` |  |
| method | `Selector.html_content` | verified | rustscrapling_dom::serialize::outer_html | `upstream_selector_parity.rs::html_content_serialises_like_lxml` | lxml tostring(method="html", with_tail=False) 相当。テキスト/属性エスケープ、void要素、script/style の生テキストを確認。 |
| method | `Selector.iterancestors` | verified | rustscrapling_select::public_selector::Selector::iterancestors | `upstream_selector_parity.rs::iterancestors_matches_upstream_cases` | 上流 tests/parser/test_ancestor_navigation.py のアサーションを移植。 |
| method | `Selector.json` | verified | rustscrapling_select::public_selector::Selector::json | `upstream_selector_parity.rs::json_parses_text_and_body` | テキスト選択・raw body の双方を確認。不正 JSON は型付きエラー。 |
| method | `Selector.next` | verified | rustscrapling_select::public_selector::Selector::next | `upstream_selector_parity.rs::next_and_previous_walk_element_siblings` |  |
| method | `Selector.parent` | verified | rustscrapling_select::public_selector::Selector::parent | `upstream_selector_parity.rs::parent_children_and_siblings_navigation` | テキスト選択は lxml smart string と同じく直前ノード/コンテナを親にする。 |
| method | `Selector.path` | verified | rustscrapling_select::public_selector::Selector::path | `upstream_selector_parity.rs::path_lists_ancestors_nearest_first` |  |
| method | `Selector.prettify` | unsupported | rustscrapling_select::public_selector::Selector::prettify |  | lxml の pretty_print=True 相当の整形出力が未実装。呼ぶと PublicSelectorError::Unsupported を返し、成功を装わない。 |
| method | `Selector.previous` | verified | rustscrapling_select::public_selector::Selector::previous | `upstream_selector_parity.rs::next_and_previous_walk_element_siblings` |  |
| method | `Selector.re` | verified | rustscrapling_select::public_selector::Selector::re | `upstream_selector_parity.rs::re_and_re_first_match_upstream_examples` |  |
| method | `Selector.re_first` | verified | rustscrapling_select::public_selector::Selector::re_first | `upstream_selector_parity.rs::re_and_re_first_match_upstream_examples` |  |
| method | `Selector.relocate` | verified | rustscrapling_adaptive::relocate | `stage2_fixtures.rs::oracle_database_relocates`<br>`stage2_commands.rs::select_similar_relocate_and_adaptive_fallback_match_oracle` |  |
| method | `Selector.relocate@overload:513` | partial | rustscrapling_adaptive::scoring::relocate | `stage2_fixtures.rs::oracle_database_relocates`<br>`stage2_commands.rs::select_similar_relocate_and_adaptive_fallback_match_oracle` | overload の戻り値型（Selectors / HtmlElement list）の区別は select クレートに無く、適応エンジンと CLI 経由で確認。 |
| method | `Selector.relocate@overload:518` | partial | rustscrapling_adaptive::scoring::relocate | `stage2_fixtures.rs::oracle_database_relocates`<br>`stage2_commands.rs::select_similar_relocate_and_adaptive_fallback_match_oracle` | overload の戻り値型（Selectors / HtmlElement list）の区別は select クレートに無く、適応エンジンと CLI 経由で確認。 |
| method | `Selector.retrieve` | partial | rustscrapling_adaptive::storage::SqliteStorage::retrieve | `stage2_fixtures.rs::oracle_database_relocates` | identifier による取得と relocate まで確認。Selector からの適応エントリは未提供。 |
| method | `Selector.save` | unsupported | rustscrapling_adaptive::storage::SqliteStorage::save_element |  | 適応ストレージへの保存APIはあるが、Selector 単位の適応エントリ（storage 注入）が select クレートに無く、専用テストも無いため未対応として扱う。 |
| method | `Selector.siblings` | verified | rustscrapling_select::public_selector::Selector::siblings | `upstream_selector_parity.rs::parent_children_and_siblings_navigation` |  |
| method | `Selector.tag` | verified | rustscrapling_select::public_selector::Selector::tag | `upstream_selector_parity.rs::tag_and_text_follow_lxml` | テキスト・属性結果は lxml と同じ `#text`。 |
| method | `Selector.text` | verified | rustscrapling_select::public_selector::Selector::text | `upstream_selector_parity.rs::tag_and_text_follow_lxml` | lxml の `.text`（最初のテキスト子）を返す。TextHandler 自体は別項目。 |
| method | `Selector.urljoin` | partial | rustscrapling_select::public_selector::urljoin | `upstream_selector_parity.rs::urljoin_resolves_relative_urls` | http(s) の相対解決（ドットセグメント除去）のみ。IDN・既定ポート正規化・query/fragment の全組み合わせは未確認。 |
| method | `Selector.xpath` | verified | rustscrapling_select::xpath::xpath | `stage1_fixtures.rs::stage1_compat_fixtures` |  |
| method | `Selectors.__getitem__` | verified | rustscrapling_select::public_selector::Selectors::getitem | `upstream_selector_parity.rs::selectors_index_slice_and_properties` |  |
| method | `Selectors.__getitem__@overload:1217` | verified | rustscrapling_select::public_selector::Selectors::getitem | `upstream_selector_parity.rs::selectors_index_slice_and_properties` | 整数インデックス（負値含む）。 |
| method | `Selectors.__getitem__@overload:1221` | verified | rustscrapling_select::public_selector::Selectors::getitem_slice | `upstream_selector_parity.rs::selectors_index_slice_and_properties` | スライス。 |
| method | `Selectors.css` | verified | rustscrapling_select::public_selector::Selectors::css | `upstream_selector_parity.rs::selectors_css_and_xpath_flatten` | 各要素の結果を平坦化。 |
| method | `Selectors.filter` | verified | rustscrapling_select::public_selector::Selectors::filter | `upstream_selector_parity.rs::selectors_search_and_filter` | 上流 tests/parser/test_selectors_filter.py のアサーションを移植。 |
| method | `Selectors.first` | verified | rustscrapling_select::public_selector::Selectors::first | `upstream_selector_parity.rs::selectors_index_slice_and_properties` |  |
| method | `Selectors.get` | verified | rustscrapling_select::public_selector::Selectors::get | `upstream_selector_parity.rs::selectors_get_and_getall` |  |
| method | `Selectors.get@overload:1348` | verified | rustscrapling_select::public_selector::Selectors::get | `upstream_selector_parity.rs::selectors_get_and_getall` | 引数無し（None を返し得る）。 |
| method | `Selectors.get@overload:1351` | verified | rustscrapling_select::public_selector::Selectors::get_or | `upstream_selector_parity.rs::selectors_get_and_getall` | 既定値付き（現状は &str 既定値のみ）。 |
| method | `Selectors.getall` | verified | rustscrapling_select::public_selector::Selectors::getall | `upstream_selector_parity.rs::selectors_get_and_getall` |  |
| method | `Selectors.last` | verified | rustscrapling_select::public_selector::Selectors::last | `upstream_selector_parity.rs::selectors_index_slice_and_properties` |  |
| method | `Selectors.length` | verified | rustscrapling_select::public_selector::Selectors::length | `upstream_selector_parity.rs::selectors_index_slice_and_properties` |  |
| method | `Selectors.re` | verified | rustscrapling_select::public_selector::Selectors::re | `upstream_selector_parity.rs::selectors_re_and_re_first_flatten` |  |
| method | `Selectors.re_first` | verified | rustscrapling_select::public_selector::Selectors::re_first | `upstream_selector_parity.rs::selectors_re_and_re_first_flatten` |  |
| method | `Selectors.search` | verified | rustscrapling_select::public_selector::Selectors::search | `upstream_selector_parity.rs::selectors_search_and_filter` |  |
| method | `Selectors.xpath` | verified | rustscrapling_select::public_selector::Selectors::xpath | `upstream_selector_parity.rs::selectors_css_and_xpath_flatten` | 各要素の結果を平坦化。 |
| method | `SelectorsGeneration.generate_css_selector` | verified | rustscrapling_select::generate::generate_css_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | generate.rs は SelectorsGeneration._general_selection の移植。上流 tests/parser/test_selector_generation.py の期待値を移植し、生成セレクタで再選択できることも確認。 |
| method | `SelectorsGeneration.generate_full_css_selector` | verified | rustscrapling_select::generate::generate_full_css_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | generate.rs は SelectorsGeneration._general_selection の移植。上流 tests/parser/test_selector_generation.py の期待値を移植し、生成セレクタで再選択できることも確認。 |
| method | `SelectorsGeneration.generate_full_xpath_selector` | verified | rustscrapling_select::generate::generate_full_xpath_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | generate.rs は SelectorsGeneration._general_selection の移植。上流 tests/parser/test_selector_generation.py の期待値を移植し、生成セレクタで再選択できることも確認。 |
| method | `SelectorsGeneration.generate_xpath_selector` | verified | rustscrapling_select::generate::generate_xpath_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | generate.rs は SelectorsGeneration._general_selection の移植。上流 tests/parser/test_selector_generation.py の期待値を移植し、生成セレクタで再選択できることも確認。 |
| inherited_method | `Selector.generate_css_selector` | verified | rustscrapling_select::generate::generate_css_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | SelectorsGeneration から継承する4プロパティ。同じ生成関数とテストで確認。 |
| inherited_method | `Selector.generate_full_css_selector` | verified | rustscrapling_select::generate::generate_full_css_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | SelectorsGeneration から継承する4プロパティ。同じ生成関数とテストで確認。 |
| inherited_method | `Selector.generate_full_xpath_selector` | verified | rustscrapling_select::generate::generate_full_xpath_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | SelectorsGeneration から継承する4プロパティ。同じ生成関数とテストで確認。 |
| inherited_method | `Selector.generate_xpath_selector` | verified | rustscrapling_select::generate::generate_xpath_selector | `generate.rs::generation_cases_from_scrapling_tests`<br>`upstream_selector_parity.rs::generated_selectors_keep_id_shortcuts` | SelectorsGeneration から継承する4プロパティ。同じ生成関数とテストで確認。 |
