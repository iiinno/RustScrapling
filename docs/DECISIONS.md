# DECISIONS.md: 判断の記録

Plan.md の「判断済みの事項」は変えていない。ここには段階0の下調べ結果と、計画にない判断点への対処を記録する。

## D-001 crates.io への到達（2026-11-02、段階0）

- `https://index.crates.io/config.json` は 200。個別クレートのインデックス（`index.crates.io/se/rd/serde`）も 200。
- `https://static.crates.io/crates/serde/serde-1.0.219.crate` の実ファイル取得も 200（78,983 バイト、gzip として検証）。
- 先行実測の「crates.io から 403」は、`static.crates.io` ルートへの HEAD と `storage.googleapis.com` ルートへの HEAD に対する 403 であり、ルート一覧が禁止されているだけだった。実ファイルの取得は通る。
- `cargo add` / `cargo fetch` / `cargo build`（外部クレート取得を含む）が実際に通ることを段階0の試行クレート群で確認済み。cargo は使える。全体を止める理由はなかった。

## D-002 Rust ツールチェーン（2026-11-02、段階0）

- rustup（minimal profile）で stable を導入。`rustc 1.99.1 (58cf8f9c3 2026-10-13)`、`cargo 1.99.1`。
- ビルド設定は Plan 4章どおり: `CARGO_TARGET_DIR=/home/hatch/rustscrapling-target`、`TMPDIR=/home/hatch/tmp`、`CARGO_BUILD_JOBS=2`、root `Cargo.toml` に `[profile.dev] debug = "line-tables-only"` と `[profile.release] lto = true`。
- 再現用に `scripts/env.sh` へ同じ値を置いた。
- 空のワークスペース（Plan 8章の11クレート）で `cargo build` が通ることを確認（11クレート全てコンパイル、約1.3秒）。

## D-003 Chrome for Testing（2026-11-02、段階0）

- Stable 156.0.8078.80（linux64）を `/home/hatch/chrome-for-testing/chrome-linux64/chrome` に導入。不足共有ライブラリなし（ldd で not found 0件）。
- headless は `file://` ページの `--dump-dom` で動作確認。
- headed は `xvfb-run` 下で起動し、CDP の `/json/version` が `Chrome/156.0.8078.80` を返し、UA に Headless が付かないこと（`Chrome/156.0.0.0` 表記）で確認した。証跡は計測時の `/home/hatch/tmp/cdp-version.json`。
- 注意: Chrome は環境変数のプロキシを読まない。プロキシなしで外部サイトへ出すと `ERR_TUNNEL_CONNECTION_FAILED` になった。段階4では `--proxy-server` の明示指定と、認証付きプロキシへの対応（CDP の Fetch ドメインでの認証応答）を実装条件に加える。

## D-004 libxml2 のビルド組み込み（2026-11-02、段階0）

- システムに libxml2 の開発部品はない（pkg-config に libxml-2.0 なし、`/usr/include/libxml2` なし）。
- lxml 6.1.3 が同梱するのと同じ libxml2 2.14.6 を公式ソース（download.gnome.org）から静的ビルドし、`/home/hatch/libxml2` に導入した（`--enable-static --disable-shared --without-python --without-lzma --without-zlib --without-iconv --without-icu --without-threads`、make -j2）。
- Rust の `libxml` クレート 0.3.23 は、環境変数 `LIBXML2=/home/hatch/libxml2/lib/libxml2.a` を渡すと pkg-config と bindgen（libclang）を使わずに静的リンクできることを試行で確認した。生成バイナリの ldd に libxml2 の共有リンクは現れない。
- 試行では HTML パースと XPath（`//span[@class="price"]`、`//td[text()="Cell 1"]`）が正しく動作した。
- 決定: 互換モードの解析器と XPath はこの経路（libxml クレート＋静的 libxml2 2.14.6）を使う。本家 lxml と同じエンジン・同じ版数のため、互換モードの DOM と XPath の一致はエンジン差では崩れない。

## D-005 XPath 既存クレートの試行（2026-11-02、段階0）

本家の試験から抜いた代表5式（属性の数値比較、`number(translate(substring-after(...)))`、変数 `$cell_text`、`count(ancestor::*)`、不正な式 `4 ayo` のエラー）を、XML 文書に対して試した。

| クレート | 版 | 結果 | 問題 |
|---|---|---|---|
| sxd-xpath（sxd-document と併用） | 0.4.2 | 5式すべて期待どおり | 評価対象が sxd-document の文書型に固定され、結果のノードも同型。Plan 8章のアリーナ型 DOM ではそのまま使えない |
| xmloxide | 0.5.0 | 5式すべて期待どおり | 同上で、xmloxide 自身の `Document`/`NodeId` 木に固定される |
| libxml2 の XPath（libxml クレート経由） | libxml2 2.14.6 | 試行2式とも正解 | 互換モード専用（D-004）。既定モードのアリーナ DOM では使えない |

- 「本家の試験を全て通せる」ことは段階0では未確認である。5式の通過は必要条件であって十分条件ではない。
- 決定: Plan 5章の既定どおり、既定モードの XPath 1.0 はアリーナ型 DOM 上に独自実装する。互換モードは libxml2 の XPath を使う（D-004）。段階1で oracle の正解データ一式（本家の parser 試験由来の全 XPath 式）に対して sxd-xpath / xmloxide をアダプタ経由で再評価し、全件通過するものがあれば Plan 5章の但し書きどおり採用に切り替えてここに追記する。

## D-006 wreq の HTTP/3 対応（2026-11-02、段階0）

- wreq 0.16.3 のソースを確認した。`HttpVersionPref` は Http1 / Http2 / All のみで、QUIC の実装（quinn、h3）への依存はない。TLS 設定型に ALPN の `h3` 定数はあるが、HTTP/3 の接続経路は存在しない。よって wreq は HTTP/3 に対応していない。
- 対処（Plan 段階0の指定どおり補う案を書く）: 段階3で `--http3` 指定時のみ quinn + h3（h3-quinn）による取得経路を別実装し、失敗時は HTTP/2 へ落とす。本家の Fetcher の `http3` 引数自体は引数互換のため受け付ける。
- この環境は UDP が通らずプロキシ経由のみのため、実サイトでの HTTP/3 確認はできない（Plan 13章どおり）。単体試験はローカルの h3 サーバで段階3に行う。

## D-007 chromiumoxide と Runtime.enable（2026-11-02、段階0）

- chromiumoxide 0.9.1 のソースを確認した。`FrameManager::init_commands()` がページ初期化コマンド列に `Runtime.enable` を無条件で含み、`Page::enable_runtime` のドキュメントにも「Activated by default」とある。つまり標準の Page 経路では、Runtime.enable を送らずに要素を操作することはできない。
- 決定: `rustscrapling-browser` のステルス経路では chromiumoxide の Page / FrameManager 抽象を使わず、CDP のトランスポート（chromiumoxide_cdp の型と接続）を使って Target / Page / DOM ドメインを直接送る。Runtime は明示的な評価（`browser_evaluate` や `BrowserPage::evaluate`）でも有効化せず、`Runtime.evaluate` のコマンド応答だけを使う（下の追記）。これは patchright が Runtime.enable を避ける方針と揃う。通常（非ステルス）の DynamicFetcher 相当の経路では Page 抽象を使ってよい。
- 段階4の終わりに成功率で Plan 5.1 の代替案（patchright ドライバ子プロセス）へ切り替えるかどうかを判断し、ここに追記する。

### D-007追記: 明示evaluateでもRuntimeを有効化しない（2026-12-02、`agent/runtime-a2`）

- 問題: 旧実装は `BrowserPage::evaluate()` が `Runtime.enable` を先に送っていた。about:blank の時点で Runtime を有効化すると、V8 のconsole引数直列化が残り、rebrowser の `runtimeEnableLeak`（`nameGetterCount / rounds > 1.5` または `prepareStackTraceCount > 0`）が赤になる。
- 決定: `evaluate()` から `Runtime.enable` の送信を削除する。`Runtime.evaluate` の応答（`exceptionDetails` / `result.value`）だけを使い、Runtime のイベントは購読しないため、有効化で得るものが無い。`ready_state()`・`resolved_timezone()`・IndexedDB・isolated world の各経路はもともと enable 無しで動いていた。
- 帰結: `rustscrapling-browser` は全経路で `Runtime.enable` を送らない。mock CDP 試験（`tests/evaluate_runtime_mock.rs`）と実Chrome試験の `commands()` で「送らない」ことを拘束する。

## D-008 段階0の試行物の置き場所（2026-11-02）

- 試行プロジェクト（trial-libxml、trial-xpath-sxd、trial-xmloxide、trial-net）は再現可能性のためリポジトリ内の `docs/archive/stage0-trials/` に保存する。各プロジェクトは独立した `[workspace]` を持ち、本体のワークスペースには含めない。
- ビルド時の環境は `scripts/env.sh` を source すること。

## D-005 追記（2026-11-02、段階1の結果）

- 段階1で CSS・XPath の両方をアリーナ DOM 上に独自実装し、oracle の正解データ88件（CSS 59 + XPath 29、エラー症例含む）と互換モードで 100% 一致した。互換モードでも libxml2 の XPath は使っていない（使うのは libxml2 の HTML パーサだけ）。D-005 の「互換モードは libxml2 の XPath を使う」は実装結果に合わせて取り消す。
- sxd-xpath / xmloxide のアダプタ経由の再評価は、独自実装が先に全件通過したため実施しなかった。Plan 5章の但し書きは「独自実装の前に既存クレートを試す」ことが目的で、試行自体は段階0で完了している。

## D-009 trial-net の実行結果（2026-11-02、段階0の追補）

- chromiumoxide: Chrome for Testing 156 を起動し、CDP 経由でページのタイトルと DOM を取得できた（ローカルページ）。D-007 の方針（トランスポート層を直接使う）は実装可能と確認した。
- wreq: プロキシ経由で example.com への CONNECT と TLS ハンドシェイク開始までは進んだが、BoringSSL の証明書検証が CERTIFICATE_VERIFY_FAILED で失敗した。この環境の出口プロキシは中間者プロキシで、システムの CA バンドル（/etc/ssl/certs/ca-certificates.crt）にはその CA が入っているが、wreq の既定の検証ストアには入っていない。
- 対処: 段階3の HTTP クライアントは、起動時にシステム CA バンドルを読み込んで検証ストアへ追加する（環境変数で差し替え可能にする）。証明書検証の無効化は既定にしない。

## D-010 ブラウザ起動引数を本家と揃える／`--password-store=basic`（2026-11-03、後継セッション）

- 問題：Chrome155/156でlocalhost遷移が止まる事象は、テスト専用プロファイルに`--password-store=basic`を付けると解消していた（HANDOFF/旧RESULTS）。Plan B-14は「一般ユーザープロファイルへ自動適用しない」ことを求める。
- 調査：固定SHAの本家は`scrapling/engines/constants.py`の`DEFAULT_ARGS`に`--password-store=basic`を含め、`STEALTH_ARGS`（`--disable-blink-features=AutomationControlled`等54個）と共に**すべての起動**へ付与している。viewport/screenは1920×1080。
- 決定：RustScraplingが自ら起動するChromeには`UPSTREAM_LAUNCH_ARGS`（本家`DEFAULT_ARGS`+`STEALTH_ARGS`）を付ける。RustScraplingは常に一時プロファイル（起動ごとに新規作成・終了時削除）を使い、利用者の永続プロファイルを開かないため、basic password storeが既存の資格情報保存を弱めることはない。`cdp_url`で外部ブラウザに接続する場合は本家同様に起動設定を適用しない。headless時のUAは`HeadlessChrome`を`Chrome`に置換（本家は生成UA）。
- 互換影響：本家と同じフラグ構成になり、取得成功率比較（G-04）の前提が揃う。HTTPSエラー無視（本家`ignore_https_errors=True`）は未採用で、TLS検証は維持（差分としてCOMPATに記録、G-04で影響を測定してから再判断）。
- 戻し方：`rustscrapling-browser::UPSTREAM_LAUNCH_ARGS`の付与を外す。

## D-011 Playwrightの起動スイッチも本家同様に付与し、機能フラグを統合（2026-11-03、後継セッション）

- 問題：Chrome 156のheaded再利用試験で、遷移直後の`click`が**エラー無しで効かない**ラウンドが約1/150発生した（textboxは成功）。
- 調査：本家のブラウザプロセスはpatchright-core 1.64の`chromiumSwitches()`（`--disable-features=…,PaintHolding,…`、`--enable-features=CDPScreenshotNewSurface`、`--disable-field-trial-config`等）を**Scraplingの引数より前に**受け取る。PaintHolding（遷移直後に旧フレームを保持し入力を新ページへ届けない）はPlaywrightが自動操作の安定性のため無効化しているが、D-010の`UPSTREAM_LAUNCH_ARGS`はScrapling側の引数のみでこれを欠いていた。Playwrightは`chromiumSandbox`未指定時`--no-sandbox`も付ける。
- 決定：`upstream_launch_args(headless)`＝Playwright switches＋headless追加分＋`UPSTREAM_LAUNCH_ARGS`をMCPとCLI（fetch tier/shell）の自前起動に付与。Chromeは同名スイッチの最後の値のみ使うため、`--enable-features`/`--disable-features`/`--disable-blink-features`は起動時に和集合の1本へ統合（`merge_feature_switches`）。`--no-sandbox`は**付与しない**（サンドボックス維持、本家との差分）。
- 証拠：変更後、Chrome 155/156でheaded・headless各150ラウンド（計600）取りこぼし0件。153/155/156で実機E2Eマトリクス全PASS（`scripts/chrome_e2e_matrix.sh`）。
- 互換影響：本家の実プロセス引数に近づく。Chromeが重複スイッチをどう扱うかに依存せず、Playwright/Scrapling双方の機能指定が有効になる（本家は最後の`--disable-features`のみ有効になっている可能性がある＝差分として記録）。
- 戻し方：`rustscrapling_browser::upstream_launch_args`を`UPSTREAM_LAUNCH_ARGS`に戻し、`merge_feature_switches`呼び出しを外す。

## D-012 外部CDP接続はloopbackか明示allowlistのみ（2026-11-03、後継セッション）

- 問題：`cdp_url`（MCP `browser_open`/CLI `--cdp-url`/shell）は任意のホストへのDevTools接続を受け付けていた。Plan 7.1は「CDPの外部接続は許可されたendpointのみ」を要求する。MCPではAIエージェントが取得本文に誘導されて接続先を選ぶ可能性がある。
- 決定：`BrowserClient::connect`で`ws`/`wss`のみ、URL内資格情報・空白/制御文字を拒否。ホストがloopback（127/8、::1、localhost）でなければ`RUSTSCRAPLING_CDP_ALLOWED_HOSTS`（カンマ区切り、完全一致）に含まれる必要がある。拒否は`invalid_argument`系typed error。
- 互換影響：本家は任意の`cdp_url`を受け付ける。リモートブラウザを使う利用者は環境変数で明示許可する（COMPATに記録）。
- 戻し方：`check_cdp_endpoint`呼び出しを外す。

## D-013 `main_content_only`で`hidden`属性の要素も除去（2026-11-03、後継セッション）

- 問題：G-07評価（`fixtures/extraction`、`bench/eval_extraction.py`）で、本家`Convertor._sanitize_for_ai`は`aria-hidden`・CSS非表示・`<template>`・hidden `<slot>`は除くが、HTML`hidden`属性の一般要素（`<p hidden>`）を残すため、**非表示のプロンプト注入文がAI向け本文に混入**することを確認（全8ページ）。Rust移植も本家どおり混入していた。
- 決定：`main_content_only=True`のときに限り、`hidden`属性（`until-found`を含む）を持つ要素を除去する。全文モード（`main_content_only=False`）は本家どおり。Plan 7.1/E-03（非表示要素・隠し指示の除外）を優先した安全側の差分。
- 証拠：本家Convertorオラクル240/240は一致のまま（fixtureの`hidden`は`slot`のみ）。G-07評価でRust移植の混入0・保持率100%・全ページ文字数≤本家。
- 互換影響：`hidden`属性付き要素を含むページで、MCPの`main_content_only`出力が本家より短くなる（COMPATに記録）。
- 戻し方：`compat.rs::hidden_or_noise`の`hidden_attribute`条件を外す。

## D-014 外部公開MCP HTTPでは内部宛先とper-callブラウザ起動指定を拒否（2026-11-03、後継セッション）

- 問題：本家`scrapling mcp --http --host 0.0.0.0`は認証済みクライアントに任意URL取得（ローカル/社内ネットワーク、クラウドmetadata 169.254.169.254を含む）と、per-callの`executable_path`/`cdp_url`を許す。Plan 7.1は外部公開MCP/APIでの明示allowlistとloopback/private-range制御を要求する。
- 決定：`--http`かつ非loopbackの`--host`では既定で`NetworkPolicy{block_private}`を有効化。取得URLのホストが内部アドレス（`is_internal_address`、名前解決後）なら`blocked_by_policy`。`--allow-internal-host H`（複数可）で個別許可、`--allow-private-network`で無効化。HTTPのリダイレクトは`follow_redirects=true`でも全hopを検査（safe）。per-callの`cdp_url`と`executable_path`は拒否し、サーバ既定（`--executable-path`）のブラウザのみ使う。stdio・loopback bind・CLIは従来どおり無制限。
- 証拠：`mcp/tests/network_policy.rs`（127.0.0.1/localhost/::1/169.254.169.254/10.0.0.1拒否、許可ホストのみ通過、許可ホストから別内部名へのリダイレクト拒否、既定ポリシーは不変）。
- 既知の限界：ブラウザ取得は初回URLのみ検査（サブリソース・JS遷移は未検査）、DNS再解決TOCTOUは未対策（THREAT_MODELに記載）。
- 戻し方：CLIの`policy`を`NetworkPolicy::default()`にする。

## D-015 要素クリックの配送確認と再試行（2026-11-03、後継セッション）

- 問題：CI（GitHub runner、非root・サンドボックス有効・Xvfb）でheadedセッション再利用試験がChrome 155/156とも**round 1で決定的に失敗**（遷移直後の要素clickがエラー無しで無効）。ローカルでは非rootユーザーでMesaシェーダキャッシュ（`~/.cache/mesa_shader_cache`）を消すと3/3で再現＝コールドな合成処理で、遷移直後に送った座標入力がページへ届かず破棄される。D-011（PaintHolding無効化）だけでは不十分だった。
- 決定：セレクタ指定のclickでは、クリック前に要素の所属ドキュメントのwindowへ信頼済み`pointerdown`/`mousedown`の計数リスナー（utility world）を付け、クリック後に0件ならダブルrAFでフレームを待って再試行（最大4回、Waiterの残り時間内）。何もページに届いていないため再試行で二重適用は起きない。読み出し不能（遷移で文脈消滅）は配送済みとみなす。4回とも未配送なら`click ... was not delivered`のtyped error（無言の成功にしない）。座標指定clickはiframe上で誤判定し得るため対象外。
- 証拠：コールド条件の非root headedで修正前3/3失敗→修正後3/3成功（各10ラウンド）。全workspace 166 PASS、Chrome 156マトリクス全PASS（headed/headless再利用、extract fetch含む）。
- 戻し方：`BrowserAction::Click`のセレクタ分岐を`element_pointer`＋`mouse_click`へ戻す。

## D-016 依存の脆弱性対応とchronoの保守終了通知（2026-11-28）

- 問題：CI `supply-chain` が4件の脆弱性（cookie RUSTSEC-2026-0594、libsqlite3-sys RUSTSEC-2026-0459、rmcp RUSTSEC-2026-0462、url RUSTSEC-2026-0592）と chrono の保守終了通知（RUSTSEC-2026-0543）で失敗。
- 決定：脆弱性4件は修正版へ更新する（rusqliteを0.43へ上げてlibsqlite3-sys ≥0.39を得る、他はsemver互換の`cargo update`）。chronoの通知は脆弱性ではないため `--ignore RUSTSEC-2026-0543` で一時的に除外し、`jiff` か `time` への置き換えを別作業で行う。
- 手順：このPCではcargoを実行しないため、`lock/**` ブランチと `.github/workflows/lock-update.yml` でCIにCargo.lockを更新させる。
- 戻し方：ci.ymlの `--ignore` を外す。
- 追記（2026-11-28、`agent/spider3`）：**解消済み**。chronoへの依存を両クレートから外した。MCPの`created_at`はRFC 3339（マイクロ秒・`+00:00`）を標準ライブラリで組み立て、Spiderの`Retry-After`は `Cargo.lock` に既にあった `httpdate` を直接依存にしてRFC 7231の3形式を解析する。外部クレートは追加していない（`httpdate`・`rustscrapling-extract` は既存クレートの直接依存化のみ）。`Cargo.lock` から `chrono`・`iana-time-zone`・`iana-time-zone-haiku`・`windows-core`・`windows-implement`・`windows-interface` のブロックを削除し、CI `supply-chain` は `cargo audit --deny warnings`（`--ignore` 無し）で緑。時刻換算は `crates/rustscrapling-mcp/src/backend.rs` の `timestamp_tests`、HTTP-dateは `retry_after_seconds_and_http_date_are_bounded` で確認する。

## D-017 `timezone_id`は適用結果を読み戻して確認する（2026-11-28、agent/session）

- 問題：ブラウザ層の既定はObscura v0.2.7。`obscura-cdp`の`emulation`ドメインは`setTimezoneOverride`を`Ok({})`で返して何もしないため、`timezone_id`指定が成功したように見えていた（同じく`setFocusEmulationEnabled`もno-op）。
- 決定：`PageSettings::apply_settings`は`Emulation.setTimezoneOverride`の後に`Runtime.evaluate`で`Intl.DateTimeFormat().resolvedOptions().timeZone`を読み、要求値と一致しなければ別のtimezoneでプローブして、上書き自体が効くかを確かめる。効かない場合は`BrowserError::Protocol`（MCPでは`browser_protocol`）で失敗させる。Chromeが`Etc/UTC`を`UTC`に正規化する差は薄い別名比較で吸収する。JSシムで`Intl`/`Date`を差し替える案は、IANA全ゾーンの履歴とDSTを自前で持つ必要があり、誤った時刻を返す危険の方が大きいので採らない。
- 互換影響：Obscuraで`timezone_id`を渡すと、以前は無言で無視されたが今後はtyped error。Chromeでは従来どおり適用される。`Runtime.enable`は送らない。
- 証拠：`crates/rustscrapling-browser/tests/upstream_session_parity.rs`（Obscura/Chromeで読み戻し、Obscuraのtyped error）、`crates/rustscrapling-mcp/tests/upstream_session_parity.rs`（`browser_open`の`browser_protocol`）。
- 戻し方：`verify_timezone`呼び出しと`resolved_timezone`を外す。

## D-018 実在ページでのG-07評価と、chrome判定・一覧ページ選択の修正（2026-11-28、`agent/extract`）

- 問題：G-07は自作8ページでしか測っておらず、実在ページでの本文欠落を検出できなかった。ライセンスを確認した45ページ（Wikipedia/ポータル・Python/Rustドキュメント・MDN・RFC・PyPI・政府サイト等）で本家`main_content_only`と比較したところ、Rust独自抽出は次の4種で95%を下回った。
  1. リンク主体で段落のない一覧・ポータル（docs.python.orgのlibrary索引0.009、国土交通省・気象庁・kernel.orgのトップ）は、最良スコアの散文ブロックがfooterやサイドバー1項目になり、ページのほぼ全体を捨てていた。
  2. `usgs.gov`は可視データを`class="field--label--hidden"`で包んでおり、class/idを単語分割して`hidden`を部分一致させていたため本文を丸ごと除去していた。
  3. `kernel.org`のトップは公開表を`<aside><article>`に入れており、`aside`を一律に除外していたため本文を落としていた。
  4. `Portal:Current_events`やPyPIのメタ情報は、評価側の参照本文がサイドバーをchromeとして除いておらず、抽出器が正しく落とした語を欠落として数えていた。
- 決定：
  1. `best_content_node`に一覧・ポータル判定を追加する。`<body>`の可視文字のうちリンク文字が40%以上、かつ35字以上の段落が8個未満なら記事ブロックを持たないページとみなし、本文の50%以上を持つ最大の`<main>`（なければ`<body>`）を採用する。最良ブロックがその領域の85%以上を占める場合と、最良ブロック自身が`<article>`/`<main>`の場合は従来どおり。
  2. site chromeの名前判定を2段階にする。`sidebar`・`navigation`・`comment`・`toc`などの語はid/class名の部分一致、`hidden`・`related`はclass名の完全一致のみ。
  3. `<aside>`は`<article>`または`<main>`を内包する場合だけ本文として残す。プロンプト注入対策（Plan 7.1）のため、折り畳まれた`<details>`の除外は維持する。
  4. 実在ページ評価の評価対象語は、ページ種別プロファイルの本文要素からlandmark・不可視要素・script/style/template・`CHROME_WORDS`名・折り畳まれた`<details>`を除いた内容語とする。本家とRustの出力に依存しない。隠しテキスト混入は6語shingleの再利用で判定し、同じshingleが読者可視の全テキストにも現れる場合は違反にしない（インライン設定やJSON-LDが可視の語を再掲するため）。
  5. G-07の文字数条件は独自抽出（`md --format text`）に適用する。Convertor移植は評価対象語の保持とD-013（`hidden`属性）だけをゲートし、文字数は報告に留める。
- 証跡：`bench/results/extraction_g07_real.json`（45ページ、違反0、`rust-extract` 最小保持率0.9617・平均0.9985・45/45で文字数≤本家、隠しテキスト混入0）、`fixtures/extraction/real/`（`sources.json`・`SOURCES.md`・`MANIFEST.json`・`pages/`）、`.github/workflows/g07-extraction.yml`（CI実行`46165135978`）。自作注釈8ページは保持率100%・混入0・全ページ≤本家のまま。
- 既知の限界（別作業）：
  - `crates/rustscrapling-dom`のlibxml互換パーサは、MDNの`<?>`（HTML5では空のbogus comment）を本文テキスト`>`として取り込む。このためConvertor移植はMDN 4ページで本家より6字長い。
  - `<html>`のclassがchrome語を含むページ（mdBookの`sidebar-visible`、MediaWikiの`...-sidebar`）では`has_excluded_ancestor`が全候補を除外し`<body>`フォールバックになる。保持率は高いが抽出範囲はページ全体になる。
  - 外部CSSで隠した要素は判定できない（名前・属性・インラインstyleで分かる範囲のみ）。
- 戻し方：`best_content_node`の一覧判定ブロック、`sanitize::chrome_names`、`aside`の条件を削除し、`bench/eval_extraction.py`の`--real`を外す。

## D-020 スクリーンショットが返らない停止の原因（合成フラグと要素撮影の本家一致）（2026-11-28）

- 問題：CIの実Chromeジョブ（「Real Chrome E2E / localhost only」「Chrome for Testing 155/156 matrix」）で `browser_screenshot` が断続的に失敗した。要素指定では `CDP operation timed out: Timeout 30000ms exceeded; capturing element screenshot`、`ref` 無しのページ撮影でも `Timeout 30000ms exceeded.`（`runtime.rs` の `browser_get_and_session_if_chrome_is_available`）。再現率は同一テストの連続12ラウンドで2〜3回（約25%）。
- 調査（一時計測。失敗時のみ動くプローブで、タイムアウト値もテストも変えていない）：
  - 停止したセッションでも `Target.getTargets`（ブラウザプロセス）と `Page.getLayoutMetrics`（レンダラ主スレッド）は即答する。`visibilityState=visible`、`hasFocus=true`、`requestAnimationFrame` も返る。
  - それでも `Page.captureScreenshot` は応答しない。clip無し、`captureBeyondViewport: false`、遷移後の about:blank、`Emulation.clearDeviceMetricsOverride`、`Browser.setWindowBounds` での1920x1080リサイズ、`dontSetVisibleSize`、強制再描画、`Page.bringToFront` のどれでも回復しない。
  - `Page.startScreencast` を3秒動かしても `Page.screencastFrame` が1枚も来ず、同一ブラウザに作った新規タブも撮影できない。
  - つまりページ・CDP・エミュレーションではなく、ブラウザの表示合成がフレームを1枚も提示していない。`Page.captureScreenshot` は提示済みの面をコピーするため、応答が永久に来ない。Chromium側の既知不具合と同類（crbug 578475983 / microsoft/playwright#43685：保留中のスナップショットがウィジェット破棄時に失敗しない、microsoft/playwright#44327：面がまだ無い間にコピー要求が捨てられる）。
  - 起動引数を与えるMCPセッションだけが失敗し、素の `LaunchOptions`（追加引数なし）で起動する `rustscrapling-browser` の実Chrome試験は同じランナーで一度も失敗していない。
- 決定：
  1. `UPSTREAM_LAUNCH_ARGS` から `--run-all-compositor-stages-before-draw` を外す（D-010/D-011の引数一致からの意図的な逸脱）。このフラグは合成の全段階が揃うまで描画を保留するため、負荷の高いランナーで1段階が完了しないとフレームが永遠に提示されない。外した状態で12ラウンド連続とChrome 155/156マトリクスが全緑、戻すと12ラウンド中2〜3回失敗する。
  2. 要素撮影を本家Playwrightの `screenshotElement` / `takeScreenshot` に合わせる。要素の矩形を外側へ整数丸め（`enclosingIntRect`）し、`window.innerWidth`/`innerHeight` に収まる場合は `captureBeyondViewport: false` で撮る（本家は収まる場合にのみfalseを送る）。撮影前に `document.fonts.ready` を待つ。
- 証拠：run 46159613858（フラグ有り、commit 64d1a00）は12ラウンド中3回失敗、診断は `pre_capture=since_frame=8ms ... capture_beyond_off=stalled(10001ms)`、`after_screencast=no_frame fresh_tab=error(Page.captureScreenshot)`。run 46161978634（フラグ有り、commit f7c0b1d）は2/12失敗。run 46162846543（フラグ無し、commit 3e1181c）は「Real Chrome E2E」12ラウンド全緑・「Chrome for Testing 155/156」全緑。最終コミットでの3回連続の実行IDは report.md に記録する。
- 戻し方：`UPSTREAM_LAUNCH_ARGS` に `--run-all-compositor-stages-before-draw` を戻し、`element_screenshot` の整数丸め・`box_exceeds_viewport`・`wait_for_fonts` を削除する。ただし戻すと約25%の確率で撮影が返らなくなる。
## D-019 クロールの`visited`は完了時だけ更新し、実行中はチェックポイントで保持する（2026-11-28、spider担当）

- 問題：強制停止（`CrawlControl::request_pause`の2回目）の時点で dispatch 済み・未完了のリクエストは、`visited` に入れたままフロンティアのキューからは外れていた。チェックポイントの `queue` にはスケジューラの実行中エントリが残るが、再開時に `visited` の指紋と一致するため dispatch で弾かれ、その要求は二度と取得されなかった（本家は再取得する＝at-least-once）。`visited` が「処理済み」と「処理中」を兼ねていたことが原因。
- 決定：
  1. `visited` は**完了したリクエストだけ**を持つ。dispatch 時に `inflight` 集合へ入れ、成功・失敗・ブロック・robots拒否のいずれかで完了した時点で `visited` へ移す。`max_pages` の予算は `visited + inflight + queue` で数える。
  2. 停止時のチェックポイントは従来どおり `Scheduler::snapshot()`（pending + inflight）を保存する。したがって中断されたリクエストは次回の実行で再取得される。プライマリキーでの重複排除は失われない（`dont_filter` の再試行は従来どおり）。
  3. 停止時は `pause_requested` で必ずチェックポイントを書き、`crawldir` がある実行だけ `paused=true` を返す（本家と同じ）。pending が空で inflight だけが残る強制停止でも同じ扱いにする。`CrawlSummary::remaining` は `pending + inflight` を数える。
  4. チェックポイントの同一性形式を `fingerprint_format: "request-v1"` として明示する。マーカーの無いファイルは旧形式（URL 単体の blake3）として読み、`visited_hashes` の各値を「リクエスト指紋」と「URL ハッシュ」の両方の解釈で照合する（マーカー導入前のビルドが書いたファイルも同じ扱いで重複排除が効く）。旧値を `legacy_visited_hashes` へ移して以後の保存でも保持する。未知のマーカーは型付きエラーで拒否し、推測で読み替えない。
  5. 壊れた・悪意あるチェックポイントは `CheckpointError`（`Unsafe` / `Corrupt` / `UnsupportedFormat` / `Foreign` / `InvalidEntry`）で拒否する。ファイルサイズ上限 64 MiB、visited ハッシュの形式、キュー長（`max_pages` の4倍まで）、各エントリの URL と深さを検証し、不正なら停止する（無言で新規クロールを始めない）。
- 証拠：`crates/rustscrapling-spider/tests/upstream_spider_parity.rs::forced_stop_keeps_inflight_requests_for_the_next_run`（localhost サーバで応答を遅らせ、途中で強制停止→再開。修正前のCI実行で赤、修正後で緑）、`legacy_checkpoint_hashes_still_deduplicate_after_resume`、`corrupt_checkpoints_fail_with_explicit_messages`、既存の`paused_crawl_saves_a_checkpoint_and_resumes`・`forced_stop_ends_the_crawl_immediately`・`checkpoint_is_private_and_never_reads_a_state_symlink`・`resume_rejects_mismatched_spec_and_recovers_backup`。
- 互換影響：一時停止・強制停止からの再開は at-least-once になる（本家と同じ）。中断された POST なども再送され得るため、副作用のあるエンドポイントでは利用者側の冪等性が必要。旧形式のチェックポイントはそのまま再開でき、訪問済み URL の重複排除も維持される。マーカー無しで書かれた現行形式のファイルも両解釈で照合するため取りこぼさない。
- 戻し方：`crawl_run` の `inflight` を廃して dispatch 時に `visited` へ挿入し、`migrate` と `CheckpointError` を `restore` の文字列エラーへ戻す。
## D-022 `SessionManager`をRustの型として持たせ、`DOMStorage`が無いエンジンでは`Runtime.evaluate`で状態を入出力する（2026-11-28、`agent/session2`）

- 問題：
  1. 本家の`SessionManager`（登録順・既定セッション・`lazy`・`start`/`close`・`sid`省略時の既定解決）に相当する型がRustになく、MCPバックエンドの`HashMap`が唯一のセッション表だった。そのため`SessionManager.*`の多くが「対応クラスが無い」という理由でpartialに留まっていた。`HashMap`は登録順も失い、`list_sessions`は`created_at`で並べ替えて本家と順序が変わり得た。
  2. `browser_save_state`/`browser_load_state`は`Storage.getStorageKeyForFrame`と`DOMStorage.*`に依存しており、既定ブラウザのObscura v0.2.7はどちらも実装していない（storage keyは`{}`、`DOMStorage`は未知ドメイン）。状態保存が常に`browser_protocol`で失敗していた。
- 決定：
  1. `crates/rustscrapling-mcp/src/session_manager.rs`に`SessionManager<S>`を公開型として実装し、`RuntimeBackend`のセッション表をこれに置き換える（表の二重実装は作らない）。登録順は`Vec<(String, S)>`で保持し、`AddOptions{default, lazy}`、`default_session_id()`、`resolve(Option<&str>)`、`start()`、`drain()`、`contains`/`len`を本家と同じ意味で提供する。エラーメッセージ（`Session 'x' already registered`／`Session 'x' not found. Available: ...`／`No sessions registered`）も本家に合わせる。MCPツール側の文言は本家MCPサーバの`_get_session`に合わせて`list_sessions`を案内する。
  2. セッション生成時に起動するRustの構造は変えない。`start()`は`_started`の冪等性と`lazy`の除外だけを再現し、実際に起こすセッションが無いことを戻り値（`started`は常に空、`deferred`がlazy ID）で示す。
  3. `browser_save_state`/`browser_load_state`は、CDPのstorage系が「使えない」と分かる失敗（`missing storage key for main frame`または`DOMStorage`を含む`BrowserError::Protocol`）に限り、`Runtime.evaluate`へ自動で切り替える。Cookieは`Storage.getCookies`/`Storage.setCookies`をそのまま使い、localStorageだけをJSで読み書きする。応答の`local_storage_via`が`cdp`か`runtime_evaluate`かを示すので、成功したふりにはならない。
  4. 代替経路でも`Runtime.enable`は送らない（D-007）。JSは`BrowserPage::evaluate_expression`（utility world）で実行する。状態ファイルは本体と同じ規則（4 MiB上限・通常ファイルのみ・シンボリックリンクを辿らない・IndexedDBを拒否・Unixは0600・`create_new`で既存ファイルを上書きしない）で入出力する。ブラウザ層の`read_state_file`/`write_state_file`は非公開なので、この範囲だけMCP側に同等実装を持つ（公開APIにするのが本筋。残課題）。
  5. `browser_network_requests`の履歴上限を本家（1000件・合計20MiB）に合わせる。1ナビゲーション内の取得上限（128件・本文64KiB）とURL伏字は`rustscrapling-browser`側の設計で、この作業の対象外。
- 互換影響：
  - `list_sessions`の並びが`created_at`順から登録順に変わる（本家と同じ）。
  - `SessionManager.add`の既定セッションは最初の登録。MCPツールの`session_id`必須は変えない。
  - Obscuraで`browser_save_state`/`browser_load_state`が成功するようになる。IndexedDBは引き続き非対応（保存しない・読み込みは型付きエラー）。
  - 監査上限（1000件/20MiB）を上げたぶん、長時間セッションのメモリ上限が増える。
- 証拠：`crates/rustscrapling-mcp/tests/upstream_session_manager.rs`（レジストリ意味論、`close_all_sessions`、Chromeの`DOMStorage`経路）、`crates/rustscrapling-mcp/tests/obscura_cdp_e2e.rs::state_roundtrips_through_runtime_evaluate`（Obscuraの代替経路とorigin拒否）、`crates/rustscrapling-mcp/src/session_manager.rs`の単体テスト。
- 戻し方：`SessionManager`の利用を`HashMap`へ戻し、`browser_state`モジュールと呼び出し2箇所（`storage_domain_unavailable`の分岐）を削除する。
## D-023 HTTP/MCPの内部宛先検査を接続時点まで固定し、秘匿情報と悪意ある応答を回帰テストで拘束（2026-11-29、`agent/security`）

- 問題：
  1. D-014の内部宛先拒否は「名前解決→判定」のあと、HTTPスタックが同じ名前をもう一度解決して接続していた。DNS再解決TOCTOU（DNS rebinding）で、公開として検査した名前が内部アドレスへ接続されうる。リダイレクト先も同じ穴を持ち、HTTP/3の自前実装はさらに別に名前解決していた。
  2. 秘匿情報の出力面が未検証だった。とくに`list_sessions`はCDPセッションの`settings`に`cdp_url`（queryにトークンを持ちうる）を載せて返しており、本家`_session_settings`（CDPセッションは`{}`を返す）と差異があった。エラー・応答にプロキシ資格情報、`Authorization`、`Cookie`、URL userinfo、トークン風queryが出ないこともテストで固定されていなかった。
  3. 巨大ヘッダ・無制限リダイレクト・圧縮爆弾（gzip/brotli/zstd）・不正chunked・遅延応答が、メモリと時間の上限内で型付きエラーになることを確かめていなかった。
- 決定：
  1. `HttpOptions`に`block_internal_destinations`・`allowed_internal_hosts`・`destination_resolver`を追加する。`HttpClient`は宛先を**1回だけ**解決して判定し、通ったアドレスを`guard::DestinationPins`へ固定する。クライアントの全接続は`wreq::dns::Resolve`実装としてこの固定表を参照するので、接続時の再解決は起きない（検査したアドレス＝接続するアドレス）。検査範囲は初回要求（`block_internal_destinations`時）と全リダイレクトhop（`safe_redirects`または同フラグ時）。HTTP/3も固定済みアドレスへ接続する。許可ホスト（`allowed_internal_hosts`）も解決と固定は行い、内部判定だけ免除する（許可ホストが別の内部アドレスへrebindする経路も塞ぐ）。
  2. MCPは`RuntimeBackend::guard_options`で`NetworkPolicy`を`HttpOptions`へ渡す。既存の事前検査はメッセージとhintのために残すが、権威ある判定は接続時点の固定表を持つHTTP層。
  3. CDPセッションの`settings`は本家どおり空を返す（`browser_session_settings`）。プロキシ資格情報・`Authorization`・`Cookie`・URL userinfo・トークン風queryはエラー・ログ・セッション設定に出さない。
- 互換影響：`safe_redirects`の意味は不変（内部アドレスへのリダイレクトを拒否）。`block_private`時に明示許可ホスト（`--allow-internal-host`）自身へのリダイレクトは許可される（同一ホストの遷移は明示許可の範囲）。`follow_redirects=true`でも`block_internal_destinations`時はクライアントがhopを自前で検査する。成功応答の`url`は本家どおり要求URLを返す（呼び出し元自身の入力であり、エラー・履歴・セッション設定には出さない）。
- 証拠（テストID）：`crates/rustscrapling-http/tests/dns_rebinding.rs::checked_addresses_are_the_dialled_addresses`、`::a_public_answer_is_pinned_and_never_replaced_by_the_rebound_one`、`::internal_answers_are_refused_before_any_connection`、`::redirects_to_rebound_names_are_refused_before_connecting`、`::clients_without_the_policy_do_not_pin_or_check`、`crates/rustscrapling-http/tests/secret_redaction.rs`、`crates/rustscrapling-http/tests/hostile_inputs.rs`、`crates/rustscrapling-mcp/tests/security_redaction.rs`、`crates/rustscrapling-mcp/src/backend.rs::destination_policy_tests`。
- 戻し方：`HttpClient`の`pins`と`.dns_resolver(pins)`登録、`check_hop`呼び出し、`quic::fetch`の`pinned`引数を外し、`browser_session_settings`のCDP分岐を削除する。

## D-024 外部公開MCPでは proxy 指定を拒否し、宛先範囲・hop解決・pin毒化・時間上限を締める（2026-11-29、`agent/security2`）

- 問題：D-014/D-023 の内部宛先保証に、レビューで次の穴が見つかった。
  1. **proxy引数による迂回（high）**：`block_private=true` でも per-call `proxy`（`make_request`/`session_make_request`）、セッション作成時 `proxy`（`open_request_session`）、ブラウザ `proxy`（文字列・辞書）は検査外だった。要求URLが公開でもプロキシホスト（例 `http://10.0.0.1:3128`）へTCP接続でき、内部にフォワードプロキシがあれば内部HTTP全体へ到達できる。`HttpClient`側も `block_internal_destinations` とproxyの併用を拒否していなかった。
  2. **プロキシ経由の宛先解決（medium）**：`http`/`https`/`socks5h` は宛先レグの名前解決がプロキシ側で行われ、固定表（pin）を通らない。1の迂回と組み合わさるとDNS再解決の窓も残る。
  3. **宛先範囲の抜け（low）**：IPv6の `::/96`（IPv4互換）、`64:ff9b::/96`（NAT64）、`2002::/16`（6to4）、`2001:db8::/32`、`fec0::/10` と、IPv4の `198.18.0.0/15`（ベンチマーク）が内部判定から漏れていた（既存テストは198.18.0.1を「公開」として使っていた）。
  4. **リダイレクトhopの二重解決（low）**：walkerの `check_hop(&next, true)` のあと `request_hop` が同じホストを再解決し、「1回だけ解決」の不変条件が崩れていた（安全性は保たれるが遅延2倍・文書と不一致）。
  5. **pin毒化時の失敗開放（low）**：`DestinationPins` の `RwLock` 毒化を黙って無視し、pin書込/読出しに失敗すると未検査のシステム再解決へ劣化した。
  6. **時間上限の不在（low）**：外部公開時の `timeout: null` は1hopあたり86,400秒で、全hopを歩くと実質無制限だった。
  7. **allowlist照合の不一致（low）**：backendの事前検査だけ `eq_ignore_ascii_case` で、HTTP層の `normalize_host`（括弧・末尾ドット・小文字）と規則が違った。
  8. **HTTP/3のIPv6リテラル（機能）**：`quic.rs` が `url.host_str()` の括弧付きホストをそのまま `lookup_host` とQUICのserver nameへ渡し、`https://[::1]/` が失敗した。
- 決定：
  1. **proxyはポリシー有効時すべて拒否する（案(a)）**。`block_private=true` では per-call・セッション・ブラウザ（文字列/辞書）の `proxy` を `blocked_by_policy` で拒否する。HTTP層でも `block_internal_destinations` と `proxy`/`proxies`/`proxy_rotator` の併用を `invalid_request` で拒否し、層をまたいで同じ判断にする。プロキシを使えるのはポリシー無効時（stdio、loopback HTTP、`--allow-private-network`）だけで、そこではD-014の保証対象外。**proxyホストを解決して固定する案(b)は採らない**：プロキシは宛先を自分で解決するため、固定しても宛先レグの保証にならず、「検査したアドレス＝接続するアドレス」というD-023の不変条件をプロキシ経由でしか満たせないため。
  2. 1により、`http`/`https`/`socks5h` のプロキシ側解決は外部公開構成では到達不能になる。プロキシを使う構成（ポリシー無効）ではプロキシ側解決が残ることをTHREAT_MODELの残余リスクに明記する。socks5（ローカル解決）でもポリシー有効時は拒否する（プロキシ自体が内部ホストへ接続できるため）。
  3. `is_internal_address` に上記の範囲を追加する。`::/96` は全範囲を拒否し、NAT64と6to4は埋め込みIPv4を再帰判定する。`198.18.0.0/15` はIPv4側で拒否し、公開アドレスを使っていた既存テストは `93.184.216.34` に直す。
  4. リダイレクトwalkerが「検査済み」フラグを `request_hop` へ渡し、hopあたりの解決を1回にする（初回=1回、各hop=1回）。検査とpinは従来どおり接続前。
  5. pinの毒化は `PoisonError::into_inner` で回復する。書き込みは単一の `insert`、値は `Arc<Vec<SocketAddr>>` なので回復しても不整合にならない。**スキップ（未検査再解決）はしない**。
  6. 外部公開時のサーバ側上限を `CallLimits`（`max_timeout`=120秒、`max_duration`=300秒）として持つ。`timeout: null`（86,400秒）を含む要求値はhop単位で `max_timeout` に丸め、呼び出し全体（再試行・全hop）を `max_duration` で打ち切り、型付き `timeout` を返す。既定（非公開）は本家どおり。
  7. backendのallowlist照合も `rustscrapling_http::normalize_host`（公開APIにした）を通す。
  8. `quic.rs` は `request_host` で `normalize_host` を通し、括弧を外したホストを `lookup_host` とserver name（IP SANはIPとして検証）に渡す。
- 互換影響：
  - `block_private=true` で `proxy` を渡すと `blocked_by_policy` になる（以前はプロキシへ接続を試みた）。`--allow-private-network` で従来どおり使える。
  - `is_internal_address` が増えた範囲を拒否するため、`safe_redirects`（アップストリーム既定の `safe` を含む）や外部公開時に、198.18.0.0/15・IPv4互換/NAT64/6to4・サイトローカル・ドキュメンテーションIPv6の宛先が拒否される。公開IPの通常利用には影響しない。
  - 外部公開時の `timeout` は120秒、呼び出し全体は300秒が上限。非公開時は本家の `null`＝86,400秒のまま。
  - `https://[IPv6]/` のHTTP/3が成功するようになる（従来は型付きエラーまたはfallback）。
- 証拠（テストID）：
  - proxy拒否：`crates/rustscrapling-mcp/tests/network_policy.rs::exposed_servers_refuse_caller_supplied_proxies`、`crates/rustscrapling-http/tests/dns_rebinding.rs::the_policy_refuses_clients_with_a_proxy`
  - 宛先範囲：`crates/rustscrapling-http/tests/internal_addresses.rs::ipv4_internal_ranges_are_refused`、`::ipv6_internal_ranges_are_refused`
  - hop解決1回：`crates/rustscrapling-http/tests/dns_rebinding.rs::each_redirect_hop_is_resolved_exactly_once`
  - pin毒化：`crates/rustscrapling-http/src/guard.rs::tests::a_poisoned_pin_table_still_pins_and_resolves`、`::host_normalization_strips_brackets_dots_and_case`
  - 時間上限：`crates/rustscrapling-mcp/tests/network_policy.rs::exposed_servers_bound_the_hop_and_whole_call_time`、`crates/rustscrapling-mcp/src/backend.rs::destination_policy_tests::exposed_calls_have_server_side_time_limits`
  - allowlist正規化：`crates/rustscrapling-mcp/src/backend.rs::destination_policy_tests::the_allowlist_uses_the_shared_host_normalization`
  - HTTP/3 IPv6：`crates/rustscrapling-http/src/quic.rs::tests::ipv6_brackets_are_stripped_for_dialling_and_the_server_name`、`crates/rustscrapling-http/tests/http3_local.rs::http3_reaches_an_ipv6_literal_destination`
- 戻し方：`check_proxy_allowed`／`proxy_blocked` と呼び出し3箇所、`HttpClient::new` のproxy併用拒否、`CallLimits` と `hop_timeout`・全体budget、`request_hop` の `destination_checked` 引数、`PoisonError::into_inner` の回復、`is_internal_address` の追加範囲、`backend::check_destination` の `normalize_host`、`quic::request_host` をそれぞれ外す。

## D-021 G-04ブラウザ取得: チャレンジ誤判定・load待ち・status欠落の修正（2026-11-29、`agent/g04-browser`）

- 問題：2026-11-28のCI計測（統合SHA `0942bf8`、141件）で、静的取得は本家と同数だったが、browser経路はRust **110/124**。14件の差は、(a) Cloudflare配下の通常ページを誤ってチャレンジ扱い（9件）、(b) `Page.loadEventFired`待ちのtimeout（asahi.com）、(c) status 0で本文だけ返る（theverge.com、github.com）、(d) load後のJS描画前の本文読み（crates.io、quotes.toscrape.com/scroll）、(e) DOM差し替え中のnodeId無効（ocw.mit.edu）に分かれた。
- 調査と決定：
  1. **チャレンジ判定**：本家`StealthySessionMixin._detect_cloudflare`は`cType: 'non-interactive'|'managed'|'interactive'`と`script[src*="challenges.cloudflare.com/turnstile/v"]`だけを見て、ページ本文を拒否しない。Cloudflare配下の通常ページはBot Fight Modeの`/cdn-cgi/challenge-platform/scripts/jsd/main.js`を注入するため、URLだけを印にすると誤判定する。Rustの`detect_block`は「可視文字500字以上のページはチャレンジにしない」を先に判定し、interstitial固有の`cType`・`_cf_chl_opt`・`<title>Just a moment...`・`checking your browser before accessing`と、403 + `Server: cloudflare`だけを残した。短い本物のチャレンジは従来どおり型付きエラー。
  2. **埋め込みTurnstile**：本家の`_challenge_cleared`は`embedded`を解決済みと定義する。Rustの`solve_cloudflare`も、フォーム内ウィジェットのiframeを最大5秒待って1回押し、再試行せず返す。通常ページの埋め込みウィジェットを「未解決チャレンジ」にしない。
  3. **load待ち**：`Page.loadEventFired`はframe/loader identityを持たず、新しいタブのabout:blankやサブフレームのloadで早期復帰し得る。`Page.navigate`が返すloaderIdでメインフレームのcommitを照合し、`Page.lifecycleEvent`のmain-frame `load`を優先した。lifecycleを出さないCDPサーバはbare loadで完了し、initだけ出すサーバは300msの猶予後に完了する。load後は50ms静穏（最大500ms）待ってXHR後の描画を読む。load timeoutはcommit後なら同一タブで1回だけ再遷移する（本家`retries=3`の範囲内、停止は`Page.stopLoading`、待ち1秒）。
  4. **status欠落**：MCPの`browser_fetch`は`take_network()`が返す128件のリングからDocumentを探す。広告の多いページでは遷移のDocument応答がリングから退去し、status 0になった。`take_network()`は別保持の`documents`をリングの先頭に合流し、同じrequestIdのリング側を捨てる。`Page.navigate`の応答待ち中もselectでイベントを消費し、broadcastバッファを8192へ広げ、未使用の`Network.dataReceived`/`*ExtraInfo`/WebSocketフレームはtransportで破棄する。Document以外のtypeで届いた最上位応答は、進行中の遷移URLと一致すればDocumentとしてstatusを保持する。
  5. **nodeId競合**：`DOM.getDocument`と`DOM.getOuterHTML`の間に文書が差し替わると`Could not find node with given id`になる。このエラーだけ、新しいrootで最大2回再試行する。
  6. **Obscura計測**：`bench/compare_corpus.py`に`--mode browser-obscura`を追加。`obscura serve --stealth`を起こし、MCP executorへ`cdp_url`で接続して`browser_open`/`browser_fetch`/`close_session`を**応答ごとに待って**実行する。最初は3要求を一括でパイプしたためrmcpが並行処理し、fetchがopenより先に走って`session_not_found`になった。Chrome版と同じ`extract fetch`相当のConvertorテキストを使う。
- 互換影響：本文のあるCloudflareページは403/429でも本文とstatusを返す（本家と同じ）。短いチャレンジ画面は型付き`blocked`のまま。load後に最大500msの待ちが増える。埋め込みTurnstileは失敗にしない。MCPの`browser_network_requests`はDocumentを先頭に含む。
- 証拠：`16cd942`・G-04 run [46190858132](https://github.com/iiinno/RustScrapling/actions/runs/46190858132)。static **118/117**（8カテゴリすべて≥）、browser Chrome **123/123**（governmentのみ22/23）、browser Obscura 118/121。生データ`bench/results/g04_16cd942.json`。回帰テストは`crates/rustscrapling-browser/tests/navigation_events.rs`（about:blankのstale load、dataReceivedバースト、Documentリング退去、Document以外のtype、nodeId差し替え）、`cloudflare.rs`・`lib.rs`・`rustscrapling-fetch`のチャレンジ判定テスト。
- 残る差と原因：
  - nih.gov（Chrome government）：本家32.6秒で成功、Rustは1回目30秒+再遷移30秒の計61秒で`Page.loadEventFired` timeout。直前計測`ff731cf`では23/23で通っており、低速ページの再試行/cache差。加えてtransportの`send`が固定20秒で、呼び出し元の30秒navigation timeoutより先に`Page.navigate`を打ち切る（Obscuraのnih.govで20.15秒として観測）。次の修正はnavigation timeoutをtransportのコマンドtimeoutへ渡すこと。
  - apnews.com/biorxiv.org（Chrome/HTTP）：Cloudflareの403/429。RustのChromeはPatchright相当のJSパッチを持たず、HTTPクライアントのfingerprintも本家curl_cffiと完全一致しない。実ページを返す場合もあり、G-04の同一条件では再現するfingerprint差。
  - Obscura：w3.org/datatrackerのCloudflare 403、scrapingcourseのJS描画差、`Page.navigate`固定20秒timeout、webscraperでのloadイベント不発。Obscura v0.2.7のCDP/エンジン側の制約で、Chrome経路のG-04判定とは分けて記録する。
  - `allowed_for_testing=false`の59件は所有者判断のため除外（`--include-restricted`は未実行）。
- 戻し方：`detect_block`の可視文字判定と`solve_cloudflare`のembedded分岐、`navigate_once`のloader照合・retry・settle・navigate中のイベント消費、`take_network`のdocuments合流、`source_with_shadow`のnodeId再試行、`bench/compare_corpus.py`の`browser-obscura`、`g04-corpus.yml`のObscuraモードをそれぞれ外す。

## D-027 ブラウザの全通信を検査付きloopbackプロキシ経由にし、宛先を1回解決して固定する（2026-11-30、`agent/browser-security`）

- 問題：D-014/D-023/D-024 の内部宛先保証が、ブラウザ経路だけ未達だった。`block_private=true` でもブラウザツールは**初回URLを1回だけ・固定なしで**検査するだけで、(a) バックエンドの検査とブラウザの名前解決の間のDNSリバインディング窓、(b) ブラウザが自分で追うリダイレクト、ページ内の`<img>`/`<iframe>`/`fetch()`/`location=` が内部アドレスへ向かう経路、の2つが残っていた（セキュリティレビュー指摘3）。
- 方式の比較（Obscura v0.2.7 と Chrome の両方で効くこと）：
  1. **CDP `Fetch.enable`/`requestPaused`（案A）は採らない**。Obscura v0.2.7 は `crates/obscura-cdp/src/domains/fetch.rs` に `enable`/`continueRequest`/`fulfillRequest`/`failRequest` を持つが、Obscuraの傍受対象は**Document遷移とJSの`fetch()`/XHRだけ**で（`Page::enable_interception`のdocコメントと`intercept_navigation`）、`<img>`・`<script>`・`<link>`・iframeのサブリソースは`Page`のトランスポートが直接取得する。Chromeではクロスオリジンiframeが別セッション（OOPIF）になるため`Target.setAutoAttach`とセッション毎の`Fetch.enable`が要る。どちらも「ブラウザが自分で解決する」ことに変わりはなく、`Fetch.requestPaused`は接続前なので(a)の窓も閉じない。
  2. **`--host-resolver-rules`（案B）は採らない**。マッピングを起動時に固定する必要があり、任意の遷移先には使えない。Chrome専用でObscuraには無い。
  3. **検査付きローカルプロキシ（案C）を採用**。ブラウザの唯一の外向き経路を `127.0.0.1` のプロキシにすると、要求は必ず `CONNECT host:port` か absolute-form のリクエスト行として届く。ここで**名前を1回だけ解決して内部判定し、通ったアドレスへdialする**ので、ブラウザの名前解決は宛先に使われない（D-023の不変条件をブラウザに適用）。リダイレクトもサブリソースもiframeもJSのfetchも`location=`も、ブラウザのネットワークスタックを通る限り同じ検査を受ける。Obscuraの`--proxy`（wreq/reqwestの`Proxy::all`）とChromeの`--proxy-server`の両方で成立し、依存クレートも増えない。
- 決定：
  1. `crates/rustscrapling-browser/src/net_guard.rs` に `NetGuard`（resolver・アドレス判定・許可ホスト・拒否ホストの記録）と `RunningNetGuard`（`127.0.0.1:0` のプロキシ）を置く。判定は `DestinationResolver` と `AddressPolicy` の2つの注入点に分け、**内部判定はMCP側で `rustscrapling_http::is_internal_address` を渡す**（`InternalAddressPolicy`）。HTTP層とブラウザで判定規則が1つになり、browserクレートはhttpクレートに依存しない（`Cargo.lock` を変えない）。
  2. `LaunchOptions`/`ObscuraOptions` に `net_guard` を追加し、起動時だけ適用する。Chromeは `--proxy-server=127.0.0.1:P`・`--proxy-bypass-list=<-loopback>`（Chromeの暗黙のloopbackバイパスを外す）・`--disable-quic`・`--dns-prefetch-disable`・`--webrtc-ip-handling-policy=disable_non_proxied_udp --force-webrtc-ip-handling-policy` を付ける。Obscuraは `serve --proxy http://127.0.0.1:P` とし、プロキシ自体がloopbackなので `--allow-private-network` を強制する（Obscura自身のSSRFガードは、プロキシを経由する構成では「プロキシへ接続できること」と「内部宛先を拒否すること」を区別できないため、権威はプロキシ側に置く）。`connect()`（外部CDPへの接続）は起動後にegressを差し替えられないのでガードを持てない。
  3. ガードと利用者指定proxyは併用できない（proxyが宛先を自分で解決するため。D-024と同じ理由）。起動時に型付きエラーで拒否する。
  4. MCPは `block_private=true` のときだけガードを付ける（`RuntimeBackend::browser_net_guard`）。`allow_internal_hosts` はガードの許可ホストへそのまま渡し、許可ホストも解決して固定する（分類だけ免除）。`cdp_url` はD-014で既に拒否しているが、`browser_client` でも `blocked_by_policy` を返して二重にする。
  5. ガードが拒否した宛先は**ホスト名だけ**を記録し、`browser_open`/`browser_fetch`/`browser_fetch_once`/`browser_evaluate`/`browser_actions` の後に `blocked_by_policy` として返す（URL・path・query・資格情報は出さない）。fail-closed：ページが内部アドレスへ触れようとした時点で呼び出しを失敗させる。
  6. 外部公開MCPが**Obscuraを使うことはできない**。MCPはObscuraを起動せず（`launch_obscura` の呼び出し元はCLI等）、`cdp_url` はD-014で拒否されるため、外部公開時のブラウザはサーバが起動するChromeだけになる。Obscura側のガードはブラウザ層の保証として実装・試験し、Obscuraを起動する埋め込み利用者（CLIの`--obscura-path`はポリシー無効時のみ）が明示的に使える。
- 互換影響：
  - `block_private=true` のブラウザ取得は、ページ内のサブリソースが内部アドレスへ向かうと `blocked_by_policy` で失敗する（従来は無言で取得を試みた）。許可ホスト（`--allow-internal-host`）は従来どおり到達できる。
  - ポリシー有効時のブラウザはloopbackプロキシを1ホップ挟むため、初回接続の遅延がわずかに増える。ポリシー無効時（stdio・loopback bind・CLI）は起動引数も挙動も変わらない。
  - `connect()` したブラウザにはガードを付けられない（外部公開では`cdp_url`自体が拒否される）。
- 証拠（テストID）：
  - プロキシ単体（ブラウザ不要、全ジョブ）：`browser/tests/net_guard_proxy.rs::connect_tunnels_only_to_checked_addresses`、`::absolute_form_requests_are_checked_and_forwarded_in_origin_form`、`::a_rebinding_name_is_resolved_once_and_the_checked_answer_is_dialled`、`::internal_answers_are_refused_before_any_connection`、`::malformed_and_unsupported_requests_are_refused_without_dialling`、`::dropping_the_handle_stops_the_listener`
  - ブラウザE2E（Obscura：CI `linux`、Chrome：Chrome系ジョブの`--ignored`）：`browser/tests/net_guard_browser_e2e.rs::obscura_sends_every_request_through_the_guard`、`::chrome_sends_every_request_through_the_guard`（リダイレクト・`<img>`・`fetch()`・`<iframe>`・`location=`・DNSリバインディングの6ケースで内部側の受信0件、ガードが要求を観測したことも確認。ガード無しの対照実験で内部側に到達することを先に確かめる）
  - MCP配線：`mcp/src/backend.rs::destination_policy_tests::the_browser_guard_classifies_with_the_http_rule`、`::refused_browser_destinations_are_a_policy_error`、`::exposed_servers_refuse_an_unattachable_browser_endpoint`
- セキュリティレビュー（`_workspace/agent-kit/reports/browser-security/review.md`）への対応：
  1. **medium（資源の枯渇）**：ガードは悪意あるページと同じ資源を共有するので、自前の上限を持つ。同時接続は定数 `MAX_CONCURRENT_CONNECTIONS=256` で、超過分はrelayタスクも上流ソケットも作らず `503 Service Unavailable` で型付きに拒否する（許可は `tokio::sync::Semaphore` のpermitで、接続が閉じると戻る）。relayは無通信 `RELAY_IDLE_TIMEOUT=120秒` と全体 `RELAY_MAX_LIFETIME=15分` で閉じ、双方向のうち片方が終わっても `shutdown` で半閉じし、残りの方向は動いている限り流す（TLSトンネルのclose_notifyを切らない）。dialは `DIAL_BUDGET=30秒` を全アドレスの合計予算にし、残り時間で次のアドレスを試すので、権威DNSが多数のアドレスを返しても `answers × CONNECT_TIMEOUT` にはならない。既定値は定数で、テストと埋め込み向けに `RelayLimits` で短くできる（`NetGuard::with_relay_limits`）。
  2. **low（拒否記録の打ち切り）**：`MAX_BLOCKED_HOSTS=32` に達したら記録を止めるのをやめ、**最新32件を残す**スライディング窓にした。33件目以降の拒否ホストがあっても呼び出し側の記録が空にならないので、「拒否されたのに成功の空ページ」になる経路が消える。
  3. **low（self-dial）**：`start` が自分のlistenerアドレスを覚え、`check` は宛先がそれと一致したら（許可ホストでも）拒否する。記録はしない（同じホスト名が別ポートのfixtureでも使われるため、記録すると正常な呼び出しがポリシーエラーになる）。
  4. **low（無認証のloopbackプロキシ）**：接続元uidが自プロセスと一致することを要求し、違えば403で切る。LinuxのTCPソケットは`SO_PEERCRED`を実装しておらず全ゼロの`ucred`が返る（ローカルで確認）ので、acceptした相手のローカルアドレス（`127.0.0.1:<ephemeral>`）を`/proc/net/tcp`で引き、その行の`uid`列（ソケットを作った権限）と自uidを比べる。loopbackは同一ホストの全ユーザーで共有されるため、これが「他ユーザー」に対する実際の境界になる（クライアント側ソケットの所有uidは偽装できない）。加えて `NetGuard::with_proxy_token` で起動ごとの32バイト乱数（`/dev/urandom`）を要求でき、`Proxy-Authorization` が一致しない接続は `407 Proxy Authentication Required` + `Proxy-Authenticate: Basic` で、宛先解決もdialもせずに拒否する（比較は定数時間、`endpoint()` が資格情報つきURLを返す）。ただし**同梱の2つの起動経路はどちらもこのトークンを送れない**ため、実際の境界は所有者照合のほうになる：(1) Chromeの `--proxy-server` は資格情報を運べない。(2) Obscura v0.2.7 の stealth ビルドは、`--proxy`/`OBSCURA_PROXY` に資格情報つきURLを渡しても素のhttp要求に `Proxy-Authorization` を付けず、CI（run 46210478439）ではガードが407を返してページ本文が「proxy credential required」になった。ソース上は `wreq::Proxy::all` がuserinfoをBasic認証に変換する実装なので、資格情報を送れるクライアント（埋め込み利用者）にはトークン機能を提供し、テストで担保する。
  5. **low（`extra_args` による上書き）**：ガード使用時、`--proxy-server`・`--proxy-bypass-list`・`--proxy-pac-url`・`--no-proxy-server`・`--proxy-auto-detect`・`--enable-quic` を `extra_args` に含めると `InvalidArgument` で拒否する。加えてガードのフラグは `extra_args` の**後**に並べ、Chromeが同じスイッチの最後の1つを採る性質でも上書きされないようにした。WebRTC系（`block_webrtc` が本家互換で渡す）は拒否しない：ガード自身が最後に同じ値を置くので弱い値では勝てない。
  6. **low（テストの空白）**：ブラウザE2Eに `https://`（`CONNECT`）と `ws://`/`wss://` のケースを追加した。拒否される `https`/`wss` はTLSハンドシェイクの前に `CONNECT` として届くので、内部listenerの**生のTCP受信数**が0であることが「ブラウザがTLSで直結しなかった」証拠になり、信頼された証明書も `--ignore-certificate-errors` も要らない。分類テストは、`policy` が `rustscrapling_http::is_internal_address` を呼ぶ設計（単一規則）を残したまま、IPv4/IPv6の範囲ごとの期待値を独立に表で持ち、網羅は `http/tests/internal_addresses.rs` に委ねることを明記した。
  - レビュー対応の証拠：`browser/tests/net_guard_proxy.rs::connections_beyond_the_ceiling_are_refused_and_released`、`::a_silent_tunnel_is_closed_by_the_idle_budget`、`::a_busy_tunnel_survives_the_idle_budget`、`::the_dial_budget_bounds_a_long_answer_list`、`::the_guard_never_dials_its_own_listener`、`::the_newest_refusals_survive_a_flood_of_names`、`::a_token_guard_requires_its_own_credential`、`::a_guarded_launch_refuses_switches_that_would_disable_the_guard`、`browser/src/net_guard.rs::tests::peer_credentials_report_the_running_user`、`browser/tests/net_guard_browser_e2e.rs::chrome_sends_every_request_through_the_guard`（`https_img`・`https_fetch`・`ws`・`wss` を含む）、`::obscura_sends_every_request_through_the_guard`（トークン認証つきの既定経路）、`mcp/src/backend.rs::destination_policy_tests::the_browser_guard_classifies_with_the_http_rule`。
- 戻し方：`LaunchOptions`/`ObscuraOptions`の`net_guard`、`BrowserClient`の`net_guard`フィールドと`start_net_guard`、`net_guard.rs`、`RuntimeBackend::browser_net_guard`/`check_browser_guard`/`InternalAddressPolicy` と呼び出し5箇所を外す。レビュー対応分は、`net_guard.rs` の上限定数・`Semaphore`・`RelayLimits`・`record_blocked` の窓・self-dial判定・`GuardToken`/`authorized`・`peer_is_same_user`、`lib.rs` の `GUARD_OVERRIDING_SWITCHES`/`guard_overriding_switch` とフラグ順、E2Eの追加ケースを外す。
## D-025 G-05の遅さはトランスポートではなくクロールの待ち合わせ: 要求単位の計測、パイプライン化、robots.txtの先読み、accept-encodingの修正（2026-11-29、`agent/perf`）

- 問題：
  1. G-05（同一150URL・並列8の完了時間が本家以下）が実ネットワークでFAILだった（Rust p50 34.494s／本家30.980s）。localhostではRustが6.5倍速いため、原因をプロセス外（DNS・接続・TLS・HTTP/2/3）と推定していたが、**計測点が無く**、どの段階が遅いのか確かめていなかった。推定のまま並列数や取得条件をいじると、G-05の比較条件そのものを変えてしまう。
  2. `crawl`は「バッチ（`concurrency`件）を組み立て、全件終わるまで次を出さない」構造で、1件の遅い要求が他のスロットを止めていた。この待ち合わせは同時実行数を実質的に下げるが、ログにも統計にも出なかった。
  3. robots.txtを取得ループの中でホストごとに逐次`await`しており、robots遵守時に115ホスト分の往復が直列に乗っていた（Rust +57.7s／本家 +35.2s）。
  4. `www.w3.org`の2件だけRustが403（本家200）になり、原因（ヘッダ・指紋・HTTP版）が未特定だった。
- 決定：
  1. `crates/rustscrapling-http`に**既定無効**の要求トレースを入れる（`RUSTSCRAPLING_HTTP_TRACE=<path>`）。要求ごとにDNS解決時間（固定表ヒットか再解決か）、TTFB、本文時間、合計、接続が新規か再利用か（局所ソケットアドレスの一致）、プロトコル（h1/h2/h3）、試行回数、バイト数をNDJSONで書く。`RUSTSCRAPLING_HTTP_TRACE_PROBE=1`は同一オリジンへの**別接続**でTCP接続とTLSハンドシェイクを測る（診断専用で、その実行の時間はgate判定に使わない）。`RUSTSCRAPLING_HTTP_TRACE_HEADERS=1`は呼び出し元が明示したヘッダだけを足す。URLは資格情報・クエリ・フラグメントを落とし、`authorization`・`cookie`・`proxy-authorization`・`set-cookie`・`x-api-key`は書かない。トレースは`Option<Tracer>`で、無効時は要求経路に分岐が1つ増えるだけ。
  2. `bench/compare_real_crawl.py`はRustのトレースと本家`FetcherSession`の要求ごと実時間を同じ範囲（接続・TLS・リダイレクト・再試行・本文全体）で対応づけ、`per_request`節（分布・URL別対比・status差と双方の拒否本文）に残す。CIはプローブ実行、送信ヘッダのlocalhost echo、`tls.peet.ws`のTLS/HTTP2指紋、`www.w3.org`のプロファイル別statusも採取する。
  3. 計測結果（commit `6568554`、run `46196150522`）: 要求ごとtotal p50 106.1ms／平均316.4ms（本家122.2ms／597.6ms）で**Rustが速い**。新規接続TTFB p50 112.6msに対し再利用27.8ms、DNS p50 1.4ms、TCP/TLSプローブp50 10.8/12.2ms。同じ150URLの要求時間合計/8は5.93s、バッチごとの最大値の和は31.0s、実測32.4〜34.7s。→ 原因は**バッチ待ち合わせ**と判定。
  4. `crawl`をパイプライン化する（1件終わるたびに枠を埋め直す）。同時実行数・URL・per-host間隔・失敗の扱いは変えない。進行中要求は`scheduler`のスナップショットが既に保持しているので、チェックポイントの意味論（D-019）はそのまま。ソフトなpauseは「新規配信を止めて進行中を排出してから停止」、force_stopは即時停止（`summary.paused`は従来どおりcrawldirがあるときtrue）。
  5. robots.txtは待ち行列にあるホスト分を先に**並列で**取得し、ホスト単位でキャッシュする（`concurrency`で上限）。後から見つかったホストは従来どおり遅延取得。方針を確立できないとき拒否する規則は変えない。
  6. `accept-encoding`をエミュレートしたブラウザ本来の値にする。wreqの伸張レイヤーが`zstd,gzip,deflate,br`を送っており、実際のChrome/Firefoxの`gzip, deflate, br, zstd`と違っていた。原因はwreq-utilのプロファイル表の値が`emulation-compression`feature配下にあり、この作業ツリーで無効だったこと。featureを有効にして直す（追加クレートなし、`Cargo.lock`不変）。
  7. `www.w3.org`の403は**直さない**（原因は特定して記録する）。403の本文はCloudflareの`Just a moment...`（マネージドチャレンジ）で、`chrome_147/142/131`は全て403、`firefox_135`は2件とも200。`tls.peet.ws`のja4はRustのchrome/firefoxが同一の`t13d1516h2_8daaf6152771_d8a2da3f94cd`（暗号16個）、本家curl_cffiのChromeは`t13d1517h2_...cb7bf5808d99`（17個）で、HTTP/2指紋は3者同一。wreq 0.16.3のプロファイルがChromeのClientHello（暗号集合・signature_algorithms）を再現できていないことが原因で、正しい値をこのリポジトリから推測して`TlsOptions`へ固定すると、現在通っているサイトを壊す危険の方が大きい。依存側のプロファイル更新待ちとして残す。
- 互換影響：
  - `crawl`の結果順は「バッチ単位の完了順」から「1件ごとの完了順」になる（従来も同時実行数>1では順序保証なし）。`max_pages`の数え方、重複判定、robots判定、チェックポイント形式は不変。
  - トレースは既定無効。有効時も出力は診断ファイルのみで、APIの意味は変えない。`HttpClient::trace_summary()`／`tracing()`を公開APIに追加した。
  - `accept-encoding`がブラウザ相当の値に変わる（サーバから見た圧縮の交渉結果は同じ）。
  - robots遵守時の取得数が増える可能性がある（先読みでホストごとの方針が早く確定する）。方針が取れないとき拒否する規則は不変。
- 証拠（テストID・計測）：
  - 計測: `bench/results/g05_real_99b71f1.json`（gate）、`_no_pacing`・`_upstream_1attempt`・`_robots_on`・`_probe`、run `46203171916`。`docs/RESULTS.md`の「2026-11-29 G-05 再計測」。
  - パイプライン: `crates/rustscrapling-spider/tests/upstream_spider_parity.rs::forced_stop_keeps_inflight_requests_for_the_next_run`、`crates/rustscrapling-spider/src/lib.rs::tests::per_host_delay_applies_to_fetch_starts_not_batch_construction`。
  - robots先読み: `crates/rustscrapling-spider/src/lib.rs::tests::robots_txt_is_prefetched_once_per_host_and_concurrently`、`::robots_request_rate_is_enforced_without_other_delay`、`::per_host_delay_survives_slow_batch_preparation`、`::robots_rules_cover_query_parameters`。
  - トレース: `crates/rustscrapling-http/src/metrics.rs::tests::a_request_record_reports_dns_reuse_and_protocol`、`::sanitized_urls_never_carry_credentials_or_queries`、`::an_unused_tracer_has_no_summary`、`::percentiles_use_nearest_rank`。
- 戻し方：`crawl_run`のループをバッチ待ち合わせへ戻し、`robot_cache`の先読みブロックを削り、`wreq-util`の`emulation-compression`featureを外し、`crates/rustscrapling-http/src/metrics.rs`と`HttpClient`の`trace`フィールド・`trace_summary`・`tracing`、`DestinationPins::set_tracer`、`quic::fetch`の`trace`引数を削除する。
## D-026 既定ブラウザObscuraの取得: navigateの予算・load待ち・Chromeへの自動フォールバック（2026-11-29、`agent/obscura-gap`）

- 問題：`16cd942`のG-04で、既定ブラウザObscuraは118/121（本家121）。負けは6件で、(a) w3.org・w3.org/TR/html52・datatracker.ietf.orgのCloudflare 403、(b) nih.govの`Page.navigate`が20.15秒でtransport timeout、(c) webscraper.ioの`Page.loadEventFired`不発、(d) scrapingcourseのJS描画不足（138字 vs 447字）だった。transportの`send`は固定20秒で、呼び出し元の30秒navigation timeoutより先に切れていた。
- 調査（Obscura v0.2.7のソースとCI診断。診断は`bench/diagnose_browser.py --trace`でメソッド名・id・経過msだけを出す）：
  1. Obscuraの`Page.navigate`は**同期的**で、`navigate_with_wait`が文書を解決してから応答し、その後にframeNavigated/lifecycle/loadをまとめてemitする。nih.govの初回は30,005msで応答し、こちらの30秒deadlineと競合していた（同じ実行の直前試行は665ms）。
  2. datatrackerのCloudflareチャレンジ文書では、`Page.frameNavigated`が**別のloaderId**（about:blank側）を載せ、`Page.lifecycleEvent`（init/commit/DOMContentLoaded/load）は`Page.navigate`が返したloaderIdを載せる。frameNavigatedだけをcommitとみなしていたため、loadイベントが全部届いていてもcommitせず、60秒の再遷移まで進んで失敗していた。webscraperの`loadEventFired`不発も同じ型（commit未成立）。
  3. w3.org/datatrackerの403はCloudflareがObscuraのHTTPスタック（reqwest/rustls）に返すもので、UA・`sec-ch-ua`・`sec-fetch-*`はChrome相当になっている。TLS/HTTP2のfingerprint差で、Rust側のヘッダ調整では解消しない。Chrome（Patchright相当のJSパッチあり）は同じURLを200で取得できる。
  4. scrapingcourseの138字はObscuraのJS実行結果で、Chrome（447字）との差はエンジン側。
- 決定：
  1. **navigateの予算**：`Page.navigate`だけ`send_with_timeout`で「呼び出し元のnavigation timeout + 5秒」をtransportへ渡す（`navigation_command_budget`）。外側のdeadlineは従来どおり呼び出し元の予算で、延ばさない。固定20秒より長い予算を設定した場合だけ待てるようになる。
  2. **load待ち**：main frame + `Page.navigate`のloaderIdが一致するlifecycle `commit`/`DOMContentLoaded`もcommitとして扱う（`frameNavigated`のloaderIdが食い違うサーバのため）。さらにcommit後750ms以内にmain frameの`load`が来ない場合、`Runtime.evaluate`で`document.readyState`を400ms間隔で読み、`complete`（または`interactive`が2回連続）で完了とする。`Runtime.enable`は送らない（D-007）。deadlineは延ばさず、`loading`のままなら従来どおりtimeout。
  3. **Chromeへの自動フォールバック**：`rustscrapling-fetch`に`BrowserLadder`（`with_fallback(primary, primary_name, secondary, secondary_name)`）を追加。primaryが(1)チャレンジ/403/429、(2)可視文字200字未満の本文、(3)timeout・browser・transport・起動失敗、のいずれかならsecondaryを1回だけ試す。secondaryの結果は「使えるページ」か「本文が増えた」ときだけ採用し、`FetchResponse::protocol`へ`fallback=chrome; reason=blocked; status=403`の形で記録する（`fallback_note()`で読み戻せる）。応答型`FetchResponse`は他のcrateがリテラルで構築しているためフィールドを増やさない。Chromeが無い配置では従来どおりprimaryの型付きエラーのまま。
  4. **計測**：`bench/compare_corpus.py --mode browser-obscura`は同じ判断をMCP経由のChrome再取得として実行し、`fallback`（切替回数）と`obscura_only_success`（Obscura単独の成功数）を別集計する。Obscuraの成功にフォールバックを混ぜない。`bench/diagnose_browser.py --trace`はCDPのメソッド名・id・経過msとreadyState/本文長を出力し、本文・ヘッダ・Cookieは出さない。
- 互換影響：ブラウザ取得は、`load`が750ms来ないページで`Runtime.evaluate`が数回増える（Runtime.enableは送らない）。transportの待ち上限が「navigation timeout+5秒」になるが、外側deadlineで切る点は変わらない。`protocol`に`fallback=…`が付く応答があり、CLIのreceiptでは`http_version`欄に現れる。フォールバックの判断は本文の可視文字数（抽出器とは別の簡易カウント）で、200字未満を「薄い」とする従来のHTTP tierと同じ基準。
- 証拠：`e7fd628`・G-04 run [46206597121](https://github.com/iiinno/RustScrapling/actions/runs/46206597121)（同一SHAの再実行は[46201545021](https://github.com/iiinno/RustScrapling/actions/runs/46201545021)）。static **117/117**、browser Chrome **122/119**、browser Obscura **125/120**（Obscura単独120・fallback 17件中5件が回復、8カテゴリすべて本家以上）。生データ`bench/results/g04_e7fd628.json`（`fallbacks`に17件の一次記録、`replicates`に再実行）。回帰テストは`crates/rustscrapling-browser/tests/navigation_ready_state.rs`（commit lifecycleのloader不一致、load不発からのreadyState完了、loadingのままのtimeout）、`crates/rustscrapling-browser/tests/navigation_timeout.rs`、`crates/rustscrapling-fetch/src/lib.rs`の`BrowserLadder`単体（blocked/thin/timeout/両方失敗/挑戦ページを成功にしない）、`src/lib.rs::tests::the_navigation_command_budget_follows_the_caller_and_beats_the_old_default`。
- 残る差：
  - apnews.com（Obscura/Chromeともblocked、本家は200）。Chrome経路でもPatchrightのJSパッチ相当が無いためで、G-04の判定では本家とのfingerprint差として残る。
  - gnu.orgのbash manualは両エンジン60秒timeout、reuters 401、ncbi PMC 203、dblp 202、gutenberg 503、nowsecure/scrapingcourse系のbot検証、npmjs/stackoverflowのCloudflareは、ObscuraでもChromeでも同じ結果（サイト側の制限）。
  - staticは`flask.palletsprojects.com`がRust HTTPクライアントに429を返す回があり（本家curl_cffiは200）、同一SHAでも116/117と117/117の幅がある。HTTP fingerprintの差で、今回の対象外。
  - `allowed_for_testing=false`の59件は所有者判断のため除外（`--include-restricted`は未実行）。
- 戻し方：`raw_within`と`navigation_command_budget`の利用、`navigate_once`のlifecycle commitとreadyStateポーリング、`BrowserLadder`と`fallback_note`、`bench/compare_corpus.py`のfallback分岐と`--chrome`、`bench/diagnose_browser.py --trace`、`g04-corpus.yml`のObscura診断ステップをそれぞれ外す。

## G-11残余の承認とG-01対象外判断、G-12実機テスト承認（所有者委任、2026-11-30）

所有者から本スレッドで「判断はあなたが行き、目標を達成してください」と委任されたため、以下を判断・記録する。対象SHA `5891eff`、CI run `46213789735`。

1. **G-11残余3項目は承認（解消不要と判断）**。3項目とも`docs/THREAT_MODEL.md`に範囲明記済み（該当行: 87・91・94〜96）。
   - ヒューリスティック秘匿の限界: 機械的に伏せられる範囲（URL query・既知キー名）の回帰テストは揃っており、アプリ固有の秘密を完全に伏せることはいかなる実装でも不可能。記載範囲を受け入れる。
   - 運用者が環境変数で設定したproxy利用時のプロキシ側解決: 運用者設定のproxyは呼び出し元の入力ではなく信頼境界であり、固定表（pin）の保証はproxyの接続先までで十分。
   - TLSトンネル内の同一オリジン通信: `CONNECT`時点でオリジン検査は完了しており、同一接続先内で何を取得するかはブラウザとサーバの責務（D-027の設計どおり）。
2. **G-01のunsupportedのうち次は対象外（Plan 1.2準拠）と判断**。
   - `TextHandler.format`/`format_map`: Pythonのformat-specミニ言語の完全再実装はスクレイピングライブラリの守備範囲を超える。型付き`TextError::Unsupported`が成功を装わない規約に合う。Plan 1.2の「対象外はDECISIONSに明記」に従う。
   - `StealthyFetcher.__init__`/`configure`/`display_config`: 上流の`__init__`は非推奨no-op、`configure`/`display_config`はPythonクラス変数の実行時書き換え。Rustは呼び出しごとの引数で同等の意味を提供し、Pythonクラス構文そのものはPlan 1.2の対象外。
   - `scrapling.integrations.scrapy.scrapling_response`: Plan 1.2が`integrations/scrapy.py`のScrapy接続を明示的に対象外としている。
3. **G-12のignored 8件（実Chrome opt-in）は承認**。同一SHA `5891eff`のCIで、Rust/Ubuntuジョブでignoredになる実Chromeテストは「Real Chrome E2E / localhost only」ジョブ（6テスト ok）と「Chrome for Testing 155/156 matrix」ジョブ（`browser-ignored` passed=6、`mcp-session-reuse-headless/headed`、`cli-shell-fetch`、`cli-extract-fetch`、CfT 155と156の両方）で実行・合格している（run `46213789735`）。単体ジョブでの意図的skipはこの実行経路をもって承認する。
4. **残るunsupported 5件の扱い**。`Selector.prettify`・`Response.prettify`・`Selector.save`は実装可能なので担当を割り当てた。`driven_browser_version`・`get_os_name`はRustの決定的fingerprint表（同一seedで同一identity）が上流の目的を満たすため、決定性の試験を添えてverifiedへ昇格させる（次波）。
## D-028 G-01の残り引数: CLI `--block-ads`、fetcher `additional_args`、network記録範囲（2026-11-29、`agent/g01-args`）

- 問題：G-01の「不足」に残っていた引数のうち、CLI `extract fetch --block-ads`、ブラウザ fetcher の `additional_args`、network記録範囲（upstream `record_requests`/`max_recorded_requests` と本文上限）が未対応だった。CLI は `--block-ads` を型付き unsupported で拒否し、ブラウザ層の記録は 1ナビゲーション128件・本文64 KiB・合計1 MiB の固定値で、upstream（1000件・1 MiB・20 MiB）と違っていた。`additional_args` は Playwright のコンテキストオプションで、Rust 側には受け口自体が無かった。
- 調査（pin `95cf901` の原文）：
  1. `scrapling/cli.py` の `fetch` は `_common_browser_options` の `--block-ads/--no-block-ads`（既定 False）を `StealthyFetcher.fetch` の `block_ads` に渡す。実体は `engines/_browsers/_validators.py` の `PlaywrightConfig.__post_init__` で `blocked_domains = blocked_domains | set(AD_DOMAINS)`、`engines/toolbelt/ad_domains.py` の 3,526 ドメイン（Peter Lowe のリスト、BSD-3-Clause）。
  2. `additional_args` は `_base.py` の `__generate_options__` の最後で `self._context_options.update(config.additional_args)`。つまり Playwright の `new_context()` オプションを Scrapling の設定より優先して上書きする。Scrapling 自身が入れるキーは proxy/timezone_id/extra_http_headers/locale/user_agent/is_mobile/has_touch/service_workers/ignore_https_errors/screen/viewport/permissions。
  3. `record_requests`（bool, 既定 False）と `max_recorded_requests`（int, 既定 1000、`ge=1`）は `engines/_browsers/_network.py` の `NetworkRecorder` に渡り、`max_requests < 1` は `ValueError("max_requests must be greater than zero.")`。本文上限は `MAX_BODY_BYTES = 1 MiB`・`MAX_TOTAL_BODY_BYTES = 20 MiB` の固定値。
- 決定：
  1. **`--block-ads`**：`rustscrapling-browser` に `ad_domains.rs`（`AD_DOMAINS`、`fixtures/oracle/ad_domains_v05.txt` と一致）と `resolve_blocked_domains(blocked, block_ads)` を置き、CLI は `block_ads` のときだけ和集合を `browser_fetch` の `blocked_domains` として送る（`blocked_domains` は既存の MCP 引数なので MCP/HTTP crate は触らない）。`--no-block-ads` は従来どおり無効。
  2. **`additional_args`**：`options.rs` に `parse_additional_args`/`AdditionalArgs`/`AdditionalArgsError` と `BrowserPage::apply_additional_args`（+ JSON 版）を追加。CDP で表現できる 13 キー（viewport/screen/device_scale_factor/is_mobile/has_touch/locale/timezone_id/user_agent/extra_http_headers/ignore_https_errors/java_script_enabled/permissions/geolocation）だけ適用し、それ以外（proxy・http_credentials・storage_state・録画/ HAR・service_workers・color_scheme など、未知キーも）は `Unsupported{key}` で名前付きに拒否する。`BrowserError` は variant 追加が MCP の網羅 match を壊すため増やさず、`AdditionalArgsError` を型付き境界にして `InvalidArgument` へ写す。
  3. **network記録範囲**：ブラウザ層の記録上限を upstream と同じ 1000 件・本文 1 MiB・合計 20 MiB にし、`BrowserPage::set_max_recorded_requests`（0 は `InvalidArgument`）と `BrowserGetOptions::max_recorded_requests` で変更できるようにした。`record_requests` の on/off は既存の `capture_network`/`open_page(bool)` が担う。
- 互換影響：ブラウザ層の network 記録が最大 20 MiB/ページまで保持しうる（upstream と同じ上限）。`--block-ads` は 1 ナビゲーションあたり 14,000 弱の URL パターンを `Network.setBlockedURLs` へ送る（ドメインごとに 4 パターン）。Obscura が `Network.setBlockedURLs` を実装しているかは未確認で、未実装なら型付きエラーになる（成功を装わない）。MCP の `additional_args` 引数は別担当のため、MCP からは引き続き typed unsupported のまま。
- 証拠：`crates/rustscrapling-browser/tests/ad_domains.rs`（pin 由来の 3,526 件と `AD_DOMAINS` の一致、和集合・重複排除、14,000 パターンの生成）、`crates/rustscrapling-browser/tests/additional_args_mock.rs`（13 キーの CDP コマンド列、空なら無送信、未対応キーは適用前に拒否）、`crates/rustscrapling-browser/src/lib.rs::tests::the_record_cap_follows_max_recorded_requests`、`crates/rustscrapling-browser/tests/block_ads_chrome_e2e.rs`（実 Chrome: 3,526 件を適用し、`localhost` の画像だけがブロックされ 127.0.0.1 の画像は読める）、`crates/rustscrapling-cli/tests/upstream_cli_parity.rs::cli_fetch_matches_the_upstream_option_surface_and_typed_errors`（`--block-ads` が unsupported でないこと）。`python3 oracle/ad_domains_oracle.py --upstream <pin>` が一覧の一致を検査する。
- 戻し方：`extract.rs` の `block_ads` 分岐、`crates/rustscrapling-browser/src/ad_domains.rs` と `options.rs`、`fixtures/oracle/ad_domains_v05.txt`、`oracle/ad_domains_oracle.py`、`lib.rs` の `max_records`/`set_max_recorded_requests`/`BrowserGetOptions::max_recorded_requests` と上限定数（128/64 KiB/1 MiB へ戻す）、EVIDENCE の該当行を戻す。
## D-029 G-03の外部ボット検知ページを実Chromeで測り、CI artifactとして残す（2026-11-29、`agent/g03-external`）

- 問題：G-03の残りは「外部検証サイト（ボット検知ページ）での記録」だけ。開発コンテナはTLS終端プロキシ配下で外部サイトへ直接出られず、検知判定を手元で測れない。CIには実ブラウザのジョブ（`chrome-e2e`／`chrome-matrix`）があるが、外部サイトへは出ない。
- 調査：
  1. 製品経路のChrome起動は、CLI（`crates/rustscrapling-cli/src/browser_adapter.rs`）とMCP（`crates/rustscrapling-mcp/src/backend.rs`）が`upstream_launch_args(headless)`（Playwrightの`chromiumSwitches()` + Scraplingの`DEFAULT_ARGS`/`STEALTH_ARGS`）と`PageSettings`（`headless`の`HeadlessChrome`補正・1920x1080 viewport・Google referrer）を適用する。素の`BrowserClient::launch`はこれらを付けない。
  2. 同一ランナー・同一Chrome for Testing 156.0.8078.80で、素の起動（run `46217593065`）と製品経路（run `46218295580`）を1回ずつ測った。`navigator.webdriver`は前者true・後者false、UAは前者`HeadlessChrome/156.0.0.0`・後者`Chrome/156.0.0.0`、bot.sannysoft.comの「WebDriver (New)」は前者`present (failed)`・後者`missing (passed)`、browserscan.net/bot-detectionは前者`Robot`・後者`Normal`、nowsecure.nlは前者Cloudflareのinterstitial（45,243字）・後者`NOWSECURE BY NODRIVER`（181,234字）だった。素の起動の値は製品の検知状態ではないため、製品経路で測る。
- 決定：
  1. `bench/bot_detection_targets.json`に6ページを固定する。scrapingcourseの`cloudflare-challenge`／`antibot-challenge`とnowsecure.nl（`Plan.md`8.3が確認先として挙げる）、bot.sannysoft.com・browserscan.net/bot-detection・bot-detector.rebrowser.net（`docs/STEALTH.md`の計測手順）。すべて`bench/corpus.toml`の`category="bot-challenge"`かつ`allowed_for_testing=true`。除外はcreepjs・pixelscan（Workerを多用する重い指紋ページで、6ページを1回ずつ開く方針に対し1ページの計算量が大きい）。1ページ1ナビゲーション、再試行・再読込なし、同一ホストへ最大2回。
  2. `crates/rustscrapling-browser/tests/external_detection_chrome_e2e.rs`（`#[ignore]`）が製品と同じ起動引数・`PageSettings`で実Chrome（headless）を起動する。**ターゲットごとに新しいタブ**を開き、`navigate()` → 6秒待機 → `source()`（`DOM.getOuterHTML`のみ、Runtimeを有効化しない）→ `screenshot()` → `evaluate(PROBE)`（指紋の生値の記録用）の順に読み、タブを閉じる。合否の判定は`source()`のHTMLのマーカーで行う（JS本文は4000字で切れるため）。1ページごとに`<id>.json`・`<id>.html`・`<id>.png.b64`を書き、最後に`results.json`へ集約する。指紋フラグは`docs/STEALTH.md`の検出点（`navigator.webdriver`、UA/UA-CH、languages、timezone、plugins/mimeTypes、`window.chrome`、WebGL vendor/renderer、`Notification.permission`、`window.cdc_*`・`__playwright`・`__puppeteer`の痕跡、iframeの`contentWindow`）に対応させる。navigateが全滅したとき、またはrebrowserの`runtimeEnableLeak`がHTMLのアイコンで🔴のときにテストを失敗させ、それ以外のサイト側の拒否は記録して緑のまま残す。`RUSTSCRAPLING_EXTERNAL_DETECTION_OUT`未設定なら何もせず戻るので、既存の`--ignored`ジョブ（`chrome-e2e`／`chrome-matrix`）は外部へ出ない。
  3. `.github/workflows/g03-external-detection.yml`（`workflow_dispatch`と`agent/g03-external`へのpush）だけが`rustscrapling install`でChrome for Testingを導入してこのテストを実行し、`scripts/external_detection.sh`がPNGを復号して`summary.md`を作り、`g03-external-detection-<sha>` artifactに`results.json`・`<id>.json`・`<id>.html`・`<id>.png`・`summary.md`・`chrome-version.txt`・`commit.txt`を残す。ブラウザ操作はRust本体のブラウザAPIのみで、Playwright等の別実装では開かない。
- 互換影響：なし。新規テスト・新規ワークフロー・新規データのみで、`crates/`のコード、依存、`Cargo.lock`は変更しない。
- 証拠（テストID・計測）：
  - 計測: run `46218295580`（commit `62e2794`、artifact `g03-external-detection-62e2794…`）。6/6ページでnavigate成功、`navigator.webdriver`は全ページ`false`、sannysoftに`failed`セルなし、browserscanは`Test Results: Normal`、nowsecure.nlは`NOWSECURE BY NODRIVER`、scrapingcourseの2ページはCloudflareのinterstitial（`Just a moment`）のまま。rebrowserの内訳は🟢`navigatorWebdriver`／`viewport`／`pwInitScripts`／`mobileEmulation`／`documentInterception`／`popupBlocking`／`cdpBindingGlobals`／`workerConsistency`／`nativeTampering`／`bypassCsp`、🟡`useragent`／`headless`、🔴`runtimeEnableLeak`／`platformMismatch`／`ipcFloodingProtection`／`storagePartitioning`。
  - 素の起動との対比: run `46217593065`（commit `bdf46d6`、同じ6ページ）。
  - 回帰: 既存ジョブは`RUSTSCRAPLING_EXTERNAL_DETECTION_OUT`が無いため`skip: RUSTSCRAPLING_EXTERNAL_DETECTION_OUT is not set`で戻る（run `46218295487`の`Real Chrome E2E`／`chrome-matrix`）。
- 残る差：
  - rebrowserの`runtimeEnableLeak`は製品経路でも🔴。この実行で`Runtime.enable`を送るのは`source()`・`screenshot()`の後の`evaluate()`だけで、ページ側の検査は読み込み後3.3msに走っているため、原因はこのテストの読み取りではない。`platformMismatch`（UAはLinux・`navigator.userAgentData`は未設定）、`headless`🟡、`ipcFloodingProtection`、`storagePartitioning`も含め、原因の特定と修正は別作業。 → **この「テストの読み取りではない」の部分はD-029訂正で誤りと判明した。**
  - UA-CH（`navigator.userAgentData`）が未設定のまま（`PageSettings`は`Network.setUserAgentOverride`のみで`userAgentMetadata`を渡さない）。`docs/STEALTH.md`の「`Sec-CH-UA*`とUAの整合：未実装」と同じ残件。
  - `window.outerWidth/Height`が1280x960（`--window-size=1280,960`）で、`screen`は1920x1080（`Emulation.setDeviceMetricsOverride`）と食い違う。
- 戻し方：`.github/workflows/g03-external-detection.yml`、`scripts/external_detection.sh`、`bench/bot_detection_targets.json`、`crates/rustscrapling-browser/tests/external_detection_chrome_e2e.rs`を削除し、このエントリを外す。

### D-029訂正: `runtimeEnableLeak`🔴の原因は同一タブで先に走った`evaluate()`（2026-12-02、`agent/runtime-a2`）

- 監査（`_workspace/agent-kit/reports/runtime-audit/report.md`）で、D-029の「原因はこのテストの読み取りではない」を半分訂正する。09自身の読み取り（`source()`／`screenshot()`／`evaluate()`）が原因なのは確かだが、**同じタブで先に走った01〜07の`evaluate()`が原因**であり、原因はテストの構造にある。
- 数値根拠：09の`runtimeEnableLeak`は`{"stackLookupCount":0,"prepareStackTraceCount":1,"nameGetterCount":3,"rounds":1}`・`msSinceLoad: 3.3`で、`rounds:1`＝load直後の初回ラウンド。09自身の`evaluate()`は6秒待機の後なので間に合わない。タブは1枚で6ターゲットを順にnavigateしており、09のロード時点で01〜07の`evaluate()`がすでに`Runtime.enable`を送っていた。
- 修正：単位Aで`BrowserPage::evaluate()`から`Runtime.enable`を削除（D-007追記）。単位Bで外部検知テストをターゲットごとに新規タブへ分離し、`runtimeEnableLeak`は`source()`のHTMLマーカーで判定するゲートに変える（同一タブの先行evaluateを測定に混ぜない）。
- この訂正は「Runtime.enableがナビゲーションをまたいで残留する」ことをartifactの数値から逆算した結論で、fresh-tab化した再実行が最初の実測確認になる。

## D-030 staticのflask 429はヘッダではなくwreqのTLS拡張1個の差。http層にDoHリゾルバを追加（2026-11-29、`agent/http-fingerprint`）

- 問題：G-04 staticの`flask.palletsprojects.com`がRustだけ429（本文は`Just a moment...`の16字）になり、同一SHAでも116/117と117/117の幅が出る。本家curl_cffiは同じrunnerから200。D-025/D-026ではHTTP fingerprint差として残していた。
- 調査（`bench/probe_static_fingerprint.py`、run `46216837587`と再実行`46218601169`。同一runner・同一URLを条件別に3〜5回）：
  1. Rust既定は5/5が429、`--no-stealthy-headers`は5/5が403、本家`Fetcher`とcurl_cffi（Chrome TLS＋本家既定ヘッダ）は5/5が200。Rustと同一のヘッダ集合（`cache-control`なし、macOS UA、同じ順）をcurl_cffiのTLSで送ると5/5が200。→ **ヘッダ値・順・不足ヘッダは合否を分けない**。
  2. localhost echoの送信ヘッダは、Rustが`sec-ch-ua`〜`priority`まで本家と同一で、`accept-language`も既に送っている。差は`cache-control: max-age=0`の1個だけ。ヘッダ無しにすると403（block）へ変わるが、429（challenge）のまま失敗する。ヘッダはCloudflareの判定種別を変えるが、通過はさせない。
  3. `tls.peet.ws`のHTTP/2指紋・SETTINGS・ヘッダ順は両者同一。TLSは ja4 `t13d1516h2_8daaf6152771_d8a2da3f94cd`（Rust）対 `t13d1517h2_8daaf6152771_cb7bf5808d99`（本家）。**cipher hash `8daaf6152771` は同一**で、暗号集合もGREASE込み16個で同一。差はJA4の拡張数（16対17）と拡張hashで、Rustに無いのはChromeが互換用に送る旧ALPS codepoint `0xCA34`（peet表示は`Unknown extension 51764`）1個だけ。wreqは`alps_use_new_codepoint(true)`で新codepoint `17613`だけを送る。D-025の「暗号16対17」はJA4の読み違いだった。
  4. 依存の最新版を確認：wreq 0.16.5、wreq-util 0.2.1、wreq-proto 0.2.6（最新）。wreq-util 0.2.1のTLSプロファイルは0.2.0と同一、wreq 0.16.5の差分はproxy/cookie/error/libでTLS設定なし。→ 現在リリース済みの組み合わせに、この拡張を追加するbump候補は無い。修正は依存側（Chromeの拡張集合の再現）で、ヘッダでは解消しない。
- 決定：
  1. **ヘッダは変更しない**。`cache-control`の追加はCloudflareの合否を変えず、CDNキャッシュの挙動だけを変えるため。代わりに送信ヘッダが黙って変わらないよう`http/tests/fingerprint_headers.rs`で固定する。
  2. staticの429は依存側原因として残す（D-025と同じ扱い）。G-04の116/117はサイト側のTLS判定で、このブランチの変更では117/117に固定できない。
  3. **DoH**：`HttpOptions::dns_over_https`と`DohResolver`を追加する。RFC 8484の`application/dns-message`をPOSTし、AとAAAAを並行に問い合わせ、CNAME連鎖と圧縮名を解析する。結果はresolverの生存期間キャッシュし、失敗は`ErrorKind::Dns`で、システムDNSへフォールバックしない。endpointはhttpsのみ（loopbackに限りhttpを試験用に許す）。`DestinationPins`のfallbackと`check_hop`の両方へ同じresolverを渡し、DoH設定時は全redirect hopを解決・pinする（HTTP/3もpinを使う）。`destination_resolver`との同時指定は型付きエラー。
  4. 上流の`--dns-over-https`は`extract fetch`のChromium起動フラグ`--dns-over-https-templates=https://cloudflare-dns.com/dns-query`であり、`cdp_url`では無視される（`scrapling/engines/_browsers/_base.py:534`）。Fetcherの引数ではない。**CLI/MCP/browserへの配線はcrates/rustscrapling-http外の変更になるため、このブランチでは実施せず残作業とする**。
- 互換影響：既存呼び出しは`dns_over_https: None`で不変。DoH設定時は全名前解決がDoH経由になり、失敗はDnsエラー（フォールバックなし）。endpointのホストだけはブートストラップとしてシステム解決を1回使う（ブラウザと同じ）。TTLは適用せず、クライアントの生存期間キャッシュとする（既存のpin表と同じ）。
- 証拠：run `46216837587`・`46218601169`（条件別プローブとTLS拡張一覧）、`crates/rustscrapling-http/tests/doh.rs`（DoH使用時の接続、未設定時の失敗、DoH失敗時の非フォールバック、同時指定拒否、loopback以外のhttp拒否）、`crates/rustscrapling-http/tests/fingerprint_headers.rs`。最終CI runは統合時に追記する。
- 戻し方：`HttpOptions.dns_over_https`、`DohResolver`と`doh.rs`、`DestinationPins.resolver`/`set_resolver`、`HttpClient.resolver`、`guarded`と`check_hop`のDoH条件、2つの試験を外す。

## D-031 lxml HTML pretty printer の移植と Selector.save の storage 注入（2026-11-30、`agent/g01-unsupported`）

- 対象: `docs/compat/EVIDENCE.md` で unsupported だった `Selector.prettify`、`Response.prettify`、`Selector.save`。上流 pin は `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`。
- 上流の呼び出しは `tostring(root, encoding=self.encoding, pretty_print=True, method="html", with_tail=False)`（`scrapling/parser.py` の `prettify`）で、`tostring` は **`lxml.etree`** から import している。`lxml.html.tostring` は直列化後の文字列から `<meta http-equiv="Content-Type" ...>` を正規表現で削るため、同じ関数ではない。移植先もこの差を区別し、fixture 生成にも `lxml.etree.tostring` を使う。
- libxml2 の HTML ダンパ（`htmlNodeDumpFormatOutput`, `format=1`）は **改行だけを挿し、インデントはしない**。よって「prettify はインデントされた HTML を返す」という前提は誤りで、Rust 側も改行だけを出す。規則は libxml2 2.14.6 のコードをそのまま写した（`crates/rustscrapling-select/src/pretty.rs`）。
  - 非 inline 要素で、子が 1 個より多く、先頭・末尾の子がテキストでないとき、開始タグ直後と終了タグ直前に改行。
  - 要素の次きょうだいが要素のとき、その要素が非 inline なら改行。
  - `p` で始まるタグ（`p`/`pre`/`param`/`plaintext`）は上記の開始・終了側の改行から除外。libxml2 の `cur->name[0] != 'p'` と同じ条件。
  - HTML4 のタグ表に無いタグ（`article`・`section`・`main`・`template` など）は inline 扱いになり、自分の改行条件を持たない。
- 属性の出力も libxml2 の `htmlAttrDumpOutput` に合わせた。`&`・`<`・`>` は実体参照へ、`"` はそのまま残し、値に `"` があり `'` が無ければ単引用符で囲む。`href`・`action`・`src` と `a` の `name` は `xmlURIEscapeStr` と同じ規則（空白・制御文字・非 ASCII バイトを `%XX`）。HTML 属性だけの例外として `<!-- ... -->` と `&{...}` は無変換、boolean 属性と値なし属性は名前だけ、空文字の値は `name=""`。
- 既知の乖離（本件の範囲外、既存 `rustscrapling_dom::serialize::outer_html` 側）: 既存の非整形直列化は属性値を `&`・`<`・`>`・`"` すべて実体参照にし、URI 属性のパーセントエンコードも行わない。lxml の `get()` は prettify と同じダンパなので、この 2 点は `get()` と `prettify()` で差が出る入力がある（値に `&`・`<`・`>`・`"` を含む属性、`href` などに空白や非 ASCII）。EVIDENCE の `Selector.get` 行の是正は別作業とする。
- `Selector.save` は上流 `StorageSystemMixin.save(element, identifier)`。select クレートに `AdaptiveStorage` trait（`save_fingerprint`）を置き、`Selector::with_storage` で注入する。`rustscrapling-adaptive` が `SqliteStorage` に実装する（adaptive は select に依存済みなので循環しない）。ストレージ未注入は上流の `RuntimeError` 文言を `PublicSelectorError::Adaptive` で返し、テキスト結果は親要素、属性結果は所有要素として保存する。
- fixture: `crates/rustscrapling-select/tests/prettify_oracle.py` が lxml 6.2.0（libxml2 2.14.6）で `tests/fixtures/prettify.json` を生成し、`upstream_prettify_parity.rs` が 47 個の要素で比較する。fixture に生成時の lxml/libxml2 バージョンを記録した。要素間の空白テキストの扱いはパーサ依存（lxml の `remove_blank_text` と libxml2 の `no_blanks`）なので、fixture の HTML はタグ間に空白を置かない。
- 戻し方: `crates/rustscrapling-select/src/pretty.rs` と `tests/{prettify_oracle.py,fixtures/prettify.json,upstream_prettify_parity.rs,selector_save.rs}` を削除し、`public_selector.rs` の `AdaptiveStorage`・`ADAPTIVE_DISABLED_MESSAGE`・`prettify`/`save` 実装、`adaptive/src/storage.rs` の `impl AdaptiveStorage for SqliteStorage`（と `#[derive(Debug)]`）、`fetch/src/response.rs` の `prettify` を元の unsupported に戻す。
## D-032 既定ブラウザのObscura+ChromeフォールバックをCLIとMCPの取得経路に配線する（2026-11-30、`agent/ladder-wiring`）

- 問題：`BrowserLadder`（D-026）は`rustscrapling-fetch`にあり、`bench/compare_corpus.py`は同じ判断をPython側で写していた。CLIの`fetch`/`stealth`/`auto`/`shell`とMCPの`browser_open`/`browser_fetch`/`browser_fetch_once`は単一エンジン（CLIは既定Obscura、MCPは既定Chrome）しか起動せず、Obscuraが拒否・薄い本文・起動不能のときにChromeへ切り替わらなかった。G-04の125/120はbench側の実装で得た数字で、製品経路の既定は未配線だった。
- 決定：
  1. **CLI**：`crates/rustscrapling-cli/src/browser_adapter.rs`に`BrowserLane`を追加。明示指定（`--cdp-url` → `--obscura-path` → `--chrome-path`の順）は**そのエンジンだけ**を使い、指定が無いときだけ「Obscura（`RUSTSCRAPLING_OBSCURA_PATH`または`PATH`）＋Chrome」を`BrowserLadder::with_fallback(…, "obscura", …, "chrome")`で包む。片方しか無い配置では単一エンジン、どちらも無ければ従来どおり型付きの「browser unavailable」。`network.rs`（`fetch`/`stealth`/`auto`）、`daemon.rs`（daemon所有ブラウザ）、`shell.rs`（`browser`コマンド）をこのlaneに載せ替えた。
  2. **MCP**：`crates/rustscrapling-mcp/src/backend.rs`でエンジン選択を`BrowserPlan`（primary＋fallback）にした。`cdp_url`/`executable_path`の明示は単独、既定は「Obscura＋Chrome」。`headless: false`（可視ウィンドウ）はObscuraに無い機能なのでChromeを直接選ぶ。`browser_open`はprimaryが起動できなければfallbackで開き`fallback=chrome; reason=unavailable`をセッションに持ち越す。`browser_fetch`はprimaryがチャレンジ・薄い本文・再試行可能な失敗なら1回だけfallbackで取り直し、**採用したときだけセッションのエンジンを差し替える**（切替は1回）。`browser_fetch_once`は同じ判断をセッション無しで行う。記録先はMCPの結果JSONの`protocol`欄（`CDP; fallback=chrome; reason=blocked; status=403`の形）で、切替が無ければ従来どおり欄自体を出さない。
  3. **共有する判断**：`rustscrapling-fetch`の`ladder_page_reason(status, body)`（チャレンジ/403/429→`blocked`、可視文字200字未満→`thin_content`）と`ladder_page_improves(fallback, primary)`（使えるページか本文が増えた）を公開し、`BrowserLadder`自身もこれを使う。`FallbackNote::to_protocol()`と`FallbackReason::label()`を公開。MCPはページを自分で所有する（長命セッションのタブ）ため`BrowserBackend`を渡せず、判断だけを共有する。
  4. **既定のObscura化**：MCPはObscuraを起動したことが無かった（benchは`cdp_url`で外から繋いでいた）。`RUSTSCRAPLING_OBSCURA_PATH`／`PATH`のObscuraを既定のprimaryにし、`RUSTSCRAPLING_CHROME_PATH`を`default_chrome()`の探索に加えた（CLIと同じ変数で同じブラウザを指せる）。`block_webrtc`/`allow_webgl`/`hide_canvas`/`real_chrome`はChromeの起動フラグでObscuraでは実現できないため、既定エンジンで指定されたときは`unsupported_option`で拒否する（黙って捨てない）。
- 互換影響：
  - 明示エンジン指定の挙動は変えない（`--obscura-path /missing`は従来どおり`browser`エラー、`browser_open {executable_path:"/nonexistent"}`は`invalid_arguments`、`cdp_url`はそのまま）。
  - 既定経路はObscuraを起動するようになる。Chrome前提だった利用者は`executable_path`（MCP）／`--chrome-path`（CLI）で固定できる。
  - フォールバックの`reason`は経路で語が異なる：CLIは起動失敗を`reason=error`（`CdpBackend`の失敗は`FetchErrorKind::Browser`）、MCPは`reason=unavailable`（起動段階の失敗と区別できる）。チャレンジは両方`blocked`、薄い本文は`thin_content`。
  - セッションを切り替えると、`browser_open`時に渡した`cookies`は新しいエンジンへ引き継がない（locale/timezone/useragent/headlessは`browser_session_settings`から再適用する）。切替後に同じセッションで取得を続けるとChrome側の状態になる。
  - MCPの結果JSONに`protocol`が増えるのは切替があったときだけ。`browser_options`・入力スキーマ・他ツールの出力は変えない。
- 証拠（このブランチのCI）：
  - 判断の共有: `crates/rustscrapling-fetch/src/lib.rs::tests::session_owners_share_the_ladder_policy`。
  - MCPのエンジン順序: `crates/rustscrapling-mcp/src/backend.rs::destination_policy_tests::the_browser_plan_follows_the_pinned_or_default_lane`、`::a_session_capture_uses_the_ladder_retry_policy`。
  - CLIのlane決定: `crates/rustscrapling-cli/src/browser_adapter.rs::tests::a_pinned_engine_is_used_alone`、`::the_default_lane_ladders_obscura_onto_chrome`。
  - 決定的なE2E（起動できないprimary＝実行ビットの無い通常ファイル）: `crates/rustscrapling-cli/tests/browser_ladder.rs::an_unstartable_primary_is_recorded_as_a_chrome_fallback`、`::a_pinned_engine_is_never_switched`、`crates/rustscrapling-mcp/tests/ladder_fallback.rs::a_primary_that_cannot_start_falls_back_to_chrome`。どれもChromeが無い環境ではskipする。
- 戻し方：`BrowserLane`（`browser_adapter.rs`）と`network.rs`/`daemon.rs`/`shell.rs`の利用、MCPの`BrowserPlan`/`launch_obscura`/`capture_with_ladder`/`escalate_session`と`Engine::Browser`の`fallback`/`note`、`record_note`、`rustscrapling-fetch`の`ladder_page_reason`/`ladder_page_improves`/`FallbackNote::to_protocol`を外し、`default_chrome()`の`RUSTSCRAPLING_CHROME_PATH`と`crates/rustscrapling-mcp`の`rustscrapling-fetch`依存（`Cargo.toml`と`Cargo.lock`）を削る。
## D-033 G-10の24時間連続はジョブ境界で状態を受け渡すchainで測り、境界の資源増加を機械判定する（2026-11-30、`agent/g10-chain`）

- 問題：G-10（24時間連続の耐久）がPARTIAL。証跡は`g10-soak.yml`の5.5時間（run 46178194836、19,803秒・32,505サイクル・失敗0、最大RSS 24.1MiB）で、GitHub-hosted runnerの1ジョブ上限6時間のため、24時間を1ジョブでは測れない。「24h実施場所は所有者判断」で方法が決まっていなかった。
- 調査：既存の`bench/soak.py`は1プロセスの中で「サイクル番号・サンプル列・レイテンシ・失敗数」を持ち、作業ディレクトリは`mkdtemp`（プロセス終了で消える）だった。段をまたぐには、(a) 何を状態として持ち越すか、(b) 持ち越したことをどう確かめるか、(c) 段の切れ目で資源が増えていないことをどう機械判定するか、が未定義だった。
- 決定：
  1. 1段5時間のジョブを5段つなぎ、合計90,000秒（25時間）を測る（`.github/workflows/g10-soak-chain.yml`＋`g10-soak-segment.yml`）。releaseバイナリは1回だけビルドし、artifactで各段へ配る。各段は新しいランナー（新しいVM）で動く。
  2. 段をまたぐ状態は作業ディレクトリごとartifactで渡す：session state（`work/states/`）、daemonの学習キャッシュSQLite（`work/daemon/daemon.json.sqlite3`）、累積JSONL、チェックポイント（`work/checkpoint.json`）。チェックポイントはサイクル番号・累積サンプル列・レイテンシのヒストグラム・失敗数・境界判定の基準値を保持し、次段は`--work-dir`/`--checkpoint`/`--segment-index`で続きから再開する。時間軸`t`は段をまたいで累積する。
  3. 段頭にhandoff probeを置く：新しいdaemonでブラウザセッションを開き、前段が残したstateファイルを`session load-state`に通し、`daemon status`で復元された`cache_entries`/`learned_sites`を記録する。stateファイルが無い・読めない・前段の完了記録が1つ前でない場合は不合格。
  4. 段境界に増加判定（boundary gate）を置く：前段の最後10サンプルと当段の最初5サンプルの中央値を比べ、RSS（ツリー全体1.5倍/+16MiB、daemon単体1.3倍/+8MiB）・FD(+8)・プロセス(+2)・Chrome(+1)・一時プロファイル(+1)・stateファイル数(+0)・stateディレクトリ(+4MiB)・学習DB(+2MiB)を超えたら不合格。停止後の孤児プロセス・一時プロファイルは0を要求する（こちらが本体のリーク判定）。
  5. G-10の適格性は実測値から`chain.g10_evidence`として出す（24時間・全5段完了・失敗0・境界ok・停止後が清潔・傾き上限内・handoff ok）。コマンドラインのフラグでは宣言できない。smoke（3段×5分）はこの判定を通らない。
  6. 段の区切りは「20サイクルごとのdaemon再起動」と同じ扱いにする。sessionオブジェクトは段をまたがない（既存のsoakも20サイクルごとに捨てている）。chainが保証するのは状態の持続と資源の非増加であり、daemon無停止の連続性ではない。
  7. daemonのstateファイルはIPCトークンを持つので、段末に必ず削除してartifactへ入れない。ワークフローも残存を検出したら`::error::`で記録し、残したままアップロードしない。段2以降は前段のartifactが無ければ開始しない（黙って0からやり直すと24時間の連続性が壊れたことに気づけない）。
  8. chainではloopbackサイトのポートを`--port`で固定する（既定18767）。browser stateのlocalStorageはorigin単位で保存されるため、段ごとにephemeral portを引くと受け渡したstateを使えない。
  9. 1ジョブ版`g10-soak.yml`は残す（5.5時間の比較と、chainを使わない再現用）。`bench/soak.py`の既存引数と出力キーの意味は変えない。
- 互換影響：
  - `bench/soak.py`は新しい引数（`--work-dir`/`--checkpoint`/`--summary-out`/`--segment-index`/`--segment-total`/`--port`）を足しただけで、引数なしの実行は従来どおり（一時ディレクトリ、サイクル0から、JSONLは切り詰め）。JSONLには`kind`と`segment`が増え、`latency_p50_s`はヒストグラムのバケット上端による近似になった。
  - 学習DBサイズ（`learning_db_bytes`）と段境界の判定結果を全モードで採取する。`rss_mib`はプロセスツリー全体なので、Chromeの出入りで数十MiB動く（daemon単体の`daemon_rss_mib`を別に持つ）。
  - 状態ディレクトリのモード：daemonは「他の利用者が読めるstateディレクトリ／状態DB」を型付きで拒否する。`actions/download-artifact`は0600を保持しないので、soakは自分が所有する`work/daemon/`と`work/states/`のモードを毎段0700/0600へ戻してから起動する。
- 証拠：
  - 短縮スモーク（3段×5分、`gh workflow run`のprofile=smoke相当を`soak-chain/**`へのpushで実行）run [46229049010](https://github.com/iiinno/RustScrapling/actions/runs/46229049010)：3段すべてsuccess、累積913秒・1,057サイクル・失敗0、段2/3のboundary ok（RSS 22.5→21.6MiB、FD 11→11、プロセス1→1、Chrome 0→0、state 1→1、学習DB 20,480→20,480バイト）、handoff probe ok（前段の`soak-710.json`を新しいdaemonでロード）、停止後0。`chain.g10_eligible=false`（24時間に満たないため。smokeはG-10の証跡にならない）。
  - 途中で見つけて直した3件（いずれもスモークが捕まえた）：①作業ディレクトリが0755でdaemonのstateディレクトリ検査に落ち全操作が失敗（run 46218477082）、②`download-artifact`が戻した状態DBが0644でdaemonが起動前に終了（run 46221726016、diagnosticsのforeground probeで特定）、③loopbackのephemeral portでlocalStorageのoriginが変わり`load-state`が型付きで拒否（run 46223091645）。加えて、境界判定が1サンプルの一時的な揺れで落ちたため、10:5の中央値と寛容な上限に直した（run 46224898837）。
  - 割った作業：`bench/soak.py`（chain再開・handoff probe・boundary gate・傾き判定・適格性判定）、`bench/soak_chain_report.py`（段サマリの集計）、`.github/workflows/g10-soak-chain.yml`と`g10-soak-segment.yml`。
- 残る限界：
  - 24時間フルは未実行（所有者の判断）。起動手順は`_workspace/agent-kit/reports/g10-chain/report.md`。
  - soakのセッション経路は学習キャッシュへ行を書かないため、`learned_sites`/`cache_entries`は0のままで、行の復元そのものは検証していない（DBの持続とサイズ非増加のみ）。次段で確かめるにはdaemon経由のfetch（`--direct`なし）とETag/Last-Modifiedを返すloopbackサイトが必要。
  - 段の境界でsessionオブジェクトは持続しない（決定6）。
- 戻し方：`bench/soak.py`の`--work-dir`/`--checkpoint`/`--summary-out`/`--segment-*`/`--port`、handoff probe、boundary gate、`daemon_start_diagnostics`、`learning_db_bytes`の採取を外し、2つのワークフローと`bench/soak_chain_report.py`を削除する。1ジョブ版`g10-soak.yml`はそのまま動く。
## D-034 G-01の残り引数: MCP `additional_args` の配線と CLI `--dns-over-https`（2026-11-30、`agent/args-wiring2`）

- 問題：`browser_open`/`browser_fetch_once` の `additional_args` はブラウザ層（`parse_additional_args`/`apply_additional_args`、D-028）が完成していたのに、MCP は `unsupported_option` で拒否していた。CLI `extract fetch --dns-over-https` も型付き `unsupported` のままだった。上流 pin は `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`。
- 上流の確認（pin原文）：
  1. `additional_args` は **Playwright の `new_context()` オプション**で、`_base.py` が `self._context_options.update(config.additional_args)` と最後に更新する（Scrapling 自身の設定より優先）。`server.py` では `browser_open` と `browser_fetch_once` だけが引数に持ち、`browser_fetch` は持たない（セッションのページ設定は開いた時に決まる）。
  2. `dns_over_https` は `extract fetch` の `_common_browser_options` にだけある bool で、`_base.py` が `--dns-over-https-templates=https://cloudflare-dns.com/dns-query` を**起動フラグ**に追加する（`if not config.cdp_url:` の中）。静的クライアント（`Fetcher.get` 等）には渡らない。`cli.py` の `__build_browser_kwargs` は `StealthyFetcher` の引数として渡すだけで、MCP の `tools/list` には同名の引数が無い。
  3. Obscura は `obscura serve` のオプションしか取らない（Chromium の起動スイッチを解釈しない）。
- 決定：
  1. **MCP**：`browser_plan` が `additional_args` を先にパースして型付きで拒否し（起動前に名前が出る）、`open_configured_page` が `apply_settings` の後に適用する。順序は上流の `update()` と同じで、同じキーをセッション設定と `additional_args` が持てば後者が勝つ。未知キーは `unsupported_option`（名前入り）、値の型違いは `invalid_arguments`。
  2. `browser_fetch`（セッション経路）は上流契約どおり `additional_args` を引数に持たない。ただし上流はコンテキストオプションとして**起動後も効く**ので、ラダーが Chrome へ切り替えるときのために `Engine::Browser` に開時の `additional_args` を持たせ、`escalate_session` が `additional_args` を付けて開き直す。`list_sessions` の `settings` には入れない（上流 `_session_settings` はスカラーだけを返す）。
  3. **CLI**：`--dns-over-https` は MCP のワイヤ契約に欄が無いので、`RustScraplingMcp::with_backend(RuntimeBackend::new().with_dns_over_https(..))` という**プロセス所有者の起動設定**として渡す（`run_mcp` が `SCRAPLING_EXECUTABLE_PATH` をサーバー既定として置くのと同じ層）。ツール引数も `tools/list` も変えない。
  4. `dns_over_https` が有効なときは Chrome を直接 primary にする（`resolve_browser_plan` の `chrome_only`）。Obscura は起動フラグを取らないため、既定 engine のままでは「Obscura 起動→`unsupported_option`→Chrome へ切替」という無駄な1往復になる。`launch_obscura` 側の名前付き拒否は保険として残す（`block_webrtc` 等と同じ扱い）。
  5. フラグ文字列はブラウザ層の `DNS_OVER_HTTPS_FLAG` 1箇所に置き、上流の値を単体テストで固定する。静的 HTTP の `HttpOptions::dns_over_https`（D-030）は上流に対応する引数が無いので CLI からは渡さない。
- 互換影響：
  - `browser_open`/`browser_fetch_once` の `additional_args` は成功するようになる（それまでの `unsupported_option` は消える）。CDP で表現できないキーは従来どおり `unsupported_option` で、メッセージにキー名が入る。
  - `browser_fetch` の引数・出力は変えない。`list_sessions` の `settings` も変えない。
  - `extract fetch --dns-over-https` は Chrome がある配置で動作し、Chrome が無い（Obscura だけの）配置では `browser_unavailable`／`unsupported_option` の型付きエラーになる。上流は Chromium 前提なので「常に効く」わけではない点だけ差が残る。
  - MCP サーバー単体（`rustscrapling mcp`）の既定は `dns_over_https=false` で不変。
- 証拠（このブランチのCI）：
  - run [46241412409](https://github.com/iiinno/RustScrapling/actions/runs/46241412409)（SHA `72359c0`）：workflow「RustScrapling verification」の6ジョブすべて success（upstream-parity・supply-chain・linux・chrome-e2e・chrome-matrix・release-smoke）。
    - 初回 run 46239825747 はこのブランチの試験2件が落ちた（`deviceScaleFactor` は CDP では浮動小数点数、非objectの `additional_args` はツールの inputSchema が先に弾く）。2回目 46240553383 は clippy の `single_element_loop` で停止。3回目で両方直した。
    - 4回目に `crates/rustscrapling-browser/tests/local_chrome.rs` が `Timeout("Chrome DevToolsActivePort")`（12秒待ち）で1件落ちた。このブランチは起動待ちの時間も起動処理も変えていないが、テスト並列度は増えているため、判断ではなく再実行で確かめた：同じ run の失敗ジョブだけを再実行して全部緑。ただし並列負荷で同じテストが再び落ちる余地は残る（既存の待ち時間は12秒固定）。
  - `crates/rustscrapling-mcp/tests/additional_args_cdp.rs::additional_args_are_applied_after_the_session_settings`（モックCDPで `Emulation.setLocaleOverride` が `en-US`→`ja-JP` の順、metrics/touch/geolocation/permissions/headers の各コマンドを確認）
  - `::refused_additional_args_name_themselves_before_the_browser`（接続先が死んでいるポートでも、拒否が起動より前だとキー名で分かる）
  - `::browser_open_gives_the_session_page_the_additional_args`
  - `crates/rustscrapling-mcp/src/backend.rs::destination_policy_tests::obscura_refuses_the_doh_switch_by_name`、`::the_browser_plan_follows_the_pinned_or_default_lane`（`chrome_only`）
  - `crates/rustscrapling-cli/tests/extract_command.rs::extract_fetch_passes_the_dns_over_https_launch_flag`（起動されたブラウザの argv を記録。フラグ有りで DoH、無しで無し）
  - `crates/rustscrapling-cli/tests/extract_command.rs::extract_fetch_accepts_dns_over_https_with_real_chrome`（実Chrome、`#[ignore]`）
  - `crates/rustscrapling-browser/src/settings.rs::launch_arg_tests::the_dns_over_https_flag_is_the_upstream_template`
- 残る限界：
  - ラダーが Chrome へ切り替えたときの `additional_args` 再適用は、実 Chrome と Obscura の両方が要る E2E でしか観測できない（`ladder_fallback.rs` は Chrome が無い環境で skip）。決定2のコードパスは通るが、効果の表明はしていない。
  - DoH が実際に Cloudflare へ問い合わせているかは観測していない（起動フラグが argv に入ることと、その状態でページが取れることまで）。
- 戻し方：`backend.rs` の `additional_args()` と `open_configured_page` の適用、`Engine::Browser.additional_args` と `escalate_session` の挿入、`RuntimeBackend.dns_over_https`/`with_dns_over_https`/`resolve_browser_plan` の `chrome_only`、`launch_chrome` のフラグ追加、`launch_obscura` の拒否、`DNS_OVER_HTTPS_FLAG`、CLI の `with_dns_over_https` 呼び出し、3つの試験と2つの CLI 試験、`tests/additional_args_cdp.rs` を外す。

## D-035 verifiedの判定基準の明文化とG-01差分承認、残る実装判断（所有者委任、2026-11-30）

所有者委任に基づき、`verified` の基準を明文化し、上流との差が安全側の意図的設計であるものを承認一覧に収録し、残る実装の方向を決定する。

### verified の判定基準

`verified` は、固定pinの公開機能について、上流の意味がRustの公開入口（ライブラリAPI・CLI・MCPのいずれか）で実行でき、同一SHAのCIで緑の差分試験が「上流と同じ意味」を示す状態をいう。関数名・型名・モジュール配置・同期/非同期の一致は要求しない。各EVIDENCE行は上流の公開引数・公開戻り値・失敗時の意味を、**1) 実装+試験 / 2) 型付き拒否（エラー種別と副作用なしを試験で固定）/ 3) Plan 1.2対象外（DECISIONS明記）** のいずれかに必ず分類する。未分類の引数が残る行はverifiedにしない（`partial`）。

### 差分承認（安全側の意図的設計）

1. **状態ファイル**: 上流は任意パスへ書き、既存ファイルを上書きする。Rustは`RUSTSCRAPLING_STATE_DIR`配下の単純ファイル名のみ、`create_new`・0600・4MiB以下・symlink追従なし。状態ファイルは資格情報を含むため、上書き・任意パス・symlink追従を許すと既存資格情報の破壊に使える。承認。**形式のPlaywright互換（読み書き）と複数originは実装する（W3）**。
2. **URL伏字**: 上流は生URLを保持し`url_pattern`がクエリに一致する。Rustはquery/fragment/userinfoを伏せる。トークン漏えい防止のため承認し、**生URLを非公開・非serializeのフィールドで保持してフィルタだけに使う変更はW3で実装する**。
3. **Chrome for Testing**: 上流は`playwright install`。RustはSHA-256固定CfTをユーザー領域へ導入しOSパッケージを変えない。再現可能性のため承認。
4. **IPython shell**: Plan 1.2の明示対象外。探索機能はRustの対話コンソールで満たす（対応表 `docs/COMPAT.md`:40）。
5. **固定fingerprint表**: 上流はbrowserforgeのランダム生成・実OS判定・browsers.json追従。Rustはseed決定性の固定表（8行）。CIの安定と依存削減のため承認。決定性・整合・pin一致の試験は `agent/fp-determinism` で統合済み。

### 残る実装判断

- **認証付きbrowser proxy**: 実装する（W3、CDP `Fetch.authRequired`経由）。実装後GLM 5.3によるセキュリティ検品を必須とする。
- **IndexedDB（browser_save_state/load_state）**: 実装を目指す（W4）。設計の結果、不当に大きいと判明した場合はこの節の追記で差分承認に切り替える。
- **`convert_response`**: Plan 1.2のScrapy対象外に合わせてunsupported（`scrapling_response`と一貫）。
- **`page_action`/`page_setup`**: 上流MCP自身が`_EXCLUDED_FETCH_KEYS`で除外し、Python callableの注入はPlan 1.2の対象外隣接として対象外。
- **`init_script`**: 実装する（W3、CDP `Page.addScriptToEvaluateOnNewDocument`相当。上流MCPも除外しているためCLI/ライブラリ入口で提供）。
- **`user_data_dir`**: D-010の承認済み差分（使い捨てprofile）のまま。
- **9 kwargの配置**: `max_pages`=spider層、`selector_config`/`proxy_rotator`=HTTP層、`extra_flags`=`extra_args`、`dns_over_https`=CLI起動フラグ実装済み（D-034）。各行のnotesに反映する。

### D-035追記: 状態ファイルの形式とIndexedDBの実装判断(2026-11-30、`agent/w33-state`)

- **IndexedDB(browser_save_state/load_state)**: 実装した。Chrome 159のCDP `IndexedDB`ドメインは列挙のみ(`requestDatabaseNames`/`requestDatabase`/`requestData`、値は`Runtime.RemoteObject`)でレコードを書くコマンドが無いため、収集・復元ともページ内IndexedDB APIで行う(Playwrightの注入`storageScript.ts`と同じ方式)。**差分**: JSONで表せない値(`Date`/`Map`/`Blob`/型付き配列/循環)とPlaywrightの`keyEncoded`/`valueEncoded`は型付き拒否(上流は前者を`*Encoded`で往復させる)。空の`indexedDB`は書かない(`[]`は「DB無し」の主張になるため)。
- **複数origin**: `DOMStorage`はframeが表示中のoriginしか扱えないため、上流`set_storage_state`と同じくローカル文書タブへナビゲートする。文書は`Fetch.fulfillRequest`で返し、そのタブの他の要求はAbortするので外部へは送らない。**差分**: 復元対象はcanonicalなhttp(s) originのみ(上流は任意のURL文字列を`goto`する)。CDP経路ではorigin不一致の拒否をやめた(上流は全originを置換する)。Obscuraの`Runtime.evaluate`フォールバックは自originのみで、不一致は従来どおり拒否する。
- 状態ファイルの防御(`create_new`・0600・4MiB・`O_NOFOLLOW`・state dir単純名)はD-035承認のまま維持。形式はPlaywright `storage_state`(`{cookies, origins:[{origin, localStorage, indexedDB}]}`、cookie 7フィールド+`partitionKey`)で、旧Rust形式は読み取りのみ後方互換。

### D-035追記2: 非HTML本文の受理と0バイトPDF(2026-11-30、`agent/u3-binary`)

- 上流の本文デコード規則(pinの`convertor.py`: charsetはContent-Typeのみ・既定UTF-8、HTMLのみページDOMで他は生バイト、利用側は`errors="replace"`)に合わせ、U3受理層の厳格decodeは**文書(ブラウザDOM・text/html系・先頭HTML)に限定**し、非document(PDF/CSV/plain text)は寛容decodeで成功扱いとする。未知charsetラベルは本文種別を問わず`decode_failed`(上流`LookupError`相当)。
- **0バイトのPDFは空本文規則のまま`empty`とする**(上流より厳しい)。空のPDF本文は取得しても意味が無く、D-021の「成功を装わない」規約に照らして安全側を取る。

## D-036 G-10のリーク判定: カウント型ゲージは四分位中央値スロープで判定する（2026-11-30、`integration/20261128`）

- 問題: 24h chainのsegment-1（25,323サイクル・操作失敗0）が`temp_profiles 0.12/h > 0.1/h`で失敗した。実態は1個のプロファイルがティアダウン中に2サンプル観測されただけで、`after_stop`は0、**全期間スロープは-0.04/h（負）**。daemonは起動ごとに`rustscrapling-cdp-*`を掃除（`DaemonServer`の`sweep_stale_profiles`）するため、漂着は1回の再起動間隔以内で必ず回収される。
- 決定: カウント型ゲージ（`temp_profiles`/`chrome_processes`/`processes`）は階段関数なので、least-squaresスロープではなく**四分位中央値スロープ**（後半窓の第1四分位中央値と第4四分位中央値の差を時間で割る）で判定する。一過性のティアダウン観測は四分位中央値を動かせず、留まり続けるもの（本物のリーク）だけが正の傾きとして現れる。連続型ゲージ（RSS/FD/バイト数）はleast-squaresスロープのまま。
- 検算: 2サンプルの一過性ブリップ→0.0/h（合格）、後半から留まる1個→0.80/h>0.1（検出）。`after_stop == 0`のハードチェックと境界ルール（`abs`許容）は不変。リーク検出力は実効的に向上し、偽陽性のみが消える。
- 失敗した初回chain run 46238391992は本判定の根拠として記録に残す。判定修正後に24h chainを再実行する。

## D-037 G-10適格フラグのオフバイワン修正と24h実測の再導出（2026-12-01、`integration/20261128`）

- 問題: 24h chain run 46320073331（5段・90,037.8秒・101,802サイクル・操作失敗0・境界4/4 ok・handoff全ok・停止後孤児0/一時プロファイル0・傾き全て上限内）が、集計フラグ`g10_eligible=false`を報告した。レポート自身が自己矛盾しており（collected=[1..5]・duration_24h=yesなのに`segments_complete:no`）、原因は`bench/soak.py::verdict()`が**自segmentを数える前に**`self.segments`（前段まで）で`len(...) >= 5`を判定していたオフバイワン。第5段の判定時点で`self.segments`は4件しかなく、この条件は如何なる場合も真になれない。`boundaries_ok`/`stops_clean`も同様に自段を抜いていた。
- 修正: 適格判定は完了済み連鎖＝`self.segments + 当段`（index・boundary・after_stopを含む）で判定する。以後のrunは正しく計算される。
- 再導出: run 46320073331の実測アーティファクト（chain-summary.json・各段summary）から修正後ロジックで再導出し、7条件すべて真（`segments_complete`・`duration_24h` 90,037.8s≧86,400・`no_failed_operations`・`boundaries_ok`・`stops_clean`・`slopes_within_bounds`・`handoff_probed`）→ **g10_eligible=true**。測定は実物で、集計ブールだけがバグだったため、26時間の再実行は不要と判断した（再実行は新しい情報を追加しない）。
- G-10判定: **PASS**。証跡はrun 46320073331のartifact `g10-chain-evidence-fb3c44b1d98f36ae173682384421ce64d01d2b2f`（90日保存）。

## D-038 弁別実験の結果: apnewsとscrapingcourseの挑戦ページは待機では置き換わらない（2026-12-01、`agent/diag-settle`）

- 実験: `bench/diagnose_browser.py --settle-until 30`（navigate後、開いたページを2秒間隔で30秒ポーリングしtitle・本文長を記録。run 46609448336、`agent/diag-settle`、Chrome+Obscura両エンジン）。
- 結果: apnews.com と scrapingcourse.com/cloudflare-challenge は**両エンジンとも30秒間 `Just a moment...` のまま本文長不変**（258/270字）。「待てば挑戦が解ける」仮説(H1)は棄却。本家が同一run内でapnewsをobscura経路で200にした観測(31.42秒・73,020字)は待機の効果ではなく、窓と指紋の揺れと判断する。
- 帰結: apnews・scrapingcourseの差を縮める本体は **指紋側(IU-1 UA-CH metadata・IU-2 outer寸法、実装中)とIU-5(permissions許可)**。`browser_fetch`の待機段(IU-3)は今回の2 URLに対しては不要と判断し、実装しない。`solve_cloudflare`経由(IU-4)は別件としてソルバ本家一致(実装中)の後に評価する。
- 記録: `--settle-until` は診断ツールの恒久フラグとして残す。blocked応答にstatus・本文長・`cf-ray`を載せる改善(IU-6)は将来の分類に効くので次波候補に積む。

## D-039 UA-CH/outer*整合とRuntime.enable除去後の外部検知実測（2026-12-01、run 46619148797）

- `agent/stealth-uach`（`Emulation.setUserAgentOverride` に `userAgentMetadata` を指紋表から導出、window を screen 1920x1080 に一致）と `agent/runtime-a2`（`evaluate()` から `Runtime.enable` 送信を削除、検知テストをターゲットごとの fresh-tab + HTMLマーカー判定へ）を統合後に製品経路で再実測した。
- **rebrowser `runtimeEnableLeak` は 🟢（green）**。直近の旧実測（run 46218295580）では🔴だった。A/B同時投入のため enable送信除去と fresh-tab化のどちらが効いたかの切り分けはしない（実測値の改善のみ記録する）。
- sannysoft の全セルは passed（HTMLの1行目表は `WebDriver Advanced: passed`）。`blocked_markers` の `present (failed)` は**ページ自身の検知スクリプトのソース文字列**へのマーカー誤照中であり、レンダリング結果の失敗ではない。マーカー照中はスクリプト本文を除外する形で次回調整する。
- scrapingcourse 2件は引き続き `Just a moment...`。D-038の判断どおり指紋だけでは届かず、ソルバ経由(IU-4)が次手。

## D-040 Cloudflare の managed challenge が解けなかった原因: 別プロセスの widget に UA 上書きが届いていなかった（2026-12-03、`fix/cloudflare-frame-tree`）

- 症状: 本家 Scrapling は同じ Chrome for Testing 156 で scrapingcourse の managed challenge を1回の押下で通過するのに、RustScrapling は widget を押すたびに「Verifying you are human」へ戻り、3回で `blocked` になっていた。
- 切り分け: 起動引数を本家と同一にしても、Accept-Language などの送信ヘッダが同一でも、DPR・配色・focus emulation を本家側に足しても結果は変わらなかった。本家のソルバを Playwright の pipe 起動のまま動かし、UA だけを CDP セッションで上書きすると、本家も同じく失敗した。違いは UA 上書きの範囲だった。
- 原因: `Emulation.setUserAgentOverride` は送ったセッションにしか効かない。Turnstile の widget は別サイトの iframe で、Chrome では別プロセス（OOPIF）の別ターゲットになる。ページは `Chrome/156` を名乗り、widget は `HeadlessChrome/156` のままで、挑戦はこの食い違いを拒否していた。Playwright は context の User-Agent を auto-attach で全フレームのセッションへ配る。
- 決定:
  - ページに UA を上書きしたら `Target.setAutoAttach {waitForDebuggerOnStart: true, flatten: true}` を送る。子の iframe は停止状態で attach されるので、同じ上書きを送ってから `Runtime.runIfWaitingForDebugger` で再開する。孫の iframe も同様に扱う。worker は上書きせずにそのまま再開する。
  - 起動引数 `--user-agent` は採らない。全フレームに効くが、Chrome が高エントロピーの UA-CH（`fullVersionList`・`uaFullVersion`）を空にするため、別の不整合になる。
  - headless の既定 UA（呼び出し元の指定なし）では `userAgentMetadata` から `brands` と `fullVersionList` を外し、起動した Chrome 自身の値を使わせる。指紋表の `Google Chrome`・`Not_A Brand;v=24` は Chrome for Testing が持たない組で、実機の `Not:A-Brand;v=8` と食い違っていた。呼び出し元が UA を指定したときは従来どおり表の値を使う。
  - widget の検出は frame tree と `Target.getTargets`（OOPIF）から行い、iframe 要素の箱は `DOM.getFrameOwner` と `DOM.getBoxModel` で測る。iframe は閉じた shadow root の中にあるため、`querySelectorAll('iframe')` では見つからない。
  - 押下前に widget のチェックボックスを待つ処理は入れない。本家と同じく、箱が測れた時点で押す。待たないほうが速く、成功率も同じだった。
- MCP の `browser_fetch` は、挑戦を通過してページが同じ URL を再読込すると、最初の 403 を status として返していた。`take_network` は文書応答を新しい順に並べるので、URL が一致する文書は前から探す。
- 実測（同一 IP、Chrome for Testing 156.0.8078.80、headless）:
  - scrapingcourse の cloudflare-challenge: 修正後 4/4 通過。押下は1回で、所要は約13秒、status 200。修正前は 0/5 で、毎回3回押して `blocked` だった。本家は約17秒で通過した。
  - 回帰試験 `oopif_user_agent_chrome_e2e`（実 Chrome、127.0.0.1 と localhost のみ）: 修正後は通過する。上書きの配布を外すと、iframe に `HeadlessChrome/` が残って失敗する。

## D-041 Chrome は Cloudflare 専用にし、Cloudflare と分かったページは Obscura を飛ばして Chrome で解く（2026-12-03、`feat/cloudflare-chrome-route`）

- 背景: 所有者の決定（2026-12-03）。Cloudflare だけは本家と同じく Chrome を使い、その経路を限界まで最適化する。それ以外は Obscura で取る（`docs/PRINCIPLES.md`）。D-032 の梯子は Obscura の拒否・薄い本文・時間切れ・起動失敗のどれでも Chrome へ切り替えていた。issue #37 では、Cloudflare のページで Obscura が解けないソルバを 30 秒回し、`stage_timeout` になっていた。
- 決定:
  - 梯子が Chrome へ切り替えるのは、Obscura のページが Cloudflare の挑戦（挑戦ページの印、または `cf-mitigated: challenge`）のときと、Obscura が起動できないときだけにする。薄い本文・時間切れ・ナビゲーション失敗・Cloudflare 以外の 403 は Obscura の答えのまま返す。MCP の `ladder_page_reason` と `CaptureFailure::from_backend` も同じ規則にした。
  - `auto` で HTTP 段が Cloudflare の挑戦を受けたら、ブラウザ段は `BrowserBackend::fetch_cloudflare` で Chrome へ直行する（Obscura を起動しない）。
  - 梯子は Cloudflare と分かったホストを 24 時間（最大 4096 件）覚え、その後のページは最初から Chrome で取る。daemon が学習した `browser` 段から入っても Obscura を経由しない。記憶はプロセス内だけで、daemon を再起動すると消える。消えた後の最初の1件は、Obscura が挑戦ページをそのまま返し（ソルバは回さない）、梯子が Chrome へ回す。
  - Chrome が起動できない配置では、`fetch_cloudflare` は Obscura へ戻る。Chrome の無い配置の挙動は変わらない。
  - Chrome のソルバは同じナビゲーションの上で解く（`BrowserClient::get_solving_cloudflare`）。従来は「取得→挑戦なら別タブで開いて解く→もう一度取得」の3回のナビゲーションだった。挑戦が文書に無いページではソルバを呼ばない（検出の 5 秒の待ちを払わない）。Obscura ではソルバを回さない。
  - 解いた後は、ネットワークが静まるまで（最大 5 秒、失敗しても続行）待ってから load と DOMContentLoaded を待つ。本家も解いた後に load を待つ。挑戦が消えて文書が入れ替わる途中で読むと、空のページ（`empty`）を返していた。
  - 本家の一覧に無い `cType`（Stack Overflow の `precursor_interstitial`、2026-12）は、non-interactive と同じく待って解く。本家も検出できないが、Playwright が後でページを読むので結果的に通る。読み込み直後に読むと、挑戦の 403 を返していた。
- 互換影響:
  - CLI でブラウザが起動できないときのエラー種別は `transport` から `unavailable` に変わる（MCP の `browser_unavailable` と同じ意味）。梯子の記録も `reason=error` から `reason=unavailable` に変わる。D-032 の「CLI は起動失敗を `reason=error`」は置き換える。
  - 既定の梯子は薄い本文や時間切れで Chrome へ切り替えなくなる。Chrome で取りたい呼び出し元は `--chrome-path`（MCP は `executable_path`）で固定できる。
  - Cloudflare のホストへの2回目以降の取得では、Obscura を通らずに Chrome が答える。この場合の `protocol` は `CDP; fallback=chrome; reason=blocked` で、`status=` は付かない（Obscura に聞いていないため）。
- 実測（2026-12-03、release ビルド、`auto`、Obscura 0.2.7 と Chrome for Testing 156.0.8078.80、headless、同一 IP）:

  | URL | 結果 | 所要 | 本家（issue #37 の計測） |
  |---|---|---|---|
  | scrapingcourse.com/cloudflare-challenge | 200、62 字 | 13.3 秒 / 14.7 秒 | 18.5 秒 |
  | stackoverflow.com/questions/11227809/... | 200、87,191 字 | 10.3 秒 | 13.8 秒 |
  | www.producthunt.com | 200、3,890 字（Chrome 経由） | 2.0 秒 | 8.6 秒 |
  | example.com | 200、911 字（Obscura のまま） | 0.7 秒 | — |

  変更前の配備版では、上の3件はすべて `stage_timeout`（30 秒）だった。Stack Overflow は、`precursor_interstitial` の対応と解いた後の待ちを入れる前は、403（挑戦ページ）または `empty` で失敗した。
- 試験: `rustscrapling-fetch` の `a_cloudflare_host_goes_straight_to_chrome_after_its_first_challenge`、`a_cloudflare_hint_skips_the_primary`、`without_a_startable_chrome_the_hint_falls_back_to_the_primary`、`auto_sends_an_http_cloudflare_challenge_to_the_cloudflare_engine`（localhost が `cf-mitigated` を返す）、`a_bare_refusal_is_not_sent_to_chrome`、`a_javascript_shell_stays_on_the_primary`、`a_primary_timeout_stays_the_answer`。`rustscrapling-browser` の `an_unlisted_interstitial_type_is_waited_out`。
- 残る限界: Cloudflare ホストの記憶は daemon の再起動で消える（上記のとおり1件目は Obscura を一度通る）。reddit.com は本家も `blocked` で、この変更の対象外。
- 戻し方: `BrowserBackend::fetch_cloudflare`、`cloudflare_challenge`、梯子の `cloudflare_hosts` と `fetch_on_secondary`、`Fetcher::attempt` の `cloudflare` 引数、`BrowserClient::get_solving_cloudflare` と `settle_after_solve`、`detect_cloudflare` の未登録 `cType` 分岐を外し、`ladder_page_reason`・`ladder_error_reason`・MCP の `from_backend` を D-032 の規則に戻す。

## D-042 `RUSTSCRAPLING_PUBLIC_ONLY` で CLI と daemon の取得を公開アドレスに限る（2026-12-03、`feat/public-only`）

- 問題（issue #44）: 内部ネットワーク宛ての制限はネットワークに公開した MCP（D-014・D-024・D-027）にしかなかった。リサーチスタックは検索結果やエージェント由来の URL を CLI と daemon に渡す。Router が確かめるのは最初の URL だけなので、リダイレクトやページ自身の読み込みで 127.0.0.1 の各サービスに届きえた。
- 決定:
  - 環境変数 `RUSTSCRAPLING_PUBLIC_ONLY` を、プロセス全体の切り替えにする。未設定・空・`0`・`false`・`no`・`off` で無効、それ以外の値はすべて有効とする（綴りを誤っても守りが開かない）。
  - HTTP 段: `block_internal_destinations` を立てる。接続時に解決したアドレスを検査して固定するので、リダイレクトの各段も DNS rebinding も同じ検査を通る（D-014・D-023）。環境変数のプロキシは参照しない（`direct`）。プロキシは宛先を自分で解決し、検査したアドレスと接続先が一致しなくなるためである。明示したプロキシは HTTP クライアントが型付きエラーで拒む（D-024）。
  - ブラウザ段: 起動する Obscura と Chrome の通信を、すべて D-027 の guard（loopback のプロキシ）に通す。リダイレクト・サブリソース・ページの `fetch()`・iframe を含む。guard が1件でも拒んだら、取得全体を `invalid_request` で拒む。MCP と同じ扱いで、ほかの段やエンジンでは取り直さない。外部のブラウザに繋ぐ `--cdp-url` は guard を入れられないので拒む。内部アドレスの判定には HTTP 層の `is_internal_address` を使い、二つの経路で判定がずれないようにする。
  - MCP: CLI の `mcp`、`extract`、daemon が抱える MCP の実行部は `block_private` で動く（D-024 の上限も入る）。
  - daemon: `Status` に `public_only` を載せる。切り替えが有効な CLI は、`public_only` でない daemon に要求を渡さず、自分で（守りを入れて）取得する。セッション操作は daemon にしか無いので、型付きエラーで拒む。古い daemon の応答に `public_only` が無いときは `false` と読む。
- 互換影響: 変数を設定しない限り挙動は変わらない。`Status` の JSON に `public_only` が増える。`DaemonConfig` に `public_only` が増える（構造体リテラルで作る呼び出し元は欄を足す）。
- 試験: `crates/rustscrapling-cli/tests/public_only.rs`。HTTP 段とブラウザ段（Obscura）がどちらも loopback を拒み、切り替えを外すと同じページを取れること。`--cdp-url` を拒むこと。切り替えの無い daemon には要求を渡さないこと。切り替えのある daemon は `status` で `public_only: true` を返し、自分でも拒むこと。値の解釈は `policy::tests`。
- 配備: リサーチスタックでは daemon の unit と Router が起動する CLI の両方に `RUSTSCRAPLING_PUBLIC_ONLY=1` を設定する。
- 戻し方: `crates/rustscrapling-cli/src/policy.rs` とその呼び出し、`CdpBackend::public_only`、`Status::public_only`・`DaemonConfig::public_only` を外す。

## D-043 ページのネットワーク記録を常駐タスクで集め、Cloudflare を解いた後はページが落ち着くまで待つ（2026-12-03、`fix/cloudflare-reused-tab-status`）

- 問題: 再配備後、daemon の Chrome タブで別のページを取った後に Stack Overflow を取ると、Cloudflare を解けていても状態コードが challenge の 403 になるか、本文が 476 バイトになった。原因は二つあった。
  - ネットワーク記録はページを読むときに broadcast の受信口（容量 4096 件）からまとめて読み出していた。Cloudflare を解く数秒のあいだ誰も読まないので、重いページでは受信口が溢れた。読み出しは溢れ（`Lagged`）で止まり、状態コードを持つ最終文書の応答を取り逃した。状態コードは challenge の 403 のまま残った。
  - 解いた直後のリダイレクトが着く前にページを読んでいた。
- 決定:
  - ネットワーク記録を集める作業を、ページを開いたときに起こす常駐タスク（`spawn_network_feed`）に移す。タスクはページが生きているあいだ受信口を読み続け、溢れても読み続ける。ページを読むときは、届いた分をタスクが読み終えるまで最大 200 ms 待つ。各ナビゲーションの待機ループとページ読み出し時の読み出しは削った。
  - `settle_after_solve` の最後に、URL と本文の長さが 300 ms おきに2回続けて変わらなくなるまで待つ処理を足す。上限は 10 秒で、上限に達したらその時点の内容を返す。
- 証拠: 実 Chrome 156 で、同じタブを使い回して scrapingcourse の Cloudflare ページ、Stack Overflow の質問2件、同じページを再度、の順に5件取った。修正前は2件目以降で 403 か 476 バイトだった。修正後は全件が状態 200 で、本文は Stack Overflow が 1.5〜1.8 MB、scrapingcourse が 4298 バイトだった。`cargo test --workspace` は 973 件成功、Chrome を使う ignored 試験は 24 件成功した。
- 互換影響: 公開 API は変わらない。`capture_network` を立てたページごとにタスクが一つ増える。
- 戻し方: `spawn_network_feed` と `NetworkFeed` を外し、`observe_network` の呼び出しを戻す。`settle_after_solve` の安定待ちを外す。
## D-044 自動の段階上げで Headed 段を使うのは Cloudflare の challenge を見たときだけにする（2026-12-04、`fix/headed-only-for-cloudflare`）

- 問題: 自動の段階上げ（Http → Browser → Headed）は、Browser 段が失敗するとページの種類を問わず Headed 段へ上がっていた。Obscura には headed がないので、Headed 段は窓つきの Chrome を起こす。D-041 で Chrome は Cloudflare 専用と決めたのに、Cloudflare でない拒否や起動失敗でも Chrome が立っていた。リサーチスタックの daemon は利用者のデスクトップの `DISPLAY` を引き継ぐので、取得のたびに窓が開きうる。daemon で Chrome が2つ立ち、タスク数が増えていた原因もこれだった。
- 決定: 自動の段階上げはそれまでの段で Cloudflare の challenge を見たときだけ Headed 段を試す。薄いページがすでに手元にあるときは、これまでどおり Headed 段を試さない。学習した段が Headed のときや、利用者が Headed 段を指定したときは変わらない。
- 試験: `crates/rustscrapling-fetch/tests/content_acceptance.rs` の `only_a_cloudflare_challenge_opens_a_headed_window` と `a_browser_that_cannot_start_is_named_in_the_refusal`。Cloudflare でない 403 では Browser 段だけを試し、Cloudflare の challenge では Browser 段のあとに Headed 段を試すこと。どちらも修正前のコードでは失敗した。
- 互換影響: Cloudflare でないページで Browser 段が失敗したとき、Headed 段は試さずに最初の型付きエラーを返す。
- 戻し方: `Fetcher::fetch` の段の選択で、Headed 段の条件から `!cloudflare` を外す。

## D-045 二つ目のエンジンが challenge を越えたページは、本文が短くても一つ目の challenge ページより優先する（2026-12-04、`fix/ladder-prefers-cleared-challenge`）

- 問題: daemon を再起動した直後、学習済みの段が `browser` のホストへの最初の Cloudflare 取得が 403（`source_refused`）になった。2回目からは成功した。daemon を通さない `rustscrapling fetch` でも同じ失敗が毎回起きた。
- 原因: 再起動で「Cloudflare だったホスト」の記憶（メモリ上、D-041）が消える。学習済みの段は SQLite に残るので、要求は `BrowserLadder::fetch` に入る。Obscura が challenge ページ（403）を返し、Chrome が challenge を越えたページ（200）を返す。ここで `ladder_page_improves` は、Chrome のページが使える分量（`MIN_USEFUL_TEXT`）に足りず、見える文字も challenge ページより少ないと判断した。そのため Obscura の 403 が返っていた。scrapingcourse の検証ページのように、challenge の裏のページは短いことがある。
- 決定: 一つ目のページが拒否（403・429・challenge）で、二つ目のページが拒否でなければ、二つ目を採る。短すぎるページかどうかは、これまでどおり取得の方針（`content_defect`）が判断する。MCP の段階上げも同じ関数を使うので、同じ扱いになる。
- 証拠: 修正前のリリースビルドでは作業用の状態ファイルで daemon を再起動したあとの1回目が 403 だった。`rustscrapling fetch` も 403 だった。修正後はどちらも状態 200 になった。`cargo test --workspace` は 975 件成功した。追加した試験2件（`a_short_page_behind_a_cleared_challenge_replaces_the_interstitial` と `ladder_page_improves` の検査）は、修正前のコードで失敗した。
- 戻し方: `ladder_page_improves` から、拒否を越えたページを採る条件を外す。

## D-046 描画の完了は、読み込んだ同じページの上で待つ（2026-12-04、`integrate/gemini-prs`）

- 問題（issue #38）: `auto` のブラウザ段は JavaScript の描画を待たずに薄い本文を返していた。`network_idle`・`wait`・`wait_selector` を指定する口もなかった。#63 はこれを CLI 側で作り直していたが、薄いページを見つけると新しいタブで同じ URL をもう一度読み込んでいた。待機を指定すると Cloudflare を解く経路も通らなかった。
- 決定:
  - `BrowserGetOptions` に `wait`（`PageWait`）を足す。読み込み、Cloudflare を解いた後の安定待ち（D-043）、待機の順に、同じタブで処理する。network idle は最大 8 秒で打ち切り、そのときのページを読む。`wait_selector` の上限は上流のページ期限と同じ 30 秒で、超えたら型付きの `Timeout` にする。
  - 待機の指定がないときは、描画後の見える文字（`innerText` の空白を除いた長さ）が 120 字未満のページだけ network idle を待つ。Cloudflare の challenge ページは待たない。challenge を越えられるエンジンへ早く渡すためである。文字数は `Runtime.evaluate` で読む。`Runtime.enable` は使わない（D-007）。
  - CLI の `auto`・`fetch`・`stealth` に `--network-idle`・`--wait`・`--wait-selector` を足す。HTTP 段だけのコマンドでは型付きエラーで拒む。daemon の要求には載らないので、指定したときは daemon を通さずに取得する。
- 試験: `crates/rustscrapling-browser/tests/page_wait_chrome_e2e.rs`（実 Chrome、localhost）。読み込み後に `fetch` で描画するページが1回のナビゲーションで描画後の本文になること。要求を出さずに要素を足すページで、`wait_selector` がその要素を待つこと。どちらも待機を外したコードでは失敗した。
- 互換影響: 薄いページの取得が最大 8 秒遅くなることがある。
- 戻し方: `get_on_default_page` から `wait_after_load` の呼び出しを外す。

## D-047 ブラウザ段はプロセスのプールで並列にし、メモリが増えたブラウザは要求の合間に入れ替える（2026-12-04、`perf/browser-pool`）

- 問題:
  - issue #41: daemon のブラウザ段は1つのブラウザを取得の間ずっと握るので、並列の要求が順番待ちになっていた。
  - issue #43: 常駐の Obscura は重いページの後もメモリを返さず 1GB 前後まで増えた。
  - #51 は1つのブラウザの中でタブを並列にする形だった。この形では、public-only（D-042）の拒否記録がブラウザ単位なので、並列のタブのあいだで取り違える。違反した要求が成功し、違反していない要求が落ちる。
- 決定:
  - エンジンごとに、headless のブラウザを最大 N 個のプールにする。要求はセマフォで空きを待ち、起動済みで空いているブラウザを優先して使う。足りないときだけ新しいプロセスを起こす。1つのブラウザは今までどおり1つのタブで直列に取得する。guard（D-027・D-042）もブラウザごとに持つので、拒否は原因の要求に帰属する。
  - N の既定は CLI で 1、daemon で 3。`RUSTSCRAPLING_BROWSER_POOL`（1〜8）で変えられる。headed の窓は1つのまま。
  - ブラウザを貸す時点で、そのブラウザと子プロセスのメモリ（PSS の合計）が上限を超えていたら、終了させて起動し直す。既定の上限は 768MB で、`RUSTSCRAPLING_BROWSER_RECYCLE_MB` で変えられる。入れ替えはそのブラウザで処理中の要求がないときにだけ起きる。RSS の合計は使わない。Chrome のプロセスはページの大半を共有するので、RSS では同じページを何度も数える。実測では、1つのブラウザで RSS の合計が 750MB、PSS の合計が 246MB だった。
- 試験: `browser_adapter` の実 Chrome 試験（ignored）。3件の要求を同時に送り、localhost のサーバーで同時に処理中の数を数える。N=1 では 1、N=3 では 3 になること。上限を 1 バイトにすると、次の要求の前にブラウザが別のプロセスへ入れ替わり、元のプロセスが終了すること。上限未満なら入れ替わらないこと。子プロセスのメモリを数えることは単体試験で確かめる。
- 互換影響: daemon は最大で Obscura と Chrome を3つずつ起動しうる。Chrome は Cloudflare のページでしか起動しない（D-041）。
- 戻し方: `set_default_pool_size` の呼び出しを外すと、daemon も1つのブラウザに戻る。
## D-048 薄いページかどうかは返す本文の量で判断し、ブラウザでは本文が出るまで待つ（2026-12-04、`fix/wait-for-main-content`）

- 問題: 50 URL の比較で、note.com と mercari が本文なしで失敗していた。上流はどちらも取れていた。
  - note.com の HTTP の本文は、見える文字がちょうど 202 字で、薄さのしきい値 200 字をわずかに超えていた。そのうち 189 字は `<title>`・ナビ・フッターで、本文として返す部分は 13 字だった。HTTP の結果がそのまま返っていた。
  - ブラウザで読んでも、D-046 の自動待機はページ全体の文字数で薄さを測っていたので、ナビの文字で 120 字を超えて待たなかった。Obscura は、アプリのデータ要求が届く前に network idle と判断する。また Obscura は `Runtime.evaluate` の数値を浮動小数（`1505.0`）で返すので、整数として読むと値がなく、薄くないと扱っていた。
- 決定:
  - HTTP 段の薄さの判定（`MIN_USEFUL_TEXT`）には、抽出器がナビ・ヘッダー・フッター・head を除いて数えた本文の文字数（`ExtractionStats::page_chars`）を使う。見える文字が 2,000 字以上のページは抽出せずに薄くないと判断する。
  - 待機の指定がないとき、ブラウザでは `<main>`（なければ `<body>`）の描画後の文字数を測る。120 字未満なら、300 ミリ秒ごとに測り直し、120 字に届くまで最大 8 秒待つ。network idle は待たない。`Runtime.evaluate` の数値は浮動小数として読む。
- 証拠: 修正後の `auto` で、note.com は本文 1,906 字（markdown 14,287 字）、mercari は 454 字になった。修正前はどちらも失敗だった。quotes.toscrape.com/js/ と example.com の結果は変わらない。上流も取れない reddit・nowsecure・g2 は変わらない。
- 試験: `content_acceptance.rs` の `menus_and_footers_do_not_make_an_empty_app_page_look_rendered` と、`page_wait_chrome_e2e.rs` の `an_empty_main_region_is_waited_for_even_behind_long_navigation`。どちらも修正前のコードでは失敗した。
- 互換影響: 本文が薄い JavaScript のページは、HTTP の結果を返さずにブラウザ段へ上がり、最大 8 秒待つ。
- 戻し方: `content_text_len` を `visible_text_len` に戻し、`wait_after_load` の本文待ちを外す。

## D-049 Chrome が越えた Cloudflare の clearance を、同じ UA の HTTP で再利用する（2026-12-04、`feat/clearance-reuse`）

- 問題:
  - Cloudflare のホストは challenge を一度越えた後もページごとに Chrome を開いていた（D-041）。scrapingcourse.com の challenge ページでは、daemon の2回目以降でも1件あたり約 5.8 秒かかった。
  - #70（issue #65）は再利用の形を示したが、レビューで次の欠陥が見つかった。Chrome の UA を渡していない。Cookie をレスポンスヘッダで受け渡している。リダイレクト先のホストの Cookie を元のホストへ送る。`__cf_bm` やログイン Cookie まで取り込む。値を Debug に出す。
- 実測: Headed の Chrome が challenge を越えた後、その `cf_clearance` と Chrome の `navigator.userAgent` を付けて HTTP クライアント（wreq）で取り直すと、200 で同じページが返った。UA を既定のままにすると 403 の challenge になった。TLS の指紋の違いはこのサイトでは拒否の理由にならなかった。
- 決定:
  - 起動した Chrome（`--cdp-url` で接続したブラウザは除く）が 2xx のページを読んだら、そのページに送られる `cf_clearance` だけを取り出す。発行先の UA として、同じタブの `navigator.userAgent` を一緒に持つ。Cloudflare は `cf_clearance` を Partitioned で発行するので、partition がページ自身のサイトのものは取り、別のサイトのものは取らない。
  - 受け渡しは `FetchResponse.clearance` という型付きの欄で行う。この欄は serialize しない。Fetcher が受け取った時点で応答から外すので、呼び出し側には渡らない。値はメモリにだけ置き、ファイルにもログにも出さない。Debug 出力にも値を出さない。
  - Auto の取得では適用できる clearance があれば最初に HTTP で再送する。Cookie の照合は RFC 6265 の domain・path・Secure と期限に従う。呼び出し側が Cookie や User-Agent を指定した要求と、GET 以外の要求には付けない。
  - 再送が challenge、取得の失敗、またはブラウザが読んだ本文より明らかに薄いスクリプト付きのページ（描画が要るページ）だったら、clearance を捨ててラダーに戻る。一度通った clearance が断られたのは期限切れなので、捨てるだけにする。新しい clearance が最初の再送で断られたら、そのホストを1時間ブラウザだけにする。送信元の IP が変わるプロキシで、毎回の再送が無駄になるのを防ぐためである。
  - daemon が覚えた段は、Fetcher にその段だけを指定するのでなく、その段から始める Auto として渡す（`Fetcher::fetch_from`）。これで daemon でも再送が働く。
  - 学習した段が Headed のときは、Cloudflare を見たものとしてラダーを始める。Headed を学ぶのは Cloudflare のホストだけ（D-044）だが、これまでは Headed から始まるラダーが Headed を飛ばして失敗していた。
- 試験: clearance の単体試験（取り出す Cookie の範囲、partition、期限、呼び出し側の指定を上書きしないこと、Debug に値が出ないこと、断られたときの扱い）。`fetch/tests/clearance_replay.rs` では、Cookie と UA を確かめる localhost のサーバーで次を確かめる。2回目から HTTP で取れること。clearance が替わったら Chrome で取り直し、その後また HTTP に戻ること。短いページも再送で取れること。描画が要るページは再送を続けないこと。public-only の guard が再送も拒むこと。実サイトでは、scratch の daemon で1回目 14.3 秒（Chrome）、2〜5回目 0.27〜0.85 秒（HTTP）だった。
- 互換影響: 成功した応答の `tier` は Cloudflare のホストでも `http` になりうる。
- 戻し方: `Fetcher::fetch_auto` の先頭にある `replay_clearance` の呼び出しを外す。

## D-050 daemon がブラウザ段で覚えたホストは、再起動の直後と 10 分ごとに HTTP から試し直す（2026-12-04、`fix/daemon-reprobe`）

- 問題（issue #42）:
  - daemon は auto で取れた段をホスト単位で 24 時間覚え（`daemon_learning`）、期限内はその段から始めていた。安い段は覚えた段で失敗したときしか試さなかった。
  - 一時的な誤判定や、その後の修正で HTTP で取れるようになったホストも、覚えた間はブラウザのままだった。2026-12-04 の配備直後、www.reddit.com は browser と覚えたまま毎回 30 秒で時間切れになった。同じビルドを daemon なしで動かすと、HTTP で 1 秒未満に本文が取れた。
  - `learning stats` は `tier_learning` 表だけを読み、daemon の学習は見えなかった。
- 決定:
  - 覚えた段が HTTP 以外のホストは、最後に HTTP から試してから 10 分たっていれば、次の auto の要求を HTTP から始まるラダーで処理する（`Fetcher::fetch_from`、D-049）。ラダーの途中で上の段へ上がれるので、本当にブラウザが要るページは今までどおり取れる。試し直しにかかるのは、そのページへの HTTP 要求 1 回ぶんである。
  - 試し直しの時刻はメモリにだけ置く。再起動で読み込んだ学習はまだ試していない扱いにするので、再起動後の最初の要求で試し直す。
  - 試し直す時刻は覚えた段で成功しても先へ延ばさない。延ばすと、成功が続くホストは試し直されない。
  - `learning stats --db <daemon の sqlite>` は、daemon の学習を `daemon_routes`（ホストごとの段と残り秒数）として一緒に出す。
- 試験: `daemon/tests/reprobe.rs`。ブラウザでしか取れないページを返す backend で次を確かめる。新しく覚えた段は次の要求でそのまま使うこと。再起動の後は最初の要求を HTTP から始め、その次の要求は覚えた段に戻ること。`learned_routes` が daemon の学習を返すこと。実データでは、本番の学習（reddit が browser）を写した scratch の daemon で、reddit が 1.1 秒（HTTP）で取れ、学習が http に変わった。
- 互換影響: ブラウザ段のホストでは 10 分に 1 回、HTTP の要求が 1 回増える。
- 戻し方: `REPROBE_INTERVAL` の判定を外し、覚えた段をそのまま使う。

## D-051 HTTP クライアントは自分では referer を付けない。本家の Google の referer は本家互換の Fetcher だけが付ける（2026-12-04、`fix/auto-no-google-referer`）

- 問題: #75 で取り込んだ #61 は `stealthy_headers` のときに HTTP クライアントのすべての要求へ `Referer: https://www.google.com/` を付けた。本家 v0.5 の静的取得と同じ値だが、auto・`get`・daemon の HTTP 段にも付くようになった。配備後の 50 件の比較で、前回まで HTTP で取れていた www.nytimes.com が 403 になった。同じ指紋で比べると、referer なしの旧版と同じサイトの referer では 200、Google の referer では 403 だった。指紋を `chrome_147` に戻しても 403 のままで、指紋は原因ではなかった。
- 決定:
  - `HttpClient` は referer を付けない。呼び出し側が指定した referer はそのまま送る。
  - 本家互換の `Fetcher`（`FetcherConfig`、`extract get` などの経路）は、本家どおり Google の referer を付ける。
  - auto・`get`・daemon の HTTP 段は #75 より前と同じく referer なしで送る。
- 試験: `http/src/lib.rs` の `default_options_use_upstream_chrome_and_add_no_referer`、`http/tests/fingerprint_headers.rs` の `the_direct_client_uses_the_configured_profile_headers`（referer がないこと）。本家互換の経路は `the_fetcher_sends_the_upstream_navigation_headers` と `upstream_fetcher_parity.rs` で Google の referer を確かめ続ける。実サイトでは、nytimes が auto で 0.9 秒（HTTP、4401 文字）に戻った。
- 戻し方: `HttpClient::request` の中で、`stealthy_headers` のときに `STEALTH_REFERER` を足す処理を戻す。
## D-052 clearance の再送で比べる本文の量はページごとに記録し、描画が要るページはブラウザから取り直す（D-049 の修正、2026-12-04、`fix/clearance-per-page`）

- 問題: D-049 は、ブラウザが読んだ本文の量を clearance ごとに 1 つだけ記録した。同じホストの別のページの再送もその値と比べていた。scrapingcourse.com では、challenge ページ（55 文字）を読んだ後、`/javascript-rendering` の描画前のシェル（49 文字）を HTTP の再送で採り、本文の足りないページを成功として返した。配備後の 50 件の比較で見つかった。
- 決定:
  - ブラウザが読んだ本文の量は、ページ（フラグメントを除いた URL）ごとに記録する。再送したページは、そのページの値があればそれと比べ、なければ通常のしきい値（`MIN_USEFUL_TEXT`）と比べる。
  - 再送が描画の要るページだったときは、clearance を捨てない。clearance は通っており、要るのはブラウザだからである。
  - 再送でページが取れなかったときは、ラダーをブラウザ段から始め、Cloudflare を見たものとして扱う。clearance なしの HTTP は challenge を受けるだけだからである。
  - 再送の答えが 404 のような確定した非 2xx なら、ラダーと同じくその答えを返す。
- 試験: `fetch/tests/clearance_replay.rs` の `a_short_page_does_not_vouch_for_another_page_of_the_host`。値をホストで共有する形に戻すと落ちることを確かめた。`a_page_the_browser_had_to_render_is_still_read_by_the_browser` は、描画の要るページでも HTTP の要求が再送の 1 回だけで、clearance なしの HTTP を繰り返さないことを確かめる。実サイトでは、challenge ページの後の `/javascript-rendering` がブラウザで 313 文字になり、challenge ページは続けて HTTP の 0.3 秒で取れた。
- 互換影響: 描画の要る Cloudflare のページはページごとに再送 1 回ぶん（0.3 秒前後）遅くなる。

## D-053 起動した Chrome は所有者のスレッドと一緒に終わり、所有者の cgroup に留まる（2026-12-04、`fix/chrome-dies-with-owner`）

- 問題: Chrome は `kill_on_drop` だけで止めていた。所有者が正常に巻き戻らないとき（試験バイナリが client を持ったまま終わる、呼び出し側の timeout、異常終了）は、Chrome が丸ごと残った。手元では `cargo test` のたびに 1 組（約 1.3 GB）が残り、6 組が数時間動き続けていた。さらにセッションの D-Bus があると、Chrome は起動の約 70 ms 後に自分を `app-org.chromium.Chromium-<pid>.scope` へ移す。本番の daemon の Chrome もサービスの cgroup の外にいたため、`MemoryMax=4G` は Chrome を数えず、サービスを止めても Chrome は止まらなかった。
- 決定:
  - Chrome にも Obscura と同じ `PR_SET_PDEATHSIG`（`die_with_parent`）を付ける。起動したスレッドが終わると、カーネルが Chrome を止める。本体が止まれば子プロセスも数秒で終わることを確かめた。
  - Chrome には `DBUS_SESSION_BUS_ADDRESS=disabled:` を渡し、セッションの D-Bus を使わせない。`--password-store=basic` なので D-Bus は要らない。Chrome は呼び出し元の cgroup に留まる。
- 試験: `browser/tests/chrome_lifetime_e2e.rs`（実 Chrome、`--ignored`）。`chrome_does_not_outlive_the_thread_that_launched_it` は、client を捨てずにスレッドを終え、CDP のポートが閉じることを確かめる。`chrome_stays_in_the_cgroup_of_its_owner` は、生きたセッションバスの下で Chrome の cgroup が試験プロセスと同じことを確かめる。どちらも修正前は落ちた。browser クレートの試験は `--include-ignored` で 34 本すべて通り、終了後に残った Chrome は 0 だった。
- 互換影響: Chrome は D-Bus を使う機能（キーリング、通知、メディアキー）を使えない。取得には使っていない。

## D-054 head で Turnstile を読み込むだけのページでも、ブラウザは本文が出るまで待つ（D-048 の修正、2026-12-04、`fix/embedded-turnstile-waits-for-content`）

- 問題: D-048 の本文待ちは、Cloudflare の challenge を見たページでは待たない。この判定に `detect_cloudflare` の結果をそのまま使っていたため、`<head>` で Turnstile の `api.js` を読み込むだけの通常のページ（`Embedded`）でも待ちを飛ばしていた。scrapingcourse.com の `/javascript-rendering` は、`<main>` の本文が 49 字の時点で Obscura から読まれ、商品のないシェル（markdown 115 字）が成功として返った。Cloudflare が Obscura に challenge を出さない日は、Chrome にも上がらず、毎回この結果になった。
- 決定: 本文待ちを飛ばすのは、待機画面型の challenge（`NonInteractive`・`Managed`・`Interactive`）を見たときだけにする。`Embedded` のページは通常のページとして本文を待つ。
- 試験: `browser/tests/page_wait_chrome_e2e.rs` の `a_page_that_only_loads_turnstile_is_still_waited_for`。修正前は落ちた。実サイトでは、修正後の `auto` が Obscura だけで markdown 2,495 字を 5〜7 秒で取れた（修正前は 115 字、約 2 秒）。
- 互換影響: Turnstile を読み込む薄いページは、最大 8 秒の本文待ちが入る。

## D-055 challenge を越えた先のページが head で Turnstile を読み込むだけなら、解除済みと見なす（2026-12-04、`fix/turnstile-landing-counts-as-cleared`）

- 問題: widget を押した後の解除判定（`challenge_cleared`）は、`detect_cloudflare` が何かを返す間は解除されていないと見なしていた。scrapingcourse.com の着地ページは `<head>` で Turnstile の `api.js` を読み込むので `Embedded` と判定され、毎回 10 秒の解除待ちを上限まで使った。冷えた状態の取得は約 22 秒かかり、本家（18.5 秒）より遅く、比較では 30 秒の制限に当たることがあった。
- 決定: 解除判定でも、challenge の検出（`detect_in_window`）と同じ規則を使う。`Embedded` は challenge-platform の iframe があるときだけ challenge と見なす。
- 試験: `browser/tests/cloudflare_solver_mock.rs` の `a_landing_page_that_loads_turnstile_ends_the_clear_wait`。修正前は 10.3 秒かかって落ちた。mock は解除後に widget の iframe を frame tree から外すようにした。実サイトの冷えた状態の取得は 3 回で 13.7・14.1・23.8 秒になった（修正前は 3 回とも約 22 秒）。
- 残り: 解除後のページは本文が短いので、D-048 の本文待ちで 8 秒待つ。描画の要るページを取りこぼさないため、この待ちは残す。

## D-056 challenge を解いた後のページは、静かになった時点で本文待ちを終える（D-048 の修正、2026-12-04、`perf/solved-page-quiet-exit`）

- 問題: D-048 の本文待ちは `<main>` の本文が 120 字に届くまで最大 8 秒待つ。Cloudflare の challenge を越えた先のページは短いことが多く（scrapingcourse.com の着地ページは 121 字の markdown）、解いた後に毎回 8 秒待っていた。D-055 の後も、冷えた状態の取得は約 14 秒のうち 8 秒をこの待ちに使っていた。
- 決定:
  - Chrome が待機画面型の challenge を解いて着いたページでは、本文待ちの間にページの静けさも測る。実行中の要求がなく、Network のイベントも本文の変化も 2 秒続かなければ、待ちを終える。
  - 要求が実行中の間は静かと見なさない。応答の遅い XHR を待ってから本文を読む。
  - Obscura のページと、challenge を解いていないページは従来どおり最大 8 秒待つ。Obscura はアプリのデータ要求が届く前に idle と報告するからである（D-048）。`Embedded` だけのページも解いたことにしない。
- 試験: `browser/src/lib.rs` の `solved_page_wait_tests`（実 Chrome、`--ignored`）。`a_still_page_after_a_solve_ends_the_content_wait_early` は、静かな短いページで 4 秒未満に終わり、解いていなければ 8 秒待つことを確かめる。`a_request_in_flight_after_a_solve_is_still_waited_for` は、ロードの 1 秒後に出て 2.5 秒かかる要求の結果を読むことを確かめる。静けさの判定を外すと前者が、実行中の要求の扱いを外すと後者が落ちた。実サイトの冷えた取得は 3 回で 7.6・8.8・9.5 秒になった（D-055 の後は約 14 秒、本家は 18.5 秒）。
- 互換影響: challenge を解いた後で、ロードから 2 秒以上たってから要求を出すページは、その結果を待たずに読む。

## D-057 ページの監視は、子ターゲットの離脱では止めない（2026-12-04、`fix/monitor-survives-child-detach`）

- 問題: ページの監視タスク（`spawn_monitor`）は、自分のセッションに届いた `Target.detachedFromTarget` で終わっていた。このイベントは子（別プロセスの iframe や worker）が離れたときに届く。サイトをまたぐ移動ではたいてい届く。ページ自身の離脱は親のセッションに届くので、この行は子の離脱で監視を止めるだけだった。監視が止まると、そのタブは lifecycle を受け取らない。プロキシ認証のために止めた要求（`Fetch.requestPaused`）にも応答しない。配備中の daemon では、Chrome の既定タブで medium.com を開いた後に scrapingcourse.com の challenge を解くと、widget を押した後の `networkIdle` 待ちが 30 秒の制限まで終わらなかった。比較の実行で cloudflare-challenge だけが落ちていた原因はこれである。
- 決定: 監視を終えるのは、`Inspector.detached` と、params の `sessionId` がこのページのセッションである `Target.detachedFromTarget` だけにする。子の離脱は無視する。
- 試験: `browser/tests/page_monitor_child_detach.rs`。`a_child_target_detaching_does_not_stop_the_page_monitor` は、修正前は 5 秒の待ちで落ちた。`the_page_detaching_stops_the_page_monitor` は、ページ自身の離脱の判定を外すと落ちた。実サイトでは、修正前は medium.com、javascript-rendering、cloudflare-challenge の順の取得で 3 件目が 30 秒で落ちた。修正後は 13.2 秒で着地ページの本文を取れた。

## D-058 challenge を解いた後の load 待ちは 3 秒までにし、その後は構文解析の完了で進む（D-057 の続き、2026-12-04、`fix/solver-load-grace`）

- 問題: D-057 でページの監視が止まらなくなると、Cloudflare の solver の load 待ちが本当に `load` を待つようになった。それまでは、challenge の iframe が外れた時点で監視が止まり、残った古い `load` で待ちがすぐ終わっていた。stackoverflow.com の質問ページは、解いた後 25 秒を過ぎても `load` が来ない（`readyState` は `interactive` のまま）。そのため 30 秒の取得が時間切れになった。比較の実行（run11）で見つかり、作業用 daemon では 5 回中 2 回落ちた。
- 決定: solver の load 待ち（`page_stability`、`settle_after_solve`、待機画面型の challenge の待ち）は、`load` を最大 3 秒（`LOAD_GRACE_MS`）待つ。来なければ `DOMContentLoaded` で進む。`settle_after_solve` の URL と文書サイズを比べるループは、`DOMContentLoaded` だけを待つ。本文の描画が遅いページは、D-056 の本文待ちが受け持つ。
- 試験: `browser/tests/cloudflare_solver_mock.rs` の `a_landing_page_without_a_load_event_is_read_once_parsed`。修正前は 30 秒かかって落ちた。実サイトでは、作業用 daemon で scrapingcourse.com の cloudflare-challenge と stackoverflow.com を 3 回ずつ取り、6 回とも通った（9.4〜19.5 秒）。
- 互換影響: D-057 の前の版より 1〜2 秒遅い（同じ条件で 8.3〜16.7 秒）。前の版は古い lifecycle で待ちを素通りしていた。解いた後の network idle 待ち（最大 5 秒）が、今は実際に待つようになったことが大きい。

## D-059 Cloudflare の冷えた取得から固定待ちを外し、CDP イベント駆動・静けさ判定の絞り込み・条件付き Chrome 先回り起動で中央値 6 秒前後へ短縮する（#92、2026-12-04、`perf/cloudflare-cold-6s`）

- 問題: D-058 の時点で、冷えた状態の Cloudflare 取得は `scrapingcourse.com/cloudflare-challenge` で 12.39〜17.98 秒（中央値 13.04 秒、5 回計測）、`stackoverflow.com` で 11.75〜24.28 秒（中央値 14.44 秒、5 回計測）かかっていた。CDP トレースで内訳を測ると、解除後に `networkIdle`（最大 5 秒、`stackoverflow.com` では常に上限）、`load` 猶予（最大 3 秒）、300 ms 間隔の全 DOM 比較ループ、2 秒の静けさ待ち（しかも `Image`/`Script` や 204 のテレメトリ要求 `google-analytics.com/g/collect`・`/cdn-cgi/rum` で繰り返しリセット）、不要な `Network.getResponseBody` 連続取得、`DOM.getDocument(depth=-1, pierce=true)` の全木走査、30 件超の広告 iframe への直列 UA 上書き、冷えた Chrome 起動が積み重なっていた。
- 決定:
  - `PageMonitor` にメインフレームの遷移状態（`NavigationState::{Idle, CrossDocument { from_loader }}`）、フレーム・ターゲット着脱の通知、最新の遷移先 URL、適用済み UA を持たせ、`locate_widget`・`wait_for_non_interactive`・`wait_for_challenge_clear`・`settle_after_solve` を CDP イベント起床（フォールバック周期付き）へ置き換える。`Page.frameStartedNavigating` の同一文書遷移（`sameDocument` / `historySameDocument`）では遷移中フラグを立てず、`Page.navigatedWithinDocument` で必ず解除し、直前文書の `from_loader` と同じ `loaderId` を持つ遅い `DOMContentLoaded`/`load` では新遷移のフラグを早く下ろさない（実 Chrome 156 でも `history.pushState`/`replaceState` で `navigatedWithinDocument` + `frameStoppedLoading` を確認）。`wait_for_non_interactive` は同一 `loaderId` 上の連続 `DOM.getOuterHTML` を 100 ms 間隔に抑える。
  - `press_widget` 後・再試行時・`settle_after_solve` の固定 `networkIdle` / `load` 猶予と全 HTML 長比較ループを廃止し、`wait_for_parsed`（遷移確定 + `DOMContentLoaded` / `readyState` 完了）と `NetworkCapture` の文書ステータス（3xx および 1.5 秒以内の過渡 403/503 リダイレクト片）の完了確認に統合する。`settle_after_solve` 内の `wait_for_parsed` が予算超過で `Timeout` した場合は D-058 と揃えて `Ok(())` へ落とし、解析済みの文書を読む。`solve_detected_cloudflare` は初回の重複 DOM 読みを省き、初回が `Embedded` かつ challenge-platform の iframe が無い場合は D-041・D-054・D-055 と同じく通常ページとみなして即座に `Ok(())` で返す（5 秒の検出窓を払わない）。
  - 解決後ページの静けさ判定（`Stillness`）は、初期本文長（`Option<u64>`）を引き継ぎ、本文長取得失敗（`None`、文書入れ替え中のコンテキスト破棄など）は「不明・活動中」として待ちを続ける（`u64::MAX` にフォールバックしない）。追跡対象はデータ要求（`Document`/`XHR`/`Fetch`/`EventSource`）に加えて進行中の `Script`/`Stylesheet` とし、`NetworkCapture` が保持する `DOMContentLoaded` 前からの進行中要求も引き継ぐ（主フレームの `Page.frameNavigated` で前文書の進行中一覧はクリア）。`Image`/`Font`/`Ping`・完了した `Stylesheet`・単一 tick 内で完結した静的 `Script`・空応答（204/205/304・`Content-Length: 0`・0 バイト完了）では静けさ時計を戻さない一方、進行中だった非空 `Script` が完了したときは時計を戻して後続の XHR 描画を待つ（`SOLVED_PAGE_QUIET=1.2s`、100 ms 間隔）。
  - `outer_html_once` の `DOM.getDocument` を `depth: 0, pierce: false` に変更し（`DOM.getOuterHTML(includeShadowDOM)` が open shadow DOM の展開を担う）、CLI 取得では `capture_network_bodies: false` で使わない応答本文取得を省く。`override_child_frames` の子ターゲット再開は並列化し、既定 URL / UA 読み取りは監視値があれば `Page.getFrameTree` / `Runtime.evaluate` を省く。
  - D-041（Chrome は Cloudflare のときだけ）と軽さを守るため、daemon の永続化表 `daemon_learning` に `cloudflare` 列（既存 DB は `ALTER TABLE` で移行）を追加し、Cloudflare で Chrome を使ったホスト（`fallback=chrome; reason=blocked` または `Headed`、D-049 の HTTP clearance 再送時も維持）を 1 件以上覚えているときだけ `daemon serve` 起動後にヘッドレス Chrome のスロット 0 と既定タブを先回り起動する（`RUSTSCRAPLING_BROWSER_PREWARM=0/1` で明示切替可能）。`lease` はウォームアップ直後のスロット 0 取りこぼしを防ぐ再確認を入れ、`shutdown` のスロット待機は 2 秒で打ち切る。起動中断時は `ProfileCleanupGuard` で一時プロファイルを削除する。
- Stack Overflow の 10〜11 秒の正体（CDP トレースと直接 Chrome 比較で切り分け）:
  - 固定待ちやタイムアウトの残りではない。Cloudflare 側が 2 通りの経路を返すため二峰性になる。
  - 経路 A（クリック 0 回、約 5.1〜6.0 秒）: `precursor_interstitial`（約 1.3 秒）→ 本文 200（オリジン TTFB 約 2.9 秒 + `DOMContentLoaded` 約 0.9 秒 + 読み取り約 0.2 秒）。
  - 経路 B（クリック 1 回、約 10.3〜11.8 秒）: `precursor_interstitial` #1（約 1.3 秒）→ Cloudflare が `Managed` Turnstile へ格上げ（widget 出現〜押下〜Cloudflare 検証 約 4.0〜4.5 秒）→ `precursor_interstitial` #2（約 1.3 秒）→ 本文 200（約 4.0 秒）。HTTP 段や daemon を通さない直接 `fetch --chrome-path` でも同じ 10.4〜13.0 秒（1 クリック）を再現し、RustScrapling 側の固定待ちではなく Cloudflare 側のチャレンジ格上げが律速であることを確認した。
- 試験:
  - `browser/tests/cloudflare_solver_mock.rs` に 8 本を追加（計 12/12 通過。2 秒遅延の `Script` 後に XHR で描画する S-1、一時的な `main_text` 失敗を待つ S-2、`settle_after_solve` の `Timeout` を `Ok` に落とす S-3、同一文書遷移と古い `load` での `navigating` 維持を確かめる S-4 を含む）。
  - `daemon` 単体・結合試験（19/19 通過。Cloudflare-Chrome 学習の永続化・HTTP clearance 再送後の保持・既存 DB マイグレーション試験を含む）、`cli` の `daemon::tests` および `daemon_commands`（8/8 通過）。
  - 実 Chrome（`--include-ignored`）で `browser/src/lib.rs` の `solved_page_wait_tests`（2/2）、`local_chrome`（1/1）、`oopif_user_agent_chrome_e2e`（1/1）、`page_wait_chrome_e2e`（4/4）、`cli/src/browser_adapter.rs` の `a_prewarmed_chrome_is_reused_without_launching_a_second_process`（1/1）を通過。
  - 実 Obscura で `rustscrapling-mcp --test obscura_cdp_e2e`（3/3 通過、`DOM.getDocument(depth:0)` の互換を確認）。
  - daemon 起動直後のプロセスツリー RSS / PSS 実測:
    - 先回りなし（空状態・既定）: 1 プロセス（Chrome 0）、**RSS 19.7 MiB / PSS 13.5 MiB**
    - 先回りあり（Cloudflare ホスト学習後の再起動・既定）: 12 プロセス（Chrome 11）、**RSS 1088.5 MiB / PSS 375.4 MiB**
    - `RUSTSCRAPLING_BROWSER_PREWARM=0`（学習済み状態でも無効化）: 1 プロセス（Chrome 0）、**RSS 19.8 MiB / PSS 13.6 MiB**
  - 実サイト（リリース版・作業用 daemon を毎回停止し状態削除・CDP トレースなし・各 5 回計測）:
    - `scrapingcourse.com/cloudflare-challenge`: 変更前（`a4a3370`）中央値 13.04 秒（12.39〜17.98 秒） → 先回りあり 5/5 成功・中央値 **6.30 秒**（5.47〜6.70 秒、`[6596, 6700, 6299, 5473, 5728]` ms）、先回りなし（初回空状態）5/5 成功・中央値 **7.27 秒**（5.60〜7.53 秒、`[7304, 7274, 7530, 6623, 5596]` ms）。
    - `stackoverflow.com/questions/11227809/...`: 変更前（`a4a3370`）中央値 14.44 秒（11.75〜24.28 秒） → 先回りあり 5/5 成功・中央値 **5.84 秒**（5.42〜10.79 秒、`[5416, 5840, 5972, 5546, 10790]` ms、全回 73,961 字）。
- 互換影響:
  - Cloudflare で Chrome を使ったホストを学習済みの daemon だけ起動時にヘッドレス Chrome を 1 組先回り保持する（空状態・非 Cloudflare 用途は 0 プロセス、`RUSTSCRAPLING_BROWSER_PREWARM=0` で明示無効化可能）。
  - `daemon_learning` 表に `cloudflare` 列（既定 0）を追加する（既存 DB は起動時に自動移行）。
  - 解決後ページの静けさ窓を 2 秒から 1.2 秒へ縮めたため、`DOMContentLoaded` から 1.2 秒以上遅れて最初のデータ要求や `Script` 読み込みを始める極端に遅い SPA は本文待ちを早めに終える場合がある。
  - 初回が `Embedded`（Turnstile `api.js` のみ）で challenge-platform iframe が未出現のページは 5 秒待たずに即座に通常ページとして扱う（D-041・D-054・D-055 と整合）。
  - `BrowserGetOptions` に `capture_network_bodies: bool`（既定 `true`）を追加した。
- 戻し方: `perf/cloudflare-cold-6s` のコミットを revert する（または `daemon.rs` の先回り起動・`cloudflare.rs`/`lib.rs` の待ち定数と `Stillness` フィルタを D-058 の状態へ戻す）。

## D-060 LimitBreak を本体に同梱し、既定は無効のまま設定で切り替える（#106、#47、#48、2026-12-04、`feat/limitbreak-merge`）

- 問題: LimitBreak（profiles、playbooks、providers、sessions）は別リポジトリ `iiinno/RustScrapling-LimitBreak` に置いていた。しかし fetch、auto、daemon には配線されておらず、`RUSTSCRAPLING_PLUGIN_DIR` に入れても取得は変わらなかった（#47）。proxy の選択は Python のプラグインを毎回起動するので、1 回あたり約 35 ms かかった（#48）。そのリポジトリも公開されているので、分けても公開範囲は変わらない。一方で、試験と配備の経路は二重になっていた。
- 決定:
  - 中身を `extensions/limitbreak/`（元の `28619e5`）へ移し、本体に同梱する。`plugins.rs` 冒頭の「本体はサイト別の連携を同梱しない」は、「同梱するが既定では読み込まない」に改める。
  - 既定は無効にする。`--limitbreak` か `RUSTSCRAPLING_LIMITBREAK=1` で有効にし、`--profile speed|reliability|low-load|research` でプロファイルを選ぶ。fetch、auto、daemon、MCP、crawl、research で同じように効く。無効のとき `Fetcher` は `limitbreak: None` で、playbook、proxy、hook の処理は一切しない。
  - playbook は読み込み時にドメインの索引（`PlaybookIndex`）を作り、取得のたびの照合を軽くする。
  - proxy の重み付き選択と結果の報告は Rust で書き、Python を呼ばない。状態は `private_file`（`0600`、シンボリックリンクを拒否）で `$XDG_STATE_HOME/limitbreak/` に書き、`/tmp` には置かない。
  - challenge hook は、チャレンジを検出したときだけ `spawn_blocking` で呼ぶ。利用者が有効にした hook の失敗は型付きのエラー（`plugin`）として返し、成功を装わない。同梱の hook は既定で無効にしてある。
  - `speed` の `obey_robots = false` は、利用者が `--profile speed` を明示したときだけ効かせる。
  - 出力の JSON に、LimitBreak が有効かどうかと選んだプロファイルを記録する。
- 試験: `fetch/tests/limitbreak_runtime.rs` と `cli/tests/limitbreak_cli.rs` で、無効のとき挙動が変わらないこと、playbook の照合、proxy の選択と報告、hook がチャレンジのときだけ動き失敗が型付きのエラーになることを確かめる。
- 互換影響: 無効のときは挙動を変えない。`FetchErrorKind` に `plugin` を加える。別リポジトリは、取り込みのマージ後にアーカイブするかを利用者が決める。

## D-061 全 6 WAF ベンダーをベンダー別戦略で Chrome 段へエスカレーションし、描画後本文で厳密検証する（#129、2026-12-05、`feat/issue-129-multi-waf-chrome-bypass`）

- 問題: D-041・D-044 では Chrome へのエスカレーション対象を Cloudflare のみに限定し、DataDome / Akamai / PerimeterX / AWS WAF / Incapsula は HTTP 段で即座に `Blocked` を返していた。しかし実際には、HTTP クライアントでは JS センサー・トークン発行・リダイレクト検証を通過できないページでも、実 Chrome の JS 実行と適切な待機によって取得できるケースがある。一方で「偽の成功を作らない」原則（`docs/PRINCIPLES.md`）は崩せず、Chrome で突破できなかった WAF ブロック画面を `Ok` で返してはならない。
- 決定:
  - `rustscrapling-fetch` の `WafVendor` にベンダー別戦略表 `WafStrategy`（`browser_bypassable`・`allow_headed`・`run_cloudflare_solver`・`challenge_settle_timeout_ms`・`passive_wait_ms`・`max_settle_cycles`）を導入し、全 6 ベンダー（Cloudflare / DataDome / Akamai / PerimeterX / AWS WAF / Incapsula）を Chrome エスカレーション対象とする。
  - `BrowserBackend::fetch_waf(url, headed, vendor)` を追加し（既定実装は `fetch_cloudflare` へ委譲して既存実装との後方互換を維持）、`Fetcher` と `BrowserLadder` が検出した `WafVendor` を保持して Obscura を経由せず Chrome へ直行させ、ホスト単位でベンダーを記憶する（TTL 24 時間、上限 4096 件）。Headed 段の解放条件も `vendor.strategy().allow_headed` に基づかせる（WAF マーカーの無い素の 403 では引き続き Headed を開かない）。
  - `rustscrapling-browser` に `waf` モジュール（`WafChallengeVendor` / `WafSolveStrategy` / `detect_waf_body` / `solve_waf_challenge`）と `BrowserClient::get_solving_waf` を追加する。Cloudflare は既存の Turnstile ソルバを使い、DataDome / Akamai / PerimeterX / AWS WAF / Incapsula は CDP イベント駆動のナビゲーション/リロード完了待ちと有界なパッシブ JS センサー待機サイクルを実行する。
  - 突破の成否は Chrome 完了後の描画済み本文（および `CdpBackend` 側の `classify_waf`）で厳密に検証し、依然として WAF ブロック／チャレンジに一致する場合は必ず型付き `FetchErrorKind::Blocked` と `waf_vendor: Some(...)` を返す。
- 試験: `rustscrapling-fetch` の `waf::tests`・`tests/waf_classification.rs`、`rustscrapling-browser` の `waf::tests`・`tests/waf_strategy_mock.rs`、`rustscrapling-cli` の `browser_adapter::tests` で、全 6 ベンダーのエスカレーション、ベンダー別戦略の選択、未突破ページが必ず `Blocked` + `waf_vendor` を返すことを決定論的モック／localhost 試験で検証する。
- 互換影響: 通常ページは引き続き Obscura で処理する。DataDome / Akamai / PerimeterX / AWS WAF / Incapsula を検出した場合に Chrome へエスカレーションするようになるが、未突破時は従来どおり `FetchErrorKind::Blocked` + `waf_vendor: Some(...)` を返す。
- 戻し方: `WafVendor::strategy` で非 Cloudflare ベンダーの `browser_bypassable` を `false` に戻せば、即座に D-041 の Cloudflare 限定挙動へ戻せる。

## D-062 LimitBreak にはサイトの意思を越える機能だけを残し、ほかは標準にする（2026-12-05、`feat/standard-extensions`）

- 問題: D-060 では playbook、プロファイル、proxy の切り替え、challenge hook をまとめて `--limitbreak` の後ろに置いた。しかし、サイトの意思や制限を越えるのは、robots.txt を無視する `speed` と、外部の解決サービスを呼ぶ challenge hook の2つだけである。残りは取得の調整で、本家にも同じ種類の機能がある（`ProxyRotator` など）。これらを LimitBreak に入れたままだと、普通の利用者は存在を知らずに終わる。
- 決定:
  - 同梱の playbook と利用者の playbook は、常に読み込んで照合する。
  - `--profile low-load|reliability|research` は `--limitbreak` なしで使える。プロファイルを選ばない実行では、調整の値を変えない。
  - `RUSTSCRAPLING_PROXIES` に一覧があれば、proxy の重み付き切り替えを標準で使う。旧名の `RUSTSCRAPLING_LIMITBREAK_PROXIES` と `LIMITBREAK_PROXIES` も読む。
  - `--limitbreak` が加えるのは、`--profile speed` と challenge hook だけにする。LimitBreak が無効のときは、実行できる plugin（challenge hook）を読み込まない。`--limitbreak` なしで `--profile speed` を指定すると、型付きのエラー（`invalid_arguments`）を返す。
  - 出力の `limitbreak` の欄は形を変えない。`enabled` は LimitBreak 自体の状態を表す。`profile` と `playbook` は、LimitBreak が無効でも入る。
  - daemon を起動するときは、`--profile` を `--limitbreak` と別に子へ渡す。
- 試験: `fetch` の単体試験で、`speed` だけが LimitBreak を要すること、標準の実行が調整を変えずに同梱の playbook を使うことを確かめる。`limitbreak_runtime.rs` で、標準の実行が利用者の playbook を読み、challenge hook を読まないことを確かめる。`limitbreak_cli.rs` で、既定の `auto` と MCP に playbook が効くこと、`--profile low-load` が単独で通り、`--profile speed` が単独では拒否されることを確かめる。
- 互換影響: 既定の実行でも、docs.rs と github.com では playbook の `preferred_tier` とヘッダが効き、出力に `limitbreak.playbook` と `extracted` が入る。`RUSTSCRAPLING_PLUGIN_DIR` や `RUSTSCRAPLING_LIMITBREAK_DIR` に置いた playbook も既定で効くようになる。D-060 の「無効のときは挙動を変えない」は、LimitBreak 自体（`speed` と challenge hook）についての約束に狭める。
- 戻し方: `LimitBreakConfig::from_flags_and_env` を D-060 の形（無効なら `None` を返す）に戻す。

## D-063 認証付き取得（`auth` M1）の 4 つの既定方針（#122、2026-12-05、`feat/issue-122-auth-m1`）

- 問題: ログインが必要なページを取得するために DevTools から Cookie を手作業で写す運用は手間が大きく漏洩リスクも高い。一方、認証付きブラウザの自動操作はプロンプトインジェクションによる権限外アクセス・意図しない更新操作・Cookie 値漏洩を防ぐ必要がある（#122 §8）。
- 決定（#122 第 8 章の 4 項目をすべて推奨案で確定）:
  1. **認証用ブラウザは Chrome for Testing に統一する**: バージョンと User-Agent を取得時と一致させ、利用者の普段の Chrome プロファイルには触れない。専用プロファイルは `$XDG_DATA_HOME/rustscrapling/auth/<session>/chrome/`（Unix `0700`、`/tmp` 拒否、symlink 拒否）に置く。`auth login` は `--remote-debugging-*`・`--headless`・自動操作スイッチを一切付けずに起動する。
  2. **daemon の認証利用は既定で無効にする**: `RUSTSCRAPLING_AUTH_ENABLED=1` を明示したときだけ有効化する（`daemon_auth_enabled()`）。
  3. **ドメイン許可は `auth add` の明示登録のみ**: SSO 経由で遷移できても自動許可しない。許可一覧は `grants.json`（`0600`、`private_file` による排他ロック＋原子的置換）に保存する。認証付き取得は `GET` / `HEAD` のみに限定し、provider（Google/Microsoft/Apple 等）の Cookie は HTTP 段へ絶対に持ち出さない。
  4. **複数アカウント時は自動選択しない**: サインイン済みアカウントが 1 件のときのみ自動選択し、複数ある場合は `--account <email>` 未指定なら `auth_consent_required` で停止する。
- 型と出力（M1 で先行導入）:
  - `FetchErrorKind` に `auth_required` / `auth_consent_required` / `auth_scope` / `auth_busy` / `auth_store` の 5 種を追加。
  - `FetchResponse::auth: Option<AuthMetadata>`（`session` / `domain` / `cookies_sent` / `refreshed` のみ、Cookie 値は非保持）。
  - `PlaybookSpec::auth: Option<PlaybookAuthSpec>`（`login_url` / `sso` / `logged_in_check`）を追加。
  - CLI に `rustscrapling auth <login|add|status|list|remove|logout>` を実装（`login --dry-run` 対応、`--password-store=basic` は `--allow-plain-store` 明示時のみ許可）。
- 段階: M1 の基盤・CLI・安全ポリシー・型付きエラーを本変更で先行実装。M2（SSO ボタン自動押下・ヘッドレス再ログイン・daemon の認証 Chrome 管理）および M3（MCP `auth_status` / `auth_request`・elicitation）は後続 PR で進める。
- 試験: `rustscrapling-fetch::auth::tests`（`0700`/`0600` 権限・GET/HEAD 制限・遷移スコープ・provider Cookie 除外・Cookie 値非出力・複数アカウント拒否・非 CDP 起動引数・プロファイル排他ロック `auth_busy`・ログイン壁 `auth_required`）および `crates/rustscrapling-cli/tests/auth_cli.rs`。
- 戻し方: `auth` モジュールと `Command::Auth`、`FetchErrorKind::Auth*` を削除する（`grants.json` が無い通常実行への影響はゼロ）。

## D-064 Lightpanda を daemon の先頭のエンジンにし、取れないページだけ Chrome が引き継ぐ（2026-12-19、`feat/lightpanda-daemon`）

- 問題: Obscura は本文の少ないページで最低 8 秒待つため遅く、楽天・Stack Overflow・Medium・Product Hunt を取れなかった。Lightpanda の能力値と環境変数は用意されていたが、`BrowserSource` に選択肢がなく、daemon から使えなかった。
- 計測（エンジン単体。JS が要る 12 ページ×5 周、逐次、状態フォルダはエンジンごとに分離）:

| エンジン | 取得 | 時間の中央値 | メモリの最大 | CPU |
|---|---|---|---|---|
| Obscura 0.2.8 | 35/60 | 8.5 秒 | 790 MiB | 323 秒 |
| Chrome 156 | 42/60 | 3.6 秒 | 5,121 MiB | 422 秒 |
| Lightpanda 1.0.10 | 43/60 | 1.6 秒 | 213 MiB | 47 秒 |

- 決定:
  - `RUSTSCRAPLING_LIGHTPANDA_PATH` があるときだけ、Lightpanda を先頭、Chrome を控えにする。指定しない環境の挙動は変えない。`PATH` からは探さない。
  - `BrowserClient::launch_lightpanda` が `lightpanda serve --port 0` を子プロセスとして起動し、待ち受けたポートを起動時のログの行から読む。送信元の計測（telemetry）は切る。AGPL-3.0 なので、CDP で接続するだけで、同梱・リンク・自動取得はしない。
  - 控えへ渡す条件は、WAF と空ページに加えて、薄い本文（スクリプトのあるページだけ）、403・429、時間切れ、その他の失敗とする（`BrowserLadder::with_light_primary`）。`InvalidRequest`（公開アドレス限定の拒否など）は渡さない。
  - 先頭のエンジンに使わせる時間は残りの半分まで。控えが成功したホストは 1 時間だけ控えに直行する。WAF は従来どおり 24 時間。
  - Chrome でも本文が増えなかった薄いページは、URL 単位（`#` 以降で画面を切り替えるサイトがあるので fragment も含む）で 15 分だけ覚え、先頭が同じ薄さを返す間は Chrome を呼ばない。覚えるのは、先頭のページだけで 1 回目と同じ結果になるとき（先頭を採用した、または両方が同じ種類の不備で落ちた）に限る。控えの時間切れ・通信の失敗・2xx 以外・WAF は覚えない。
  - Obscura と Chrome の組では、渡す条件も待ち時間も変えない。
  - User-Agent は Lightpanda の名前のままにする。
- 公開アドレス限定: D-027 の guard を `--http-proxy` に渡す。`net_guard_browser_e2e` の `lightpanda_sends_every_request_through_the_guard` で、リダイレクト・`fetch`・`location`・WebSocket から内部へ 1 本も出ないことを実物で確かめた。`127.0.0.1` と `localhost` への要求も、proxy の例外にならず guard が止める。CI は Lightpanda を取得しないので、この試験は CI では動かない。
- 戻し方: `RUSTSCRAPLING_LIGHTPANDA_PATH` を外して daemon を再起動する。

## D-065 画面付きの Chrome の窓をデスクトップに出さない（2026-12-19、`fix/headed-offscreen`）

- 問題: `headed` 段は、拒否されたページで `auto` が自動で使う。デスクトップの PC で動く daemon は `DISPLAY` と `WAYLAND_DISPLAY` を引き継ぐので、エージェントの調査のたびに Chrome の窓が最前面に出て、利用者の操作を妨げた。所有者の指示は「エージェントが勝手に調べるためのものだから画面の最前列に急に現れてユーザーのPC操作を邪魔しないでほしい」。
- 決定: Linux では `headless = false` の Chrome に `--ozone-platform=headless` を付け、表示先の環境変数を渡さない。`--headless` は付けないので、画面付きの Chrome として振る舞う。Xvfb などの追加の道具は要らず、画面のない VPS でも `headed` 段が使える。
- 窓を見たいとき: `RUSTSCRAPLING_SHOW_BROWSER=1`。
- 対象外: 利用者が自分でログインする `auth login` は、この経路を通らないので窓が出る。Linux 以外は変えない。
- 試験: `offscreen_launch_tests`。実物の Chrome で、表示先の環境変数がないこと、`--headless` がないこと、User-Agent が `Headless` を名乗らないことを確かめる。
- 戻し方: `BrowserClient::launch` の `offscreen` の分岐を削除する。

## D-066 取得が終わったタブを `about:blank` に戻し、headed の Chrome を15秒で閉じる（2026-12-19、`perf/park-idle-page`）

- 問題: 再利用タブは、次の取得まで前のページを開いたままだった。広告などの JS が動き続け、daemon の CPU 時間の約40%が取得の外で使われていた。headed の Chrome は、使い終わったあとも60秒残ってメモリの最大値を上げていた。
- 決定:
  1. `BrowserClient::get*` の取得が終わったら（成功、失敗、呼び出し側の中断のどれでも）、裏のタスクでタブを `about:blank` に移す。結果は待たせずに返す。タスクはタブのロックを持ち続け、次の取得は `about:blank` の `load` を見届けてから（上限は移動の開始から500ミリ秒）始まる。
  2. 失敗した取得では、移す前に DOM を控える。`last_observed_document` はその控えを返す。移動中の通信の記録は無視する。
  3. rustscrapling が起動したブラウザだけで行う。`--cdp-url` でつないだ利用者のブラウザでは、利用者が見ている、または手で認証を通しているページを消さないように、開いたまま残す。`open_page`（MCP）のタブにも触らない。
  4. headed の待機時間の既定を15秒にする。`RUSTSCRAPLING_CHROME_IDLE_SECS` と `RUSTSCRAPLING_BROWSER_IDLE_SECS` の指定は、これまでどおり headless と headed の両方に効く。
- 採らなかった案: タブを閉じて開き直す方法は、User-Agent などの設定をやり直すので次の取得が遅くなる。`Page.stopLoading` は、読み込みを止めるだけでタイマーを止めない。
- 試験: `crates/rustscrapling-browser/tests/park_idle_page_chrome_e2e.rs`（実物の Chrome）、`a_headed_window_is_reaped_before_the_headless_browser`。
- 戻し方: `get_on_default_page` から `DefaultPageLease` を外し、`DEFAULT_HEADED_IDLE_TIMEOUT_SECS` を60にする。
