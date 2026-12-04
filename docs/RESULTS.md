# RESULTS.md: 測定と検証の結果

## 2026-11-29 G-04 再計測: 既定ブラウザObscuraを本家以上へ（static 117/117・Chrome 122/119・Obscura 125/120、`agent/obscura-gap`）

環境はGitHub Actions `ubuntu-24.04`、直接通信（`proxy_env=false`）、Google Chrome 158.0.8127.36、Obscura v0.2.7。コード確定SHA`e7fd628`、本計測はworkflow run [46206597121](https://github.com/iiinno/RustScrapling/actions/runs/46206597121)。`bench/corpus.toml`の200件から`allowed_for_testing=false`の59件を除く141件に、従来と同じ機械的成功条件（許可status・`expected_text`・`min_text_chars`）を適用した。生データは`bench/results/g04_e7fd628.json`（カテゴリ別・disagreements・フォールバックした17件の一次記録・再実行の合計）。

| カテゴリ | static Rust/本家 | browser (Chrome) Rust/本家 | browser (Obscura→Chrome) Rust/本家 | うちObscura単独 |
| --- | --- | --- | --- | --- |
| docs | 23/23 | 24/24 | 24/24 | 22 |
| academic | 17/17 | 17/17 | 19/18 | 19 |
| government | 23/23 | 23/23 | 23/23 | 22 |
| news | 17/17 | 17/17 | 18/18 | 18 |
| commerce | 7/7 | 7/7 | 7/7 | 7 |
| js-rendered | 10/10 | 12/11 | 12/11 | 11 |
| bot-challenge | 6/6 | 7/6 | 7/6 | 7 |
| other | 14/14 | 15/14 | 15/13 | 14 |
| **合計** | **117/117** | **122/119** | **125/120** | **120** |

- 既定ブラウザのObscura経路は118/121（`16cd942`）から**125/120**へ上がり、8カテゴリすべてで本家以上になった。17件でChromeへ切り替え、うち5件が回復した。Obscura単独でも120で、前回の118を上回る。
- staticは117/117で8カテゴリすべて同数。Chromeは122/119（js-rendered/bot-challenge/otherで本家以上、docs/academic/government/news/commerceは同数）。
- 同じSHAの別実行（run [46201545021](https://github.com/iiinno/RustScrapling/actions/runs/46201545021)）はstatic 116/117・Chrome 126/125・Obscura 126/121だった。差はサイト側の状態で、`flask.palletsprojects.com`がRustのHTTPクライアントへ429を返した回（本家curl_cffiは200）、khanacademy/apnews/Hacker Newsの応答が実行間で変わったことによる。両方を`bench/results/g04_e7fd628.json`の`replicates`に残した。

### Obscuraで取れず、Chromeへ切り替えた17件

| 件 | URL | Obscuraの結果 | Chromeの結果 | 判定 |
| --- | --- | --- | --- | --- |
| docs-23 | www.w3.org/TR/html52/ | blocked（Cloudflare 403） | 200・42,315字 | 回復 |
| docs-24 | datatracker.ietf.org/doc/html/rfc9110 | blocked（Cloudflare 403） | 200・467,706字 | 回復 |
| other-04 | www.w3.org/ | blocked（Cloudflare 403） | 200・4,900字 | 回復 |
| government-05 | www.nih.gov/ | timeout（30秒で`Page.navigate`） | 200・3,838字 | 回復 |
| js-rendered-06 | www.scrapingcourse.com/javascript-rendering | 200・138字（描画不足） | 200・447字 | 回復 |
| docs-12 | www.gnu.org/software/bash/manual/bash.html | timeout | timeout（60秒） | 変化なし |
| academic-10 | www.ncbi.nlm.nih.gov/pmc/articles/PMC3159421 | 203 | 203 | 変化なし |
| news-02 | www.reuters.com/ | 401 | 401 | 変化なし |
| news-03 | apnews.com/ | blocked | blocked | 変化なし |
| js-rendered-02 | quotes.toscrape.com/js-delayed/ | 200・91字 | 200・91字 | 変化なし |
| js-rendered-03 | quotes.toscrape.com/scroll | 200・95字 | 200・95字 | 変化なし |
| bot-challenge-01 | www.scrapingcourse.com/cloudflare-challenge | blocked | blocked | 変化なし |
| bot-challenge-02 | www.scrapingcourse.com/antibot-challenge | blocked | blocked | 変化なし |
| bot-challenge-04 | nowsecure.nl/ | 200・56字 | 200・56字 | 変化なし |
| other-12 | www.npmjs.com/package/react | blocked | blocked | 変化なし |
| other-13 | stackoverflow.com/questions/tagged/rust | blocked | blocked | 変化なし |
| other-15 | archive.org/ | 200・93字 | 200・93字 | 変化なし |

残る12件は、両エンジンが同じ結果（本物のチャレンジ、401/203、サイト側のtimeout、JS描画の不足）で、ブラウザを替えても取れない。ブラウザを替えて回復した5件は、いずれもObscuraのHTTPスタックのfingerprint（w3.org/datatracker）、`Page.navigate`の同期的な30秒（nih.gov）、JSエンジンの差（scrapingcourse）によるものだった（D-026）。

### 直したこと（D-026）

- transportの`send`が固定20秒で、呼び出し元の30秒navigation timeoutより先に`Page.navigate`を切っていた。ナビゲーションだけ「呼び出し元の予算+5秒」をtransportへ渡す。nih.govのObscura単独は初回30,005ms・直前試行665msと振れるが、timeout時はフォールバックのChromeが1.7秒で返す。
- ObscuraはCloudflareチャレンジ文書で、`Page.frameNavigated`に別のloaderIdを載せ、lifecycleイベントには`Page.navigate`のloaderIdを載せる。frameNavigatedだけをcommitとみなしていたため、loadイベントが揃っていてもcommitせず、datatrackerが61秒で失敗していた。main frame + 同一loaderのlifecycle `commit`/`DOMContentLoaded`もcommitとして扱う。
- それでもloadが来ない場合は、commit後750msから`document.readyState`を400ms間隔で評価し、`complete`（または`interactive`が2回連続）で完了とする。`Runtime.enable`は送らず、deadlineも延ばさない（`loading`のままなら従来どおりtimeout）。
- `rustscrapling-fetch`に`BrowserLadder`（Obscura→Chrome）を追加。blocked/本文200字未満/timeout/起動失敗のときだけ2台目を1回試し、`FetchResponse::protocol`へ`fallback=chrome; reason=blocked; status=403`を記録する。Chromeが無い配置では従来どおり型付きエラー。
- 計測側は、同じ判断をMCP経由のChrome再取得として実行し、`obscura_only_success`と`fallback`を別集計する。診断（`bench/diagnose_browser.py --trace`）はCDPのメソッド名・id・経過msとreadyState/本文長だけを出し、本文・ヘッダ・Cookieは出さない。

### 残る差

- apnews.comはObscuraでもChromeでもblocked（本家Patchrightは200）。Chrome経路でもPatchright相当のJSパッチが無いためで、fingerprint差として残る（D-021・D-026）。
- gnu.orgのbash manualは両エンジン60秒timeout、reuters 401、ncbi PMC 203、dblp 202、gutenberg 503、nowsecure/scrapingcourse系のbot検証、npmjs/stackoverflowのCloudflareは、ObscuraでもChromeでも同じ結果（サイト側の制限）。
- staticは`flask.palletsprojects.com`の429が実行間で出る（本家curl_cffiは200）。HTTPクライアントのfingerprint差で、今回の対象外。
- `allowed_for_testing=false`の59件は所有者判断のため除外（`--include-restricted`は未実行）。


## 2026-11-29 G-13 再現ビルド（ビット同一）と新規環境での導入手順（`agent/g13`）

環境：GitHub Actions `ubuntu-24.04`（`ImageOS: ubuntu24`）、Rust 1.100.1（commit-hash `20ddd0171`、両ビルドのmanifestに記録）。コード確定コミットは`748dcc8`。ワークフローは`.github/workflows/g13-reproducible.yml`（run `46185031509`、6ジョブすべてsuccess）と`.github/workflows/windows-build.yml`（run `46185031544`、success）。その後の変更は`README.md`と`docs/`だけで、ドキュメントを含む`4b5f7dc`でも同じreleaseバイナリ`555ff9eb…`が一致し、run `46186990277`（G-13）と`46186990455`（Windows）が緑だった。手順は[docs/REPRODUCIBLE_BUILDS.md](REPRODUCIBLE_BUILDS.md)にまとめた。

### 再現ビルド（2ジョブ・2ランナー・2ディレクトリ）

同じSHAを、別ジョブ・別ランナーで、`checkout-a`と`second-checkout-directory-for-the-rebuild`という別の絶対パスにチェックアウトしてreleaseビルドし、SHA-256を比較した。

| 項目 | ビルドA | ビルドB |
| --- | --- | --- |
| チェックアウト先 | `$GITHUB_WORKSPACE/checkout-a` | `$GITHUB_WORKSPACE/second-checkout-directory-for-the-rebuild` |
| ジョブ／ランナー | `Release build in checkout-a` | `Release build in second-checkout-directory-for-the-rebuild` |
| サイズ | 31,221,304バイト | 31,221,304バイト |
| SHA-256 | `555ff9eb9438c7756c48dca549fc91f63ec464e76d93328ce1eb419a61a9cdb3` | `555ff9eb9438c7756c48dca549fc91f63ec464e76d93328ce1eb419a61a9cdb3` |
| 判定 | **一致（ビット同一）**（`Compare the two release binaries`） |

最初の実行（`58abdbd`、run `46183479733`）は一致しなかった。サイズが8,191バイト差、`.rodata`だけが8,192バイト違い、差分文字列は`.../target/release/build/btls-sys/<hash>/out/boringssl/crypto/asn1/a_bitstr.cc`のようなBoringSSL（`btls-sys`経由）の`__FILE__`文字列だった。Cargoの`--remap-path-prefix`はrustcにしか効かないため、C/C++側に`-ffile-prefix-map`を`CFLAGS`/`CXXFLAGS`と`CC`/`CXX`ラッパーで渡すよう変更して一致した。同じ実行で、`target/release/build/btls-sys/<hash>`のハッシュは両ビルドで同一だった（Cargoのビルドスクリプト出力ディレクトリはチェックアウトパスに依存しない）。

固定した入力：`Cargo.lock`（`--locked`）、`.cargo/config.toml`の`debug = 0`・`strip = "debuginfo"`・`codegen-units = 16`、`lto = true`（`Cargo.toml`のまま）、`RUSTFLAGS`の`--remap-path-prefix`（チェックアウトとcargoレジストリ）、`CFLAGS`/`CXXFLAGS`/`CC`/`CXX`の`-ffile-prefix-map`、`SOURCE_DATE_EPOCH`（コミット時刻）、`TZ=UTC`・`LC_ALL=C.UTF-8`・`CARGO_INCREMENTAL=0`。

### 新規環境での導入（READMEのブロックをそのまま実行）

`ubuntu:24.04`と`debian:12`のコンテナジョブ（`Clean install and first run in ...`）で、READMEのコードブロックを`scripts/readme_steps.py`が取り出してそのまま実行した。ワークフロー側に手順を追加していない。実行前に置いたのはコンテナの前提（`git`・`curl`・`ca-certificates`・`sudo`・`python3`と、`sudo`を使うREADMEブロックのための非rootユーザー）だけで、Rust・ビルド依存・ブラウザはすべてREADMEのブロックが入れる。

| 確認 | コマンド（README記載） | ubuntu:24.04 | debian:12 |
| --- | --- | --- | --- |
| Rust導入 | rustup-init（READMEの`curl ... \| sh -s -- -y --profile minimal`） | rustc 1.100.1 | rustc 1.100.1 |
| ビルド依存 | `sudo apt-get install -y build-essential pkg-config libxml2-dev clang libclang-dev cmake nasm` | 成功 | 成功 |
| ビルドと導入 | `cargo build --release --locked -p rustscrapling-cli` → `sudo install -D -m0755 ...` | 成功 | 成功 |
| 版 | `rustscrapling --version` | `rustscrapling 0.1.0` | `rustscrapling 0.1.0` |
| ローカルHTML | `rustscrapling md /tmp/install-check.html --format md`、`rustscrapling select ... --css 'h1::text' --format text` | 見出しを出力 | 見出しを出力 |
| localhost HTTP | `rustscrapling get http://127.0.0.1:8765/ --format json` | 成功 | 成功 |
| extract | `rustscrapling extract get http://127.0.0.1:8765/ /tmp/install-check.md` と`grep` | ファイルに本文 | ファイルに本文 |
| Obscuraのfetch | 公開release `v0.2.7`を取得し`rustscrapling fetch ... --obscura-path` でJavaScript実行後の`rendered by JavaScript`を確認 | 成功 | 成功 |

READMEはこの検証で直した：`cargo build --release --locked -p rustscrapling-cli`（CLIだけをビルド）・`cmake`と`libclang-dev`の追加・cmakeとNASMが要る理由（libxml2のbindgenとネイティブ暗号バックエンド）の説明・インストール節と検証節の追加。Windowsの記述も実際のCI（`vcpkg`の`x64-windows-static-md`）に合わせた。

### README・CLIヘルプ・MCPスキーマの整合（自動検査）

`scripts/check_docs_cli_schema.py`を`docs-consistency`ジョブで実行し、7項目すべてOKだった。READMEのCLI例23件のサブコマンドとロングオプションが実際の`--help`に存在すること、READMEの`RUSTSCRAPLING_*`がソースで読まれること、MCPツール数16が`crates/rustscrapling-mcp/src/tools.json`と一致し、ツール名が上流カタログ（`docs/compat/MCP_ACTIONS_V05.json`）と一致すること、`docs/schema/stage2-cli-v1.schema.json`が有効なJSONで`$id`がファイル名と一致すること、`--version`が`crates/rustscrapling-cli/Cargo.toml`の版と一致することを確認した。

### Windowsビルド（統合ブランチでも実行）

`.github/workflows/windows-build.yml`を`integration/20261128`とこのブランチへのpushでも動くようにし、`windows-2022`で`vcpkg`のlibxml2（`x64-windows-static-md`）、NASMを入れてreleaseビルドした。起動確認は`rustscrapling.exe --version`（`rustscrapling 0.1.0`）、`--help`、ローカルHTMLに対する`md`と`select`で、run `46185031544`がsuccess。

### 限界

- Rustは`stable`チャンネルで、版を固定していない。両ビルドの`rustc -Vv`が一致しない場合は比較ジョブが失敗するようにしたが、将来の`stable`更新後に古い成果物と同じビット列を再現するには`rustup toolchain install <版>`が必要になる。
- ランナーイメージ`ubuntu-24.04`が提供するlibxml2・clang・libclangに依存する。ディストリビューションの版が変わればリンクされるコードも変わりうる。
- 同じSHAの`Rust / Ubuntu 24.04`（`RustScrapling verification`）は`g02_matrix`の3件（`daemon_hosts_browser_session_tools`、`mcp_http_serves_all_tools_and_rejects_bad_auth`、`mcp_stdio_serves_all_tools`）でFAILした。統合ブランチ`bebaf3f`でも同じ3件がFAILしており、この作業の変更とは無関係である。原因は`browser_save_state`がObscuraで`local_storage_via: runtime_evaluate`として成功を返す一方、試験とREADMEは型付きエラーを期待している点で、`4d556c6`の修正にコードが追随していない統合不整合と見られる。G-13の新規ワークフローとWindowsビルドは緑だが、G-12の「最終SHAでCI全ジョブ緑」はこのため未達のまま。

## 2026-11-29 G-06 adaptive: ランダム生成5,000ケースで本家と完全一致（`agent/adaptive-oracle`）

G-06の残項目「fixture外入力でのスコア一致」を、seed付きで自動生成した入力で検証した。環境はGitHub Actions `ubuntu-24.04`、Rust 1.100.1、本家Scrapling v0.5（固定SHA `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`、ジョブ内で`pip install`し`pip freeze`で`scrapling`/`lxml`/`cssselect`/`orjson`を記録）。ジョブは`.github/workflows/g06-adaptive-oracle.yml`。

| 項目 | 結果 |
| --- | --- |
| ケース数 | **5,000**（seed `20261130`、`oracle/gen_adaptive_random.py` version 1、生成は標準ライブラリのみ） |
| 突合した観測 | 要素指紋（`element_to_dict`のJSON）、変更後ページの全要素に対する類似スコア、`relocate`（ケース毎に0/25/40/75/90/100%から1–3種）、`find_similar`（閾値0/0.2/0.5/0.6/0.75/0.9/1.0、ignore属性の有無、`match_text`の有無） |
| 一致 | **5,000 / 5,000**、不一致0（`report.json`＝`{"cases": 5000, "matched": 5000, "mismatched": 0}`） |
| サンプル統計（200ケース） | 対象要素391、スコア14,965値（異なり2,187・最小2.5・最大100.0）、`relocate`呼び出し817（うち762件が結果あり）、`find_similar`589件、指紋の`siblings`232件（うちコメントを含む2件） |
| 生成する入力 | 商品リスト・ナビ・表・定義リスト・フォーム・深い入れ子（最大8階層）・コメント・inline混在・200–260兄弟の長いリスト。変化は属性の追加/削除/値変更/空白付与、タグ変更（同一内容モデル内）、兄弟の挿入/削除/複製/並べ替え、テキスト変更・削除、要素のwrap/unwrap、全属性削除、全テキスト削除、日本語・絵文字・NBSP・全角空白・改行タブの揺れ |
| 回帰 | 25ケース毎に抽出した200ケースと本家の観測を`fixtures/adaptive_random_sample.json`に固定し、`crates/rustscrapling-adaptive/tests/adaptive_random_fixtures.rs`が通常の`cargo test --workspace`で照合する |
| CI実行 | コード確定コミット`9f67ec4`で`46172580040`（`report.json`=`{"cases": 5000, "matched": 5000, "mismatched": 0}`）、サンプル採取元の`9b05302`で`46171974497`（ジョブ`141062190622`、2026-11-28T17:45Z完了、約2.7分）。以後のdocs変更はこのコードを変えない |

読み取れることと限界：

- 既存のStage 2 fixture（手書きのページ）では観測できなかった入力分布でも、指紋・スコア・`relocate`・`find_similar`が本家と完全に一致した。スコアはケース毎に変更後ページの**全要素**について比較しており、最上位の一致要素だけでなく低スコア側の丸め・`siblings`・`parent_*`の扱いまで含む。
- 不一致が出た場合の最小化（`compare --fixture-dir`／`run --fixture-dir`：木を削りながら不一致が残る最小ケースを作り、`payload`＋本家観測をfixtureとしてartifactへ保存）は今回**未発動**。実装は入っているが、実行証跡は不一致が出たときにしか得られない。
- 生成HTMLは、libxml2のバージョン差で再解釈されうる構文（`<p>`内のブロック要素、`table`直下のテキスト、値なし属性、Processing Instruction）を意図的に避けている。これらはG-06（adaptiveスコア）ではなくパーサ互換（G-01/G-02）の論点として切り分けるため。
- 分布はこのスクリプトが作る範囲に限る。実サイト規模（約1万要素）の性能と正確性は付録Aのベンチ（`0e30c70`）で別途計測済み。

## 2026-11-28 G-04 200URL同日比較: Chrome 123/123・static 118/117（`agent/g04-browser`）

環境はGitHub Actions `ubuntu-24.04`、直接通信（`proxy_env=false`）、Google Chrome 158.0.8127.36、Obscura v0.2.7。対象は`16cd942`（workflow run [46190858132](https://github.com/iiinno/RustScrapling/actions/runs/46190858132)）。`bench/corpus.toml`の200件から`allowed_for_testing=false`の59件（ToS制限、所有者判断待ち）を除く141件を、両実装に同じ機械的成功条件（許可status・`expected_text`・`min_text_chars`）で適用した。生データとカテゴリ別は`bench/results/g04_16cd942.json`。

| カテゴリ | static Rust/本家 | browser (Chrome) Rust/本家 | browser (Obscura) Rust/本家 |
| --- | --- | --- | --- |
| docs | 24/24 | 25/25 | 22/24 |
| academic | 17/17 | 18/18 | 19/18 |
| government | 23/23 | 22/23 | 22/23 |
| news | 17/16 | 17/17 | 17/17 |
| commerce | 7/7 | 7/7 | 6/7 |
| js-rendered | 10/10 | 12/12 | 11/12 |
| bot-challenge | 6/6 | 7/6 | 7/6 |
| other | 14/14 | 15/15 | 14/14 |
| **合計** | **118/117** | **123/123** | **118/121** |

Chromeのbrowser経路はRust 110→123（本計測は本家123と同数）へ回復した。主な修正はD-021のとおり。

- 9件のCloudflare誤判定（openalex.org、biorxiv.org、nih.gov、census.gov、nist.gov、noaa.gov、techcrunch.com、wired.comほか）は、通常ページに注入される`/cdn-cgi/challenge-platform/scripts/jsd/main.js`をチャレンジと見なしていた。本文の可視文字が500字以上ならチャレンジ扱いせず、本家と同じくページを返す。
- asahi.comの`Page.loadEventFired`待ちは、document commit後のload timeoutを同一タブで1回再遷移する（本家のretry相当）ことで解消した。
- theverge.com/github.comのstatus 0は、128件のリングからDocument応答が退去していたため。`take_network()`が別保持のDocumentを先頭に合流し、`Page.navigate`の応答待ち中もイベントを消費するようにした。
- crates.io/quotes.toscrape.com/scrollの本文不足は、load後に50ms静穏（最大500ms）待ってからDOMを読むことで解消した（crates.ioの本文は32→847字）。
- ocw.mit.eduの`Could not find node with given id`は、DOM再解決の再試行で解消した。

カテゴリ差として残るのはgovernmentのnih.gov 1件（Rustは`Page.loadEventFired` 61秒でtimeout、本家は32.6秒で成功）。直前の計測`ff731cf`ではgovernment 23/23・合計119/124で、同じURLが通っており、低速ページの再試行差でカテゴリ差は再現しない。個別にはasahi.comのstatus 0も残るが、newsは本家のHacker News 503で同数になった。Obscuraは118/121で、w3.org/datatrackerのCloudflare 403（stealth差）、scrapingcourseのJS描画差、Obscuraの`Page.navigate`固定20秒timeoutとloadイベント差が残る。詳細と戻し方はD-021。

## 2026-11-28 G-07 実在ページ45件での本文抽出評価（`agent/extract`）

環境：GitHub Actions `ubuntu-24.04`、Rust 1.100.1、本家Scrapling v0.5（固定SHA `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`、`pip install`で隔離venv）。取得・本家出力・Rust出力・評価をすべて同一ジョブ（`.github/workflows/g07-extraction.yml`）で行う。このPCからはページを取得していない。

| 対象 | 結果 |
| --- | --- |
| 収録ページ | 宣言62件 → 採用**45件**（1件404・8件503・1件403、7件が512KB超のため除外。内訳は`fixtures/extraction/real/MANIFEST.json`） |
| カテゴリ | article 7・techdoc 16・product 4・gov 5・japanese 5・listing 3・table 2・news 2・forum 1 |
| 言語 | en 33・ja 10・de 1・fr 1（評価対象語 計47,832） |
| `rust-extract`（`md --format text`） | 評価対象語 最小**0.9617**・平均**0.9985**、45/45ページで文字数≤本家（合計966,318字 vs 本家1,095,563字、比0.882）、隠しテキスト混入**0**、script/style混入**0** |
| `rust-convertor`（本家`Convertor`移植） | 評価対象語 最小1.0・平均1.0、`hidden`属性の混入**0**（D-013）。文字数は41/45ページで本家以下、MDN 4ページで+6字（下記の既知差分） |
| 本家 `main_content_only` | 評価対象語1.0、`usgs-earthquake-hazards`で隠しテキストの6語shingleを**162件**再現（可視でない内容が出力に混入） |
| 判定 | `bench/eval_extraction.py --real --enforce` が **PASS**（違反0）。生データ`bench/results/extraction_g07_real.json`、CI実行`46165135978` |

### 評価規則（`bench/eval_extraction.py --real`）

本家とRustのどちらの出力にも依存しないよう、評価対象語はページのHTMLから機械的に決める。

1. **参照本文**：ページ種別ごとのプロファイル（Wikipedia Parsoid / Wikipedia通常ページ / Pythonドキュメント / Rust Book / MDN / PyPI / RFC / Project Gutenberg / 汎用）で、本文selectors（`#mw-content-text`、`div.body`、`main`、`article`…）のうち200字以上を持つ最初の要素を使う。
2. **chrome**：`header`/`nav`/`aside`/`footer`とARIA landmark role、不可視要素（`hidden`・`inert`・`aria-hidden="true"`・`display:none`・`visibility:hidden`・`.sr-only`・`.visually-hidden`等）、`script`/`style`/`noscript`/`template`/フォーム、折り畳まれた`<details>`（Plan 7.1と同じ扱い）、および`CHROME_WORDS`（`sidebar`・`nav`・`menu`・`comment`・`toc`などの語）をid/class名に含む要素を除く。`hidden`・`sr`などの語は名前の部分一致に使わない（`field--label--hidden`のような可視要素を落とさないため）。
3. **評価対象語**：参照本文のトークンから機能語（`STOPWORDS`）と2文字以下の欧文語を除いたもの。トークナイザはNFKC・小文字化・`[a-z0-9]+`・CJKは重複2-gramで、全候補・全ページ共通。
4. **保持率**：`|照合∩出力| / |照合|`。95%以上を要求。
5. **文字数**：`rust-extract`の出力文字数 ≤ 本家`main_content_only`の文字数。`rust-convertor`は本家とバイト互換の面なので報告のみ（下記の既知差分）。
6. **混入**：不可視・script/style/template由来テキストの6語shingleが出力に現れたら違反。ただし同じshingleが「読者が見える全テキスト（ナビゲーション含む）」に現れる場合、および6語のうち半数以上がそこに現れる場合は、可視内容の再掲とみなして違反にしない（MediaWikiの`wgCategories`やJSON-LDは可視の語を再掲するため）。`rust-convertor`は加えて`hidden`属性の要素由来shingleが0であること（D-013）。

### この評価で見つかり修正した欠落（`best_content_node`/site chrome判定）

| ページ | 修正前 | 原因 | 修正 |
| --- | --- | --- | --- |
| `python-library-index` | 0.0086（442字） | リンク主体で段落のない索引ページで、最良スコアが`div.footer`になり本文を捨てていた | 一覧・ポータル判定（本文のリンク率40%以上かつ35字以上の段落8個未満）で最大の`<main>`（なければ`<body>`）を残す |
| `mlit-home` | 0.0526（130字） | 同上（リンク集のトップページ） | 同上 |
| `jma-home` | 0.8224（327字） | 同上 | 同上 |
| `kernel-org-home` | 0.0968（138字） | 本文が`<aside><article>`の中にあり、`aside`を一律に除外していた | `aside`は`article`/`main`を内包する場合だけ本文として残す |
| `usgs-earthquake-hazards` | 0.4454（2,610字） | `class="field--label--hidden"`（可視データ）を`hidden`の部分一致で除去していた | `hidden`・`related`はclass名の完全一致のみ |
| `wiki-en-current-events`・`pypi-requests` | 0.7962 / 0.7056 | 評価側の参照本文がサイドバー領域をchromeとして除いていなかった（抽出器は正しく落としていた） | 参照側に`CHROME_WORDS`と不可視要素の判定を追加 |
| `mdn-http-get`ほかMDN | 0.8729 | 折り畳まれた`<details>`（Baselineウィジェット）の中身を抽出器が除き、参照側は含めていた | 参照側でも閉じた`<details>`を除く（Plan 7.1の安全側判断を維持） |
| `wiki-en-talk-river`ほかWiki 3件 | 混入3件（誤検出） | インラインJSの`wgCategories`が可視カテゴリと同じ語を並べるため、単語shingleが可視テキストと衝突 | 混入判定を「読者が見える全テキスト」との比較に変更 |

### 既知の差と限界

- **`<?>`の扱い**：`crates/rustscrapling-dom`のlibxml互換パーサは、MDNが出力する`<?>`（HTML5では空のbogus comment）を本文テキスト`>`として取り込む。このため`rust-convertor`はMDN 4ページで本家より6字長い。修正は`crates/rustscrapling-extract`の外なので本作業では行わず、D-018に記録した。
- **`<html>`のclass**：mdBook（`sidebar-visible`）やMediaWiki（`...-sidebar`）のように`<html>`のclassがchrome語を含むページでは、`has_excluded_ancestor`が全候補を除外し`<body>`フォールバックになる。保持率は高い（1.0）が、抽出範囲はページ全体になる。
- **CSS非表示**：外部CSSで隠された要素（MediaWikiの「隠しカテゴリ」等）は判定できない。名前・属性・インラインstyleで分かる範囲だけを扱う。
- **Project Gutenberg**：8件すべて503（CIランナーからの取得を拒否）で未収録。`sources.json`には宣言として残し、`MANIFEST.json`に失敗理由を記録している。
- この評価は「本家が残す語」ではなく「ページの本文の内容語」を基準にしている。本家はナビゲーションや隠し要素も出力するため、評価対象語は本家出力の部分集合ではない（本家の保持率も同じ基準で1.0）。

## 2026-11-03 後継セッション（続き）: shell/install・Chrome 155/156・セキュリティ・fuzz

環境は前節と同じクラウドLinuxコンテナ（4 vCPU、15GiB、Rust 1.99.1）。外部通信はTLSを終端する中継プロキシ経由（G-04のボット対策比較には使えない）。

| 対象SHA | 内容 | コマンド/結果 |
| --- | --- | --- |
| `161b7ae` | C-06 `shell`＋本家`CurlParser`移植 | `oracle/curl_parser_oracle.py`で本家から22ケースの期待値→`cli/tests/shell_command.rs::uncurl_matches_upstream_curl_parser_oracle` **22/22一致**。ループバックE2E（get/post/delete/curl2fetcher/履歴5件/use/md/xpath）PASS、実Chrome `fetch` opt-in PASS |
| `6ca254e` | C-05 `install` | 実導入：Chrome for Testing 156.0.8078.80 linux64、固定SHA-256 `b711c720…40a7`・サイズ一致、301ファイル、`--version`→`Google Chrome for Testing 156.0.8078.80`、再実行`already_installed`。155.0.8059.84は`--sha256`指定で導入（`checksum_source:"user"`）。ミラー経由の負例（改ざんアーカイブ→checksum error・残骸0、未固定版→unverified）3/3 PASS |
| `6ca254e`+作業ツリー（`50b6e1c`と同一コード） | G-03 実機マトリクス | `scripts/chrome_e2e_matrix.sh /usr/bin/google-chrome chrome155 chrome156`（root環境のため`--no-sandbox`ラッパー経由）：**153.0.8010.12 / 155.0.8059.84 / 156.0.8078.80 の各版で** browser opt-in 5/5、MCP 16/16、セッション再利用 headless 1/1・headed（Xvfb）1/1、shell fetch 1/1、すべてexit 0 |
| 修正前（`6ca254e`） | headed再利用の不具合 | Chrome 156 headedで遷移直後の`click`がエラー無しで無効になるラウンドを1件観測（約1/150）。原因：本家が受け取るPlaywright `chromiumSwitches`（`--disable-features=PaintHolding`等）の欠落→`50b6e1c`で修正（D-011）。修正後 155/156 × headed/headless × 150ラウンド＝**600ラウンドで取りこぼし0** |
| `b6948c0` | G-11 負例追加 | CDP endpoint allowlist（D-012）、state読込`O_NOFOLLOW`、状態ファイル負例2件、daemon IPC負例（誤/空/前方一致/欠落トークン、不正JSON、深いネスト、16MiB超、送信停止）。全workspace **159 PASS・0 FAIL・8 ignored**、strict clippy・fmt・M0 quick checks exit 0。`docs/THREAT_MODEL.md`で7.1の攻撃面→テストを対応付け |
| `2a8cb7b`+作業ツリー / `caf5685` | G-09 1時間fuzz×4 | `cargo +nightly fuzz run -O <t> -- -max_total_time=3600 -timeout=60 -rss_limit_mb=3072 -max_len=65536`（ASan、`ASAN_OPTIONS=detect_odr_violation=0`、nice 15、4並列）：html_parse 840,938回/peak 585MB、selectors 4,723,863回/1187MB、adaptive 707,655回/645MB、markdown 224,806回/678MB、すべて3601秒・exit 0・artifacts 0件 |
| `29ae0df` | G-05/G-08 150×8 | `bench/compare_local_crawl.py`（本家側`allowed_domains`がポート付きnetloc比較である点を修正後、交互5回）：遅延0/50/200msでRust 0.105/1.097/4.114s・RSS≤18.0MiB、本家0.687/1.692/4.665s・53.9MiB、双方150/150。生データ`bench/results/local_crawl_150x8_29ae0df.json` |
| `e90421c` | 依存脆弱性 | `cargo audit`（RustSec 1403件）：zip 2.6.1に4件＋rustls-pemfile unmaintained→zip 9.3.0・pki-types PEMへ移行し`--deny warnings`で0件 |
| `5a6a4c5`（Rust部は`29ae0df`と同一） | release smoke | `scripts/release_smoke.sh`：19サブコマンド`--help`、localhost E2E 6/6、shell・install dry-run、SHA-256 `feb1cefc…40f8`（26,636,920 bytes） |
| `3885a41` | G-07 抽出品質 | `bench/eval_extraction.py`（自作注釈8ページ）：Rust移植/Rust独自抽出とも評価対象語保持率100%、全ページ文字数≤本家、非表示注入・script混入0（本家は8/8で非表示注入混入→D-013） |
| `6816226` | 本家`extract` CLI | `oracle/extract_cli_oracle.py`で本家CLIの13出力を記録→`cli/tests/extract_command.rs`で**13/13バイト一致**（初回差分2件＝make_requestの文字列data Content-Typeとcookie順を修正） |
| `b743194` | MCP streamable-HTTP | `mcp --http`：token必須（本家同文で拒否）、401/WWW-Authenticate、/mcp以外404、Host不一致403、initialize→tools/list(16)→tools/call |
| `c13af9a` | D-014 SSRF方針 | `mcp/tests/network_policy.rs` PASS。全workspace 166 PASS・0 FAIL・9 ignored（ディスク逼迫で一度ビルド失敗→キャッシュ削除後に再実行） |
| `77e5339`→`3885a41` CI | chrome-matrix（GitHub runner、非root、Xvfb） | CfT 155/156 とも browser 5/5・MCP 16/16・headless再利用・shell fetchはPASS、**headed再利用がround 1で決定的にFAIL**（clickが無言で無効）。ローカルで非root＋Mesaシェーダキャッシュ消去により3/3再現 |
| `1ec8557` | D-015 クリック配送確認 | 修正後コールド非root headed 3/3 PASS（各10ラウンド）、全workspace 166 PASS・0 FAIL、Chrome 156マトリクス（headed/headless再利用・extract fetch含む）全PASS。CIでの再確認待ち |
| `373acff` | CI run 19–23の失敗原因 | すべて`test_rust_catalog_and_rust_backend_unchanged`のみ（監査がRust関数の行番号を索引するため）。Rust/実Chromeジョブは成功。`audit_parity.py`再生成、`scripts/quick_checks.sh`を追加 |

## 2026-11-03 後継セッション: Issue #1修正・2ブランチ統合・browser_actions全12種

検証環境：claude.ai cloud の隔離Linuxコンテナ（Ubuntu 24.04系、4 vCPU、15GiB RAM、Rust 1.99.1、libxml2 2.9.14、Google Chrome for Testing **153.0.8010.12**、Python 3.13.18）。VPS・Windows/WSLは使用していない。Chrome 155/156ではないため **G-03の合格根拠にはならない**。

| 対象SHA | コマンド | 結果 |
| --- | --- | --- |
| `7752546`（m0+spider統合直後） | `cargo test --workspace --lib --tests --locked` | **FAIL**: `rustscrapling-mcp/tests/runtime.rs::browser_get_and_session_if_chrome_is_available` が `net::ERR_CONNECTION_REFUSED`（GitHub Actions run 5と同一症状をローカル再現） |
| `8bd7146`（Issue #1修正） | `cargo fmt --all -- --check` / `cargo test --workspace --lib --tests --locked --no-fail-fast` / `cargo clippy --workspace --all-targets --locked -- -D warnings` | exit 0 / **127 PASS・0 FAIL・3 ignored・0 filtered** / exit 0 |
| `8bd7146` | `RUSTSCRAPLING_CHROME_FOR_TESTING=/usr/bin/google-chrome RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX=1 cargo test -p rustscrapling-browser --tests -- --ignored` | 実Chrome 3/3 PASS |
| `8bd7146` | `cargo build -p rustscrapling-cli --locked` + `python3 tests/e2e_local.py target/debug/rustscrapling` | exit 0 / CLI E2E 6/6 PASS |
| `4aaaab9`（m0統合直後） | `python3 -m unittest discover -s tests -p 'test_m0*.py'` / `inventory_upstream.py --check` / `audit_parity.py --check` | 37 tests OK（2 skip）/ exit 0 / exit 0 |
| `8bd7146` | `audit_parity.py --check`（GitHub Actions run 6でも同じ） | **FAIL（STALE PARITY_AUDIT.json）**：Spider統合で公開`pub fn`が増え、同名候補索引が古くなった。`1a74ab5`で再生成し`--check` exit 0、M0 37 tests OK |
| `8bd7146` | live runtime schema oracle（隔離venv、mcp 2.3.0、pydantic 2.14.2） | 16/16ツール、差分**348件**（コミット済みスナップショットと`differences`完全一致）。exit 1は設計どおり |
| `1a74ab5`（全12アクション） | 全workspaceテスト | **130 PASS・0 FAIL・4 ignored（実Chrome opt-in）** exit 0、fmt exit 0 |
| `1a74ab5` | 実Chrome opt-in（上記env） | browser 4/4 PASS（新規 `all_actions_chrome_e2e` を含む） |

### 追加検証（`caf6fb3` / `86a5500` / `51ed85a`、同一クラウドLinux・Chrome 153）

| 対象SHA | 内容 | コマンド/結果 |
| --- | --- | --- |
| `caf6fb3` | ARIA snapshot（mode=ai）・`aria-ref`・要素screenshot | `oracle/aria_snapshot_oracle.py`で本家（patchright 1.64.4）から3 fixture×全体/targetの期待値を生成。`aria_snapshot_chrome_e2e`で**6/6バイト一致**（ref接頭辞`f<seq>`含む）。GitHub Actions run 10（Ubuntu 24.04 runnerのChrome）でも`chrome-e2e`ジョブ成功 |
| `86a5500` | 本家`Convertor._extract_content`互換レンダラ＋markdownify移植 | `oracle/convertor_oracle.py`：5 fixture×(html/text/markdown)×main_content_only×8 selector＝**240/240一致**（C0制御文字のみ比較時に除外：MCPでは本家同様に除去）。全workspace 134 PASS・0 FAIL・5 ignored、clippy/fmt exit 0 |
| `51ed85a` | MCP `tools/list`完全一致・outputSchema検証・evaluate | live schema oracle：**match、16/16ツール、差分0**（以前348）、exit 0。M0 37 tests OK、live opt-in 23 tests OK。全workspace 134 PASS・0 FAIL・5 ignored、実Chrome opt-in 5/5 PASS、clippy/fmt exit 0、CLI E2E 6/6 |

### G-06 adaptive/選択性能：本家との同一マシン・同日比較（`0e30c70`）

環境：クラウドLinuxコンテナ（Intel Xeon 2.10GHz、4 vCPU、15GiB、kernel 6.18）、Rust 1.99.1 `--release`（`lto = true`）、本家は隔離venvのPython 3.13.18＋固定SHAのScrapling。入力は付録Aの2,000商品・416,497バイト（約1万要素）。Rust：`target/release/examples/bench_adaptive`（warm-up 1回後best-of-3/5）と`bench_appendix`を各3回、Criterion `cargo bench -p rustscrapling-adaptive --bench appendix_a`。本家：`python -I oracle/bench_appendix_a.py ../scrapling-v05-reference`を3回（best-of-5、relocateは1回）。

| 処理 | Rust（3回） | Rust Criterion 95%CI | 本家（3回） | Plan目標 | 判定 |
| --- | --- | --- | --- | --- | --- |
| relocate（レイアウト変更後、1万要素） | 9.73 / 9.42 / 9.67 ms | 9.68–10.31 ms | 4,150.70 / 4,060.32 / 4,355.84 ms | ≤50 ms | **達成** |
| find_by_text | 0.36 / 0.68 / 0.40 ms | 0.376–0.401 ms | 61.63 / 61.73 / 59.09 ms | ≤5 ms | **達成** |
| find_similar（1,999兄弟） | 0.77 / 1.31 / 0.84 ms | 0.837–0.913 ms | 27.92 / 29.42 / 28.89 ms | ≤3 ms | **達成** |
| `css('.price::text')`（html5 DOM） | 0.66 / 0.69 / 1.02 ms | — | 8.34 / 7.92 / 8.36 ms | ≤5 ms | **達成** |
| 既定パーサ（html5ever）解析 | 10.98 / 12.42 / 13.19 ms | — | （lxml）7.39 / 7.36 / 7.36 ms | ≤15 ms | **達成**（本家より遅い） |
| 互換パーサ（libxml2→arena）解析 | 15.32 / 15.87 / 19.01 ms | — | 同上 | 目標外（参考） | 本家の約2倍 |

正確性：同HEADの全workspaceテストで`rustscrapling-adaptive`の固定oracle（SequenceMatcher 3×10,000、丸め8,003、relocate/find_similar/find_by_text/SQLite）がPASS。G-06の「スコア/再特定100%一致」はこの既存fixtureの範囲での確認であり、fixture外の入力分布は未検証。解析時間は本家（lxml）より遅く、DOM変換の最適化は残課題。

### Issue #1 の根本原因

`net::ERR_CONNECTION_REFUSED` はブラウザ起動・鍵管理の問題ではなく**テストfixtureの欠陥**。MCP runtimeテストのHTTPサーバは`accept()`を2回だけ行う実装で、Chromeが`GET /page`の後に`GET /favicon.ico`を別接続で要求したため2回目の枠を消費しサーバスレッドが終了した。続く`browser_fetch`の遷移は待受ソケットが閉じており接続拒否になった（受信ログ：`GET /page` → `GET /favicon.ico`）。修正（`8bd7146`）はテスト終了まで全接続を処理し、`/page`以外へ404を返し、`/page`が2回以上配信されたことを検証する。製品Launcherに`--password-store=basic`は追加していない。修正後同テストを5回連続PASS。

### 統合したブランチ

- `feat/m0-runtime-schema`（`e00b0b0`+`f0275ce`）をmerge commit `4aaaab9`で統合。M0系37テストOK、Linuxで本家live `tools/list`との比較を再現（348件はJSON表現差を含む構造差分の数であり、互換バグ件数ではない）。
- `feat/spider-rich-request-s03`（`ce77df3`+`98707e6`）をmerge commit `7752546`で統合。Spider 39テストを含む全workspace回帰PASS（`8bd7146`）。S-03の残り（cookies/session/metadata/callback/errback、CLI経由rich request、checkpoint暗号化、priority frontierの計算量）は未達のまま。
- `handoff/local-docs-wip`（`7d89ce1`）は未レビュー資料として扱い、merge していない。内容を現行コードと照合し、正確な記述（MCP network本文の上限、textbox clear=trueの実装）は本書・COMPATへ書き直して反映し、Spider GET-only記述等の古くなった記述は採用しない。VPS上の過去ログ（`c6434bb`/`4d1ed34`）は本セッションで再検証できないため証跡として転記しない。

### browser_actions 全12種（`1a74ab5`）

- 実装：`rustscrapling-browser`の新`actions`モジュール（Page.createIsolatedWorldの補助world内でPlaywright互換selector/actionabilityを評価し、入力はCDP `Input`ドメインで送信）。MCP `browser_actions`はこれに接続。
- 本家との突合：同じChrome 153で本家Scrapling v0.5（patchright 1.64.4）を隔離venvから実行し、`Control+A`のevent.key=`A`、未フォーカスinputへの`clear=false`入力がcaret先頭（`Xold`）、strict mode違反・`Input of type "checkbox" cannot be filled`・`Unknown key: "Foo"`・option欠落時timeoutの文言、`click_count=2`で`event.detail=2`を確認しRust実装へ反映。
- テスト：`crates/rustscrapling-browser/tests/all_actions_chrome_e2e.rs`（全12種＋shadow DOM、xpath/text/role、ラベルretarget、dialog accept/prompt/自動dismiss、遮蔽/disabled/未知engineの失敗、slowly）、`crates/rustscrapling-mcp/tests/actions_runtime.rs`（本家`_validate_actions`の文言、セッション前検証、実Chromeでのツール経由チェーン）。`Runtime.enable`が送られないことも検証。
- 限界：iframe内要素（`aria-ref`のframe ref含む）、CSSのshadow境界をまたぐ子孫結合子、Playwright CSS拡張（`:has-text()`等）、`role=`のaccessible name計算の完全互換、macOS編集コマンドは未対応または近似。ARIA snapshot（`aria-ref`の発行元）は未実装のため、`aria-ref=`は現状どのrefにも一致しない。

## 2026-11-03 CDP通信本文・LinkExtractor補完後のVPS統合回帰

- 統合ブランチ `integration/plan-v2-recovered` の `22a7d60`（Spider `8c2ca06` とBrowser `22a7d60` を含む）で、VPS Ubuntu 24.04・Rust1.99.1の `cargo test --workspace --lib --tests --locked --offline -- --skip local_browser_navigation_reuse_external_connection_and_shadow_dom --skip browser_get_and_session_if_chrome_is_available` が **104件PASS、0件FAIL、Chrome HTTP実機2件filtered out、Chrome data URL実機1件ignored、終了コード0**。`systemd-run --user --scope`、`MemoryMax=3000M`、`MemorySwapMax=0`、Cargo2ジョブ、`nice -n 12`、420秒timeoutで実行。ログはVPSの `/tmp/rustscrapling-22a7d60-tests.log`。
- 同HEADで `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` が **終了コード0**（`MemoryMax=2800M`、スワップ追加なし、360秒timeout）、`cargo fmt --all --check` も終了コード0。ClippyログはVPSの `/tmp/rustscrapling-22a7d60-clippy.log`。
- Spiderは宣言的な `link_allow` / `link_deny` URL正規表現を追加（各64件、1件1024バイト、コンパイルサイズ制限）。大量の対象外リンクを先に除外してfrontier枠を守り、seedには適用しない。Spider単体27件PASS。ただしPythonのLinkExtractor全オプションやカスタムparse/Request callbackの互換を意味しない。
- Browserは同一CDP page session内の`Network.responseReceived`/`loadingFinished`をrequestIdで関連付け、XHR/FetchのJSON/テキスト応答本文を有界取得する。128履歴・64KiB/件・合計1MiB・2秒上限、binary/base64/大型bodyの除外、URL/レスポンスヘッダ/JSON機密値の秘匿を実装。CDP mockの追加テストを含むworkspace回帰はPASS。ただしChrome実機のlocalhost HTTP遷移問題は継続中で、ブラウザ通信本文の実サイトE2EとMCP経由でのbody参照は**未達**。

## 2026-11-03 先行Rust移植を参照したStage6補完・VPS実証

- 比較した公開Rust移植: `Liohtml/RUSTScrapling`の`2dd9a5eb0627fdb7b5c0aae7b5fc4dc9e8cc092c`（robots.rs/throttle.rs/cache.rs）、`chrisabruce/scrapling-rs`の`0d61c3e88d95473d77d90d3e374ffded79de07da`。Python本家の固定仕様はPlan.md記載`95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`。採用対象とライセンスを`docs/UPSTREAM_PORTS.md`、`NOTICE`、`licenses/RUSTScrapling-MIT.txt`に記録。
- `a45f41d`: robots.txtの複数User-agentグループ、Crawl-delay、Request-rateを実装。静的`delay_ms`とAutoThrottleの下限として扱う。異常値(NaN/負数/24h超)は拒否、同一originの並列要求を時間間隔で制御。robots取得失敗は既存のfail-closed方針を継続。
- `a2fd050`: 開発モードのレスポンスキャッシュを実装。成功した非チャレンジの8MiB以下の本文をURLハッシュ名で保存（Unixの専用ディレクトリ0700、ファイル0600）。次回同一ページのネットワーク再取得を抑えつつ抽出を再実行。開発モードでは本番のチェックポイントを読み書きしない。robots.txtはキャッシュせず毎回取得する。
- `51e3d6c`/`5d0c1a6`/`8541fca`: レスポンスヘッダをSpiderへ渡し、HTTP 429/503の`Retry-After`を秒数形式およびHTTP-date形式で処理。並列待機中の要求も最新のバックオフ期限を再評価する。HTTP-date解析には既存Cargo.lock内のchronoを採用。
- VPS Ubuntu Rust1.99.1、`MemoryMax=3000M`、`MemorySwapMax=0`、Cargo2ジョブ、nice低優先度で、`cargo test --workspace --lib --tests --locked --offline -- --skip local_browser_navigation_reuse_external_connection_and_shadow_dom --skip browser_get_and_session_if_chrome_is_available` は**95件PASS/0件FAIL、Chrome HTTP実機2件を明示除外、data URL実機1件ignored、終了コード0**（`51e3d6c`時点）。`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`も同コミットで終了コード0。その後のHTTP-date対応`8541fca`ではSpider25/25 PASS（全workspace/clippy追試は別途）。
- この結果はローカルモック/localhostの機能テスト。実サイトでのrobots遵守・成功率や開発キャッシュの実運用耐久、Python本家と同条件の比較が完了したわけではない。

## 2026-11-03 AutoThrottle統合後のVPS全体回帰

- コミット`e1bec53`でVPS Ubuntu 24.04・Rust1.99.1の`cargo test --workspace --lib --tests --locked --offline -- --skip local_browser_navigation_reuse_external_connection_and_shadow_dom --skip browser_get_and_session_if_chrome_is_available`を実行。**87件PASS、0件FAIL、2件filtered out、Chrome data URLの実機試験1件ignored、終了コード0**。`MemoryMax=3000M`、`MemorySwapMax=0`、`CARGO_BUILD_JOBS=2`、`nice -n 12`を使用。
- `cargo clippy -p rustscrapling-spider --all-targets --locked --offline -- -D warnings`と`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`はどちらも最新統合版で**終了コード0**。全workspace Clippyには約3分58秒かかったが、VPS上で`MemoryMax=2800M`、`MemorySwapMax=0`、2 jobsの上限を維持した。HTTPを使用するChrome実機E2Eの安定通過は依然未達。

## 2026-11-03 Stage6 オプトインAutoThrottle追加

- 統合コミット`05cda33`で`CrawlSpec.auto_throttle`を導入（既定false）。有効化した場合のみホスト別の動的な取得開始間隔を設定し、HTTP 408/429/502/503/504や取得失敗で上限付きバックオフ、200〜399の応答では実測応答時間の半分または既定の最小間隔に向けて平滑化する。`delay_ms`指定値を下回らず、`delay_ms=0`のAutoThrottle時は最小100ms。実行中リクエストはキャンセルせず、次回以降の取得開始時刻に反映する。`Retry-After`解析・分散ジョブ間の共有レート制限は未実装。
- 旧CrawlSpec/チェックポイントの互換性を保つため`auto_throttle=false`はJSON出力から省略する。VPS Ubuntu・Rust1.99.1・Cargo offlineで`cargo test -p rustscrapling-spider --locked --offline` **17/17 PASS**。429後に同一ホストの次回開始が延期される試験、バックオフ/緩和、旧specハッシュを変えない試験を含む。これはモックFetchによる機能試験であり、外部サーバー負荷の低減や取得成功率を実測したものではない。
- VPS Chrome155で`RUSTSCRAPLING_CHROME_FOR_TESTING=/usr/bin/google-chrome`、明示`--ignored`、テスト専用サンドボックス解除を指定した`chrome_data_e2e`が**1/1 PASS（約0.93秒）**。DOM/PNG/明示evaluateとRuntime非自動有効化を検証した。HTTPを使うlocalhost Chrome実機E2Eは依然未達。

## 2026-11-03 VPSでのCLI性能・Daemon feature・Chrome for Testing追加追試

- 現行統合版をVPS（Ubuntu/Linux、Rust1.99.1、Debugビルド）で`cargo build -p rustscrapling-cli --locked --offline`した後、`python3 tests/e2e_local.py target/debug/rustscrapling`は6/6 PASS。`python3 scripts/stress_local.py target/debug/rustscrapling`は固定localhost150ページ×並列8で**0.261秒、最大RSS24.46MiB、チェックポイント再開0.011秒**（1回実測）。WSL測定値0.877秒と異なる環境の値を性能改善倍率として扱わない。
- VPSで`cargo test -p rustscrapling-daemon --features fetch-integration --locked --offline`を実行し、local E2E **7/7 PASS**。SQLiteによる再起動復元、304、token境界、認証IPC・状態ファイル保護を含む。
- GoogleのChrome for Testing公式配布から156.0.8078.80のLinux64ビルドをVPSの専用`~/tools/rustscrapling-chrome-156`へ導入（既存ブラウザ設定は変更せず）。`RUSTSCRAPLING_CHROME_FOR_TESTING`を明示して実機localhost HTTP E2Eを走らせても、Chrome 155と同様に`Page.navigate`がタイムアウト。対照的にHTTPを使わない`data:` URLでの実CDP E2E（`cargo test -p rustscrapling-browser --test chrome_data_e2e -- --ignored`）は**1/1 PASS（約1.28秒）**し、DOM取得・PNG screenshot・明示Runtime.evaluateと通常操作のRuntime非有効化を確認した。`chrome_data_e2e`は通常テストで明示ignoreされるオプトイン実機試験。VPS localhost HTTPのネットワーク異常は未解決。

## 2026-11-03 VPS移管後の取得漏れ修正・チェックポイント保護・実機検証

- 負荷の高いRustビルド/試験をWindows PCからUbuntu VPS `inouemasaki-ai` の `~/Project/RustScrapling` に移管。VPSでRust 1.95.0を1.99.1に更新した。Tailscale SSHによるGit同期を用い、ビルド/試験はVPSの `systemd-run --user --scope` で `MemoryMax=2600M`（全体試験は3000～3200M）、`MemorySwapMax=0`、`CARGO_BUILD_JOBS=2`、低優先度 `nice -n 12` を指定。PCのWSLで追加ビルドは実施していない。
- クローラ: 先頭に大量の対象外ドメイン/既訪問リンクがあるページで、`max_pages`分だけ先にリンクを切り捨てると有効リンクが消える不具合を修正。初期seedの重複/フラグメント違いによるページ上限の誤消費も修正。未処理URLに秘密のクエリが含まれる可能性を踏まえ、Unixチェックポイントをmode 0600、新規専用ディレクトリをmode 0700で作成し、旧state権限移行・symlink拒否・排他作成の一時ファイルを導入。`cargo test -p rustscrapling-spider --locked --offline` 14件PASS。
- 全ワークスペース: VPS Ubuntu Rust1.99.1で `cargo test --workspace --lib --tests --locked --offline -- --skip local_browser_navigation_reuse_external_connection_and_shadow_dom --skip browser_get_and_session_if_chrome_is_available` は**83件PASS、終了コード0**。これにはdaemonのクロスプロセスCLI E2EとMCP mock CDP E2Eを含む。Chrome実機依存2件は明示的に除外しており、全テスト無条件PASSの意味ではない。
- VPSのGoogle Chrome 155を使ったlocalhost実機E2Eは失敗。CDPで`Target.attachToTarget`/`Page.enable`/`Network.enable`は成功するが、`Page.navigate`が断続的に20秒タイムアウト。ローカルHTTPサーバのヘッダ読み取りを完結させる修正とテスト用プロキシ無効化で一度はページ遷移、DOM/Shadow DOM取得、明示evaluateまで成功したが、Chrome終了時プロファイル削除と子プロセスの競合が発生。削除は有界リトライに修正。再実行で遷移タイムアウトが再現したため、Chrome実機E2Eの安定通過は**未検証・未達**。サンドボックス無効化は明示指定したlocalhostテストに限定し、通常のブラウザ起動の安全性を弱めていない。CDPトレースは環境変数指定時にコマンド名/IDだけを出す（URLや資格情報は出さない）。
- 切り分け: 同じVPSのChrome155をRustScrapling/CDPを介さず、`--headless=new --dump-dom http://127.0.0.1:18763/`（専用一時プロファイル、プロキシ無効）で起動しても17秒でタイムアウト。Python HTTPサーバはcurlのHEADには応答するがChromeからのHTTP要求本文は到達しなかった。Chromeの`about:blank`と`data:`ページは単体で正常表示した。Chrome netlog上はloopback TCP接続済みだがURL requestが実際のHTTP送信まで進んでいない。VPS Chrome/ホスト環境側の問題も強く疑われるが原因確定ではない。ChromeのLocal Network Accessチェック無効化を試してもタイムアウトは改善しなかった。環境を変えた実Chrome E2Eと外部サイト実測が必要。
- CDPで応答がない場合、従来の`Page.navigate`コマンドは呼び出し側`navigation_timeout`(標準15秒)に先立ち固定20秒待つ可能性があった。コマンド応答とページロードを**同一のnavigation deadline**に束ね、無応答CDPモックで150ms期限のテストを追加。VPS `cargo test -p rustscrapling-browser --test navigation_timeout --locked --offline` は1/1 PASS（0.16秒）。`cargo fmt --all --check`および`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`はVPSで終了コード0。
- 上記CDP期限修正とCLI strict Clippy修正（`bd79dd4`）を含むVPS最終検査: `cargo test --workspace --lib --tests --locked --offline -- --skip local_browser_navigation_reuse_external_connection_and_shadow_dom --skip browser_get_and_session_if_chrome_is_available` が**84 PASS、2件明示除外、終了コード0**。`cargo fmt --all --check`と`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`はともに終了コード0。VPSでは2ジョブ、3GB前後のcgroup上限・スワップ追加割当なし・nice低優先度を維持。実Chromeの2件を含めた全件成功と混同しない。
- VPS側でこの版の約200実サイト比較・24時間耐久試験・Chrome実機でのlocalStorage往復の通過確認はしていない。旧WSLの150ページ負荷測定をVPSの新しい速度結果として扱わない。

## 2026-11-03 継続開発・追加機能の統合再検証

- 統合ブランチ `integration/plan-v2-recovered` に HTTP入力検査、ExtractのURL credential秘匿、crawler大量リンク上限/HTML base URL、daemon CLI再起動E2E、BrowserState v2(現行トップレベルoriginのlocalStorage) を統合。WSL2 Ubuntu 24.04 / Rust 1.99.1 / Debug test / `CARGO_BUILD_JOBS=2`で `cargo test --workspace --lib --tests --locked --offline` の**終了コード0**を確認。ビルド時に一度見つかったbrowser stateファイル書込関数の型推論エラーを修正してから再実行した結果。
- `cargo test -p rustscrapling-extract --locked --offline` で6件PASS、`cargo test -p rustscrapling-spider --locked --offline` で11件PASS。HttpClientで認証情報を含むURLを拒否、retries>10を拒否するテストを追加。クローラは2,000リンクを含むページでもmax_pages=3の訪問数・キューを守るテスト、およびHTML `<base href>` の相対URL解決試験を追加。
- daemon CLIは別プロセスから start/get/auto/stop と再起動後SQLite復元/304を試験。MCP mock CDPはcookie/localStorage保存・復元(v1/v2)、別origin拒否とPNG/JPEG撮影を確認。これらはlocalhost/CDPモックの検証であり、外部サイトやChrome実機成功率の証明ではない。
- `cargo test -p rustscrapling-cli --test daemon_commands --locked --offline` は4/4 PASS、`cargo test -p rustscrapling-mcp --test mock_cdp --locked --offline` は1/1 PASS、`cargo test -p rustscrapling-http --test http_local --locked --offline` は8/8 PASS。前者は実CLIプロセス/localhostサーバを用い、後者はモックCDPとlocalhost HTTPサーバを使う。
- 最新のDebug CLIを `cargo build -p rustscrapling-cli --locked --offline` でビルド後、`python3 tests/e2e_local.py /root/rustscrapling-target/debug/rustscrapling` は6/6 PASS。`python3 scripts/stress_local.py /root/rustscrapling-target/debug/rustscrapling` はlocalhost固定150ページ、並列8、**0.877秒、最大RSS24.82MiB、チェックポイント再開0.039秒**。Windows 11のWSL2 Ubuntu 24.04、Rust 1.99.1、他の並行作業がありうる環境での1回測定。本家との同条件比較や外部サイトの成功率ではない。
- 大規模サイト約200件の本家との同条件成功率比較、HTTP3外部接続の定期検証、24時間安定性、実Chromeでの新しいlocalStorage機能E2Eは未実施。旧値0.79秒と新値0.877秒を速度改善/悪化の証明として比較しない。

## 2026-11-03 引き継ぎ統合後ワークスペース再検証

- `integration/plan-v2-recovered` にクローラ修正、SQLite永続化、MCP Cookie state・CDP screenshotとmock CDP試験を統合した後、WSL2 Ubuntu 24.04（Rust 1.99.1、`CARGO_TARGET_DIR=/root/rustscrapling-target`、`CARGO_BUILD_JOBS=2`）で `cargo test --workspace --lib --tests --locked --offline` を実行し **終了コード0** を確認。既存テストと追加テストを通過した。
- この再検証でChrome実機依存テストはChrome実行ファイル不在のため内部スキップ。新規MCPのmock CDP E2Eは別途1件PASS。24時間試験や本家との同条件比較は行っていない。

## 2026-11-03 MCPブラウザ状態とCDP画像の追加検証

- `feat/mcp-browser-state` を統合。Windows上のWSL2 Ubuntu 24.04で `cargo test -p rustscrapling-browser -p rustscrapling-mcp --tests` はPASS、追加の `cargo test -p rustscrapling-mcp --test mock_cdp` は1/1 PASS。モックCDPとMCPを接続し、PNG/JPEGスクリーンショットのbase64返送、full_page clip・qualityパラメータ、Cookieの保存→値変更→復元→再保存を検証した。
- 新機能の実Chrome E2EはWSL環境にChrome実行ファイルがなく内部スキップされたため未実施。Windows native の初回依存ビルドはBoringSSLのNASM不足により完了していない。これらを成功として計上しない。
- ブラウザ状態はCookieのみ（最大4MiB、専用非公開ディレクトリ、単純ファイル名、上書き禁止）、localStorageとIndexedDBは対象外。スクリーンショットはPNG/JPEG、32MP/8MiB上限。selector/ref指定の撮影も未実装。

## 2026-11-03 Daemon SQLite永続化

- Windows 11ネイティブ（Rust 1.99.1）、`cargo check -p rustscrapling-daemon`、`cargo test -p rustscrapling-daemon`（6件）、`cargo clippy -p rustscrapling-daemon --all-targets -- -D warnings`がPASS。担当worktree `feat/daemon-persistent` の実測結果を統合コミットへ採用。
- 再起動をまたぐ条件付きGET本文/ETag・304復元、学習tierのTTL、キャッシュ期限切れ、Cookie・認証・クエリ等を含むリクエストの非永続化、private/no-store/Vary/Set-Cookie応答の非永続化、壊れたDBの型付きエラーを試験した。DBは専用private状態ディレクトリに保存される。
- `fetch-integration`機能を付けた検査、クロスプロセス実CLI E2E、本家と同じ実サイトでの性能・成功率比較はこの確認に含まれない。

## 2026-11-03 クローラの速度制限・robots追試

- 環境: Windows 11上のWSL2 Ubuntu 24.04、rootユーザーのRust 1.99.1、Debug test、Cargo.lock固定。`cargo test -p rustscrapling-spider --locked --offline` は9件PASS。
- 修正前は `FuturesUnordered` のfutureをバッチ構築後に初めてpollしていたため、ホスト別待機をバッチ構築中に行っても複数取得が一斉開始する場合があった。実際の取得開始前に同一ホスト専用の非同期ゲートを取得し、前回開始時刻からの間隔を保証するよう修正した。
- 60/90msの指定間隔に対し、同じホストの取得開始時刻が離れることをテスト。別ホストの遅い`robots.txt`応答でバッチ構築が遅延したケースも含む。これはモック取得の時刻を用いた機能試験で、実サイトにおける公平性や長時間の性能値を示すものではない。
- `robots.txt`はパスだけでなくクエリ文字列も照合するよう修正。`/search?private=true`を禁止し、`/search?private=false`を許可するモック試験を追加。既定の`obey_robots=false`は変更していない。

## 2026-11-03 統合再検証

- 環境は Windows 11 上の WSL2 Ubuntu 24.04、Rust 1.99.1、libxml2 2.9.14。Debug test、Cargo.lock固定、ビルド並列数2。
- cargo test --workspace --lib --tests --locked は終了コード0。Adaptive14、Browser2、CLI5、Daemon4、DOM10、Extract5、Fetch3、HTTP/TLS/QUIC8、MCP6、Select5、Spider6の計68件がPASSした。Adaptiveの30,000ケース照合を含む。
- HTTP/3: ローカルQUICサーバで自己署名CAを明示的に信頼し、実際のHTTP/3ネゴシエーションと本文受信を確認。HTTP/2フォールバックをHTTP/3成功としてカウントしない。
- python3 tests/e2e_local.py /root/rustscrapling-target/debug/rustscrapling は6件PASS。localhostのHTTP GET/POST、Markdown、select、auto、crawlを検証。
- python3 scripts/stress_local.py /root/rustscrapling-target/debug/rustscrapling はlocalhost固定HTML150ページ、並列数8、0.79秒、最大RSS24.99MiB、再開0.025秒。外部ネットワークや本家との差を測ったものではない。
- 24時間安定性、約200件の実サイトによる本家比較、Cloudflare成功率、Adaptiveの残りの速度目標は、これらの試験では達成を証明できない。

## 2026-11-03 WSL統合追試

- 機能復旧後のcargo test --workspace --lib --testsでは、Adaptive 8 unit + 6 fixture、Browser 1 unit + 1 localhost E2E、CLI 1 unit + 1 integration、Daemon 4 integration、DOM 10 unit、Extract 2 unit + 3 fixture、Fetch 3 unitまでPASSしたが、HTTP/3のローカル試験でRustls CryptoProvider自動選択例外があり、全体としてFAIL。全体合格を主張しない。
- Git管理情報が別作業により置換されていたため、元の未コミット差分を保護して別作業コピーrustscrapling-deliveryに復旧。
- Stage6へ6種テンプレートと4出力形式を追加。cargo test -p rustscrapling-spider はunit 6件すべてPASS。cargo test -p rustscrapling-cli --locked はunit 2件、stage2統合1件PASS。実サイト/本家比較は未実施。
- Criterionベンチマークをappendix_a.rsに追加したが、releaseで計測するまでは新しい性能値を記録しない。

## 段階1（2026-11-02）

計測条件: Muse VM（Ubuntu 24.04.5、4コア、メモリ7.7GiB）、release ビルド（`[profile.release] lto = true`、CARGO_BUILD_JOBS=2）。付録Aの合成ページ（416,497バイト、2000商品）。best-of-5、各計測の前に1回のウォームアップ。計測コード: `crates/rustscrapling-select/examples/bench_appendix.rs`。

| 処理 | RustScrapling | 本家（同一VM・同一日、docs/archive/BASELINE.md） | 段階目標 | 判定 |
|---|---|---|---|---|
| 解析（互換モード libxml2） | 13.5 ms | 8.5 ms | 15 ms以下 | 達成 |
| 解析（既定モード html5ever） | 16.5〜17.0 ms | 8.5 ms | 15 ms以下 | 未達（下記） |
| `css('.price::text')`（html5 DOM） | 0.74 ms | 10.3〜10.6 ms | 5 ms以下 | 達成（本家の約1/14） |
| `css('.price::text')`（libxml DOM） | 0.81 ms | 10.3〜10.6 ms | 5 ms以下 | 達成 |
| `xpath //span[@class='price']`（参考） | 1.5 ms | （未測） | なし | 参考値 |

html5ever 解析の未達について（Explain the Number）: 同じページで html5ever→RcDom のみの計測は 12.5 ms の回があり、セッション中の他作業（並行ビルド等）と4コアの競合で 16〜17 ms まで振れる。支配要因は html5ever のトークナイザとツリー構築そのもので、自前 TreeSink 化とワンショット入力でも 16.5 ms が下限だった。互換モードは目標内であり、段階8で criterion による管理された再測定を行う。目標未達として隠さず記録する。

選択の一致: `cargo test -p rustscrapling-select` の fixture 試験で、互換モードが oracle の正解データ88件（CSS 59 + XPath 29、エラー症例含む）と 100% 一致。既定モードとの差30件は docs/COMPAT.md に分類済み（tbody 補完と空白テキストの2クラスのみ、選択要素の集合に差なし）。セレクタ生成は本家の test_selector_generation の8症例＋id 短縮2症例を css/xpath・full/短縮の全組合せと往復選択で再現した。

## 段階2 adaptive（2026-11-02、Windows PC上の WSL2）

**互換性検証:** 本家固定コミットから生成した `fixtures/stage2_*.json` と `fixtures/oracle_storage.db` を使用。WSL Ubuntu 24.04、Rust 1.99.1、libxml2 2.9.14 を利用し、`cargo test -p rustscrapling-adaptive -p rustscrapling-cli --offline` で、Unicode文字列・タグ列・autojunk境界を含む `SequenceMatcher` 10,000件×3種が Python の `difflib` と **30,000/30,000件完全一致**。独立した Python 3.12 の `round(x, 2)` 正解データ **8,003/8,003件一致**。正解データの `element_to_dict`、`find_similar`、`find_by_text`、`find_by_regex`、スコア、`relocate(percentage=0,40)`、登録可能ドメイン、Python本家の SQLite BLOB 読込を照合。CLIの `select` / `similar` / `relocate` / `select --adaptive` を本家DBで実行し、さらに `--auto-save` でRustが保存したSQLite BLOBの読み戻し（BLOB/TEXT両対応）も通過。`python oracle/verify_stage2.py` による本家側からRust生成DBへの逆方向読込・JSONバイト単位の一致・再特定にも成功。**注意:** ローカルの別途インストール済み Python Scrapling は 0.4.9 であり、計画が要求する0.5固定コミットと同じものではない。追加の `round` 正解データはCPython標準関数だけを使って生成し、既存のScrapling正解データは再生成していない。

**性能測定条件:** AMD Ryzen 7 7735HS（8コア16スレッド）、WSL2 Ubuntu 24.04、メモリ7.8GiB、Rust 1.99.1。`[profile.release] lto = true`、`CARGO_BUILD_JOBS=2`、Rayonは既定スレッド数、libxml2互換DOM、付録Aの2000商品・約416KB合成ページを使用。`cargo run --release -p rustscrapling-adaptive --example bench_adaptive --offline`。`std::time::Instant` による各1回ウォームアップ後の best-of-3（relocate）、best-of-5（検索）、HTML解析時間は除外。共有Windowsホスト上の他のCargoビルドと負荷が重なったため変動があり、Criterionによる負荷を抑えた再測定は未実施。段階1のMuse VMおよび本家基準値との**同一環境・同一日の直接比較ではない**。

| 処理 | 今回の実測（ms） | 段階2目標 | 判定 |
|---|---|---|---|
| `relocate`（最初のreleaseビルド直後） | 111.25 | ≤50 | 未達 |
| `find_by_text`（同上） | 8.03 | ≤5 | 未達 |
| `find_similar`（同上） | 12.65 | ≤3 | 未達 |
| `relocate`（同一バイナリ再実行3回） | 85.50 / 111.94 / 88.86 | ≤50 | 未達 |
| `find_by_text`（同上） | 2.42 / 3.87 / 2.57 | ≤5 | 各回達成 |
| `find_similar`（同上） | 11.01 / 12.06 / 9.77 | ≤3 | 未達 |
| `relocate`（同一兄弟タグの厳密スコア最適化後、1回） | 49.53 | ≤50 | 単回達成、再測定要 |
| `find_by_text`（同上） | 7.01 | ≤5 | 未達 |
| `find_similar`（同上） | 15.09 | ≤3 | 未達 |
| `relocate`（短い入力インデックス＋属性類似度メモ化後のrelease再ビルド直後） | 51.73 | ≤50 | 単回未達 |
| `find_by_text`（同上） | 6.66 | ≤5 | 未達 |
| `find_similar`（同上） | 8.49 | ≤3 | 未達 |
| `relocate`（最終releaseバイナリ再実行3回） | 33.66 / 35.83 / 33.46 | ≤50 | 各回達成 |
| `find_by_text`（同上） | 5.85 / 6.28 / 3.23 | ≤5 | 1/3回達成 |
| `find_similar`（同上） | 9.38 / 6.12 / 6.65 | ≤3 | 未達 |

最終実装は `relocate` を追加実測3回とも50ms以下に収めた。ただし、共有ホストの負荷変動があるため、管理された専用環境での Criterion 計測による確認が残る。`find_by_text` は3回中2回、`find_similar` は3回とも段階2の目標未達。特に類似検索は `str_ratio` の小配列用インデックスと属性値の計算結果メモ化後でも目標と差がある。対象選択クレートの速度改善は段階2担当範囲外であり、この結果を未達として記録する。

### G-09 fuzz再実行（2026-11-29、統合SHA `a3d74dc`）

GitHub Actions `ubuntu-24.04`、`.github/workflows/g09-fuzz.yml`（cargo-fuzz、nightly、libFuzzer＋AddressSanitizer、`-max_total_time=3600 -timeout=30 -rss_limit_mb=2048`）、run 46166098216。

| target | 実行回数 | 秒 | クラッシュ/メモリ違反/timeout |
| --- | --- | --- | --- |
| html_parse | 1,412,112 | 3601 | 0 |
| selectors | 5,745,763 | 3620 | 0 |
| adaptive | 1,203,474 | 3601 | 0 |
| markdown | 344,875 | 3601 | 0 |

このSHA以降に入った変更（extract・partials・CLI・session等）は対象外。GA判定前に最終SHAで再実行する。

## 2026-11-29 G-05 / G-08 実ネットワーク150URL・並列8の本家比較（`agent/g05`）

G-05「同一150URL・同一並列数8・同一取得条件の完了時間が本家以下」とG-08「150ページ並列8のRust本体の最大RSS≤256MiB」を、localhostではなく実ネットワークで測った。ジョブは`.github/workflows/g05-real-crawl.yml`（`workflow_dispatch`と`agent/g05`・`integration/20261128`の関連パス変更で起動）、計測は`bench/compare_real_crawl.py`（標準ライブラリのみ）。ページ取得・本家の実行・Rustの実行をすべて同一runner・同一時間帯に行い、このPCからはページを取得していない。

### 150URLの選定規則（`bench/g05_urls.txt`、115ホスト）

1. `bench/corpus.toml`で`allowed_for_testing = true`の**141件すべて**を使う。`allowed_for_testing = false`（商用サイト等）の59件は使わない。
2. corpusが許すのは141件で150に足りないため、**corpus順で最初の「許可済みホストのうち静的エントリを1件だけ持つホスト」9件**について、そのサイトルート`https://<ホスト>/`を追加して150件にする。追加URLは既に許可済みのホストに1リクエスト増やすだけで、新しいホストは増えない。
3. 並びはホスト単位のラウンドロビン（残り件数の多いホストから、直前と同じホストを避けて選ぶ決定的な貪欲法）。**隣接する同一ホストは0組**で、同時8並列でも同じホストへの同時接続は最大1〜2本に収まる。
4. 一覧は`python3 -B bench/compare_real_crawl.py --select --out bench/g05_urls.txt`で再生成でき、CIは実行前に`diff`で「一覧が選定規則どおり」であることを確かめる。**結果を見てURLを差し替えない**。

負荷対策として、Rustの`delay_ms`と本家の`download_delay`をどちらも1000msにして**同一ホストへの開始間隔を1秒以上**あけ、robots.txtは最初の診断だけ遵守させた（gate計測は双方の既定である`obey_robots=false`／`robots_txt_obey=False`。既定を揃えるため）。1回の実行は150リクエスト、ジョブ全体で約20実行（約3,000リクエスト）に留まる。

### 計測方法

- 同一runner（GitHub Actions `ubuntu-24.04`、4 vCPU）で、本家Scrapling v0.5（固定SHA `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`、隔離venvに`pip install ./upstream-scrapling[fetchers]`）の`Spider.start()`（`FetcherSession`、1URL 3試行）と、Rustの`rustscrapling crawl <spec>`（`max_depth=0`で150シード、`max_pages=150`、`concurrency=8`、HttpClientの既定で1URL 3試行）を**交互に5回ずつ**実行する。
- 記録するのは、プロセス全体の実時間、プロセスツリーの`VmRSS`最大値（/procを10ms間隔で集計）、2xxで返ったURL数、**失敗したURLと理由の全一覧**。失敗した回は比較から除外せず、そのまま記録する。
- 判定は「Rustのp50 ≤ 本家のp50」かつ「Rustの成功数中央値が本家の成功数中央値−許容差（本家自身のrun間ばらつき、最小2URL）以上」。URL単位の差分は常に出力する。速く見せるために失敗URLを落とすことはできない。

### 結果（commit `5d0b812`、run `46190589313`、2026-11-28T21:14Z開始・24分）

| 構成 | Rust p50 / p95 | 本家 p50 / p95 | Rust 最大RSS | 本家 最大RSS | Rust 成功 | 本家 成功 |
| --- | --- | --- | --- | --- | --- | --- |
| **gate計測**（per-host 1000ms、robots off、5回交互） | **34.494s** / 37.016s | **30.980s** / 31.509s | **48.4MiB** | 95.8MiB | 139（5回とも） | 140〜141 |
| pacingなし（2回交互、診断） | 43.706s / — | 21.218s / — | 48.6MiB | 100.4MiB | 137〜139 | 140〜141 |
| 本家1試行（3回交互、診断） | 55.313s / — | 31.466s / — | 49.0MiB | 97.3MiB | 138〜139 | 140〜141 |
| robots遵守（各1回、診断） | 92.236s | 66.165s | 50.2MiB | 105.0MiB | 137 | 140 |

生データは`bench/results/g05_real_5d0b812.json`（gate）、`g05_real_5d0b812_no_pacing.json`、`g05_real_5d0b812_upstream_1attempt.json`、`g05_real_5d0b812_robots_on.json`。

**G-05: FAIL（実ネットワーク）。** 同一150URL・同一並列8・同一間隔で、Rustのp50は34.494s、本家は30.980sで**Rustが11%遅い**。成功数は139対140〜141で、差は許容内（同一のbot対策10件は双方失敗）。5回とも同じ139件で、URL単位の差は`https://www.w3.org/`と`https://www.w3.org/TR/html52/`の2件（Rustは403、本家は200）。localhost計測（`29ae0df`、150URL×8、遅延0ms）ではRust 0.105s・本家0.687sだったので、差はプロセス内の処理ではなく**実ネットワークのトランスポート層**にある。

**G-08: PASS（実ネットワーク）。** Rustのプロセスツリー最大RSSは全4構成・全実行で**46.6〜50.5MiB**（本家92.3〜105.0MiB）で、上限256MiBに対して十分小さい。localhost（18.0MiB）と合わせて条件を満たす。

### 遅さの内訳（計測で分かったこと）

- 150URL/8並列は18.75ラウンドなので、1ラウンドあたりRust 1.84s・本家1.65s（gate計測）。pacingを切るとRust 1.68s・本家1.13sで、**1リクエストあたりRustが約0.5〜0.55s遅い**。
- 本家の`download_delay`は「リクエストごとに1秒sleep」なので、150リクエスト/8並列で最低約18.75sを必ず払う。Rustの`delay_ms`はホスト別の開始間隔なので、115ホストを巡回するこの150URLではほとんど待たない。そのためpacingを入れると本家だけが約18.75sを上乗せし、差は10.3s（pacingなし）から3.5s（gate計測）に縮む。politenessの条件を揃えた上でRustが遅いのは、待ち方の差し引き後も残る1リクエスト約0.5sの分。
- robots.txtを遵守させるとRustは+57.7s（34.5→92.2s）、本家は+35.2s（31.0→66.2s）。本家は開始時にホスト分のrobots.txtを並列に先読みするが、Rustは取得ループの中でホストごとに逐次`robots_allowed`をawaitするため、115ホスト分の往復が直列に乗る（`crates/rustscrapling-spider/src/lib.rs`のバッチ組み立て。spiderは別担当のため本ブランチでは変更していない）。
- 到達不能ホストを含む時間帯の計測（run `46186833303`、commit `7866345`、`bench/results/g05_real_7866345_unreachable_host.json`）ではRust 92.712s・本家111.592sでRustが速い。ただしこれは`https://www.gnu.org/`と`https://www.gnu.org/software/bash/manual/bash.html`が接続タイムアウト（30秒×3試行）し、双方とも約90秒の床に張り付いた状態で、本家はさらに1リクエスト1秒のsleepを上乗せしただけ。**速度差の証拠には使わない**（同じSHAでも時間帯で結果が変わることを示す記録として残す）。
- 上記のとおり、遅さの原因は`crates/rustscrapling-http`の実ネットワーク経路（1リクエストあたりのDNS解決・接続確立・TLS/HTTP2ネゴシエーションのどこか）にあり、CLI・daemonの側ではない。httpクレートは別担当が変更中なので、本ブランチでは製品コードを変更せず、原因の候補と次に取る計測を`docs/archive/GA_GATES.md`と担当レポートに記した。

### 限界

- 実サイトの応答は時間帯で変わる。gate計測と同じSHAでも、到達不能ホストが1つあるだけでp50が約3倍になる（上の`7866345`の記録）。だから1回の窓だけで「本家より速い/遅い」を一般化しない。
- Rustの403（`www.w3.org`2件）はヘッダ・指紋レベルの差で、G-05の時間比較とは別の論点。http層の担当が確認する。
- 計測はHTTPのみ（ブラウザ・JSなし）。bot対策ページ10件は双方403/503/522で失敗し、その分は双方の時間に含まれる（落としていない）。

### G-10 長時間試験（5.5時間、2026-11-29、統合SHA `b006c4a`）

GitHub Actions `ubuntu-24.04`、`.github/workflows/g10-soak.yml` run 46178194836、`bench/soak.py --duration 19800`（Chrome、loopbackサイト）。

| 項目 | 値 |
| --- | --- |
| 実行時間 / サイクル | 19,803秒 / 32,505 |
| 失敗 | 0 |
| 最大RSS（daemonプロセスツリー） | 24.1MiB |
| 後半の傾き（/h） | RSS 0.07MiB、FD 0、プロセス 0、一時プロファイル 0.07 |
| 停止後 | 孤児プロセス 0、一時プロファイル 0 |
| p50（ms） | browser_open 249、browser_fetch 37、http_request 12、cli_get 11 |

G-10の合格条件は24時間連続。hosted runnerの6時間上限のため本結果は部分証跡。
## 2026-11-29 G-05 再計測: 遅さの原因は接続ではなくクロールの待ち合わせだった（`agent/perf`）

同じ150URL・並列8の比較（`bench/compare_real_crawl.py`、`.github/workflows/g05-real-crawl.yml`）で、前回FAILしたG-05の原因を要求単位で計測して特定し、直した。結論は**実ネットワークの接続ではなく、8件そろって全部終わるまで次を出さないバッチ待ち合わせ**だった。要求ごとの所要時間は前回の計測時点ですでにRustの方が速い。

### 計測点を足した

- `crates/rustscrapling-http`に、既定は無効の要求トレースを追加した（`RUSTSCRAPLING_HTTP_TRACE=<ファイル>`）。要求ごとに、DNS解決時間（固定表のヒットか再解決か）、TTFB、本文時間、合計、接続が新規か再利用か（同じ局所ソケットアドレスか）、ネゴシエートされたプロトコル（h1/h2/h3）、試行回数、応答バイト数をNDJSONで書く。`RUSTSCRAPLING_HTTP_TRACE_PROBE=1`では同一オリジンへの別接続でTCP接続とTLSハンドシェイクを測る。URLは資格情報・クエリ・フラグメントを落とし、`authorization`・`cookie`・`proxy-authorization`・`set-cookie`・`x-api-key`は書かない。
- `bench/compare_real_crawl.py`は、Rustのトレースと本家`FetcherSession`の要求ごと実時間（どちらも接続・TLS・リダイレクト・再試行・本文全体を含む同じ範囲）をURL単位で突き合わせ、`per_request`節に分布と対比表を残す。CIはこのほかに、プローブ実行、送信ヘッダのlocalhost echo、`tls.peet.ws`でのTLS/HTTP2指紋、`www.w3.org`のプロファイル別statusを記録する。

### 分かったこと（要求単位）

修正前のコード（commit `6568554`、run `46196150522`）の計測:

| 指標（150URL×5回=750要求） | Rust | 本家 |
| --- | --- | --- |
| 要求ごと total p50 / 平均 / p95 | **106.1ms / 316.4ms / 752.0ms** | 122.2ms / 597.6ms / 946.2ms |
| 新規接続のTTFB p50（件数） | 112.6ms（577） | — |
| 接続再利用のTTFB p50（件数） | 27.8ms（160） | — |
| DNS解決 p50 / p95 | 1.4ms / 110.4ms | — |
| プロトコル | h2 685・h1 65 | h2/h1（curl_cffiのネゴシエーション） |

- 新規接続のTTFB（112.6ms）に対し再利用は27.8msで、**接続プールは効いている**。DNS（p50 1.4ms）とTCP/TLSプローブ（p50 10.8ms／12.2ms）も特別に遅くない。HTTP/3は既定（`Protocol::Auto`）では試さないため、QUICの待ち時間は発生していない。
- 一方、同じ150URLの要求時間の合計/8は**5.93s**なのに実時間は**32.4〜34.7s**だった。バッチ（8件）ごとの最大値の和は**31.0s**で、実時間はこちらに一致する。**1件の遅い要求が他の7スロットを止めていた**（`nowsecure.nl`の19.6sが典型）。

### 直したこと

1. `crates/rustscrapling-spider`の`crawl`をバッチ待ち合わせからパイプラインへ変えた。1件終わるたびに枠を埋め直し、同時実行数・URL・per-host間隔・失敗の扱いは変えない。進行中要求は`scheduler`のスナップショットが保持するので、チェックポイントの意味論（D-019）は変えていない。ソフトなpauseは進行中を排出してから停止し、force_stopは即時停止する。
2. robots.txtをホスト単位で先読みするようにした（待ち行列にあるホスト分を並列8で取得し、ホストごとに1回）。robots遵守時の追加時間はRust +57.7s（34.5→92.2s）から+26.5s（6.6→33.1s）に縮んだ。
3. エミュレーションの`accept-encoding`を直した。wreqの伸張レイヤーが`zstd,gzip,deflate,br`を送っており、実際のChrome/Firefoxが送る`gzip, deflate, br, zstd`と順序も区切りも違っていた。wreq-utilの`emulation-compression`featureを有効にしてプロファイル本来の値を送る（追加クレートなし、`Cargo.lock`不変）。

### 結果（commit `99b71f1`、run `46203171916`、2026-11-28T23:46Z開始・16分）

| 構成 | Rust p50 / p95 | 本家 p50 / p95 | Rust 最大RSS | 本家 最大RSS | Rust 成功 | 本家 成功 |
| --- | --- | --- | --- | --- | --- | --- |
| **gate計測**（per-host 1000ms、robots off、5回交互） | **6.634s** / 7.586s | **48.296s** / 54.770s | **52.0MiB** | 97.2MiB | 140（139〜140） | 141（139〜142） |
| pacingなし（2回交互、診断） | 4.274s / — | 38.427s / — | 49.2MiB | 100.7MiB | 140 | 141 |
| 本家1試行（3回交互、診断） | **6.125s** / 6.686s | 25.969s / 29.183s | 50.7MiB | 97.6MiB | 140 | 141 |
| robots遵守（各1回、診断） | 33.102s | 54.769s | 54.5MiB | 100.6MiB | 138 | 141 |
| プローブ（各1回、診断） | 7.936s | 29.029s | 49.8MiB | 94.4MiB | 141 | 141 |

生データは`bench/results/g05_real_99b71f1.json`（gate）、`g05_real_99b71f1_no_pacing.json`、`g05_real_99b71f1_upstream_1attempt.json`、`g05_real_99b71f1_robots_on.json`、`g05_real_99b71f1_probe.json`。プローブ実行は別接続を張るため、その時間はgate判定に使わない。

**G-05: PASS（実ネットワーク）。** 同一150URL・同一並列8・同一間隔で、Rust p50 6.634s／本家 p50 48.296s。本家の時間は同じURLでも窓により29〜82sまで動くので、試行数を揃えた「本家1試行」でも比べた（Rust 6.125s／本家25.969s、4.2倍）。成功数はRust 140（139〜140）／本家141（139〜142、ばらつき3が許容差）、URL単位の差は`www.w3.org`2件のみで、Rustが失敗したぶんは時間に含めたまま（落としていない）。

**G-08: PASS（実ネットワーク）。** gate構成のRust最大RSSは52.0MiB（本家97.2MiB、上限256MiB）。全5構成で49.2〜54.5MiB。

### `www.w3.org`の403はCloudflareのbot判定（TLS指紋）だった

- Rustの403応答本文はCloudflareの`<title>Just a moment...</title>`（マネージドチャレンジ）。ヘッダやHTTP版の不一致ではない。
- プロファイル別（同一runner・同時刻）では`chrome_147`・`chrome_142`・`chrome_131`が2件とも403、`firefox_135`は2件とも200。HTTP版はRustも本家もh2。
- `tls.peet.ws`で見た指紋: Rustの`chrome_147`と`firefox_135`は同じja4 `t13d1516h2_8daaf6152771_d8a2da3f94cd`（暗号16個）で、本家curl_cffiのChromeは`t13d1517h2_8daaf6152771_cb7bf5808d99`（17個）。HTTP/2指紋（akamai）は3者同一。
- つまりwreq 0.16.3のプロファイルはChromeのClientHello（暗号集合とsignature_algorithms）を再現できておらず、Cloudflareは「Chrome」の申告と実体の不一致を弾いている。同じClientHelloはFirefoxとして通る。`accept-encoding`の不一致は直したが403は変わらなかった。
- この差は依存クレート（wreq / wreq-util / btls）のプロファイル側にあり、正しいChromeの値をこの作業ツリーから推測して固定すると、現在通っているサイトを壊す危険の方が大きい。**残る既知差**として記録する。G-05の成功数判定（許容差3）には影響しない。

### 限界 / 未確認

- 実サイトの応答は窓で変わる。本家は同じ150URLでも29.0〜82.4sまで動いた（gate計測の5回は44.1〜54.9s）。1回の窓で一般化しない。
- robots遵守は各1回だけ（Rust 33.1s/138、本家54.8s/141）。時間はRustが速いが成功数が3件少ないためgate規則ではFAIL判定。差の内訳は`www.w3.org`2件と`datatracker.ietf.org`で、いずれもRustがrobots.txtを取得できず（w3.orgのrobots.txt自体がCloudflareの403）「方針を確立できないときは拒否」に倒れたため（Rustの`robots_disallowed`は9件）。本家は取得できないrobots.txtを許可として扱う。robots遵守そのものの意味論の差で、gate構成（robots off）の判定には影響しない。
- プローブは1回だけ。TCP/TLSの分布は毎回同じ傾向（p50 16〜17ms）だが、窓による差は未計測。
- `www.w3.org`の403は原因を特定したが未解決（依存側のプロファイル修正待ち）。

## 2026-11-30 統合(5ec654a→): 6担当分の取り込みとゲート判定

| 担当 | 最終SHA | CI run | 要点 |
| --- | --- | --- | --- |
| G-01引数(`agent/g01-args`) | `acc695f` | 46220244496 | `--block-ads`(広告ドメイン3,526件をpinから機械抽出+実Chrome E2E)、`additional_args`(CDP 13キー対応・他は型付き拒否)、network記録範囲(1000件/1MiB/20MiB、可変上限)。EVIDENCE 5行更新 |
| prettify+save(`agent/g01-unsupported`) | `b772242` | 46220745103 | libxml2 2.14.6 HTMLダンパ移植(28実ページ・94,679要素でlxml一致)、`Selector.save`は`AdaptiveStorage` trait注入。EVIDENCE: verified 354→357、unsupported 11→8 |
| Ladder配線(`agent/ladder-wiring`) | `90679ae` | 46221028570 | CLI/MCPの全browser取得経路が既定Obscura+Chromeフォールバック。切替理由を`protocol`に`fallback=chrome; reason=…`で記録、決定的E2Eで実証 |
| HTTP指紋+DoH(`agent/http-fingerprint`) | `02d9082` | 46221911716 | 429の原因はwreq ClientHelloの旧ALPS codepoint `0xCA34`欠損(D-025の「暗号16対17」は読み違いと訂正、修正はwreq側)。http層に`DohResolver`実装(redirect各hopをDoHでpin)。G-04 static再計測 run 46222755120: 117/117 |
| G-03外部実測(`agent/g03-external`) | `62e2794` | 46218295580 | 実Chromeで6検知ページを製品経路で測定しartifact化。`webdriver=false`全6、sannysoft `failed`セル0、browserscan `Normal`、nowsecure通過。D-029 |
| G-10 chain(`agent/g10-chain`) | `2638fc4` | 46229049010 | 5段×5時間の24h chain+境界の資源増加機械判定。短縮スモーク3段緑(境界2/2、失敗0)。24hフルを起動: run 46238391992 |

- 統合`5ec654a`で全workflow緑(RustScrapling verification push/PR・Windows build・G-06・G-13)。
- ゲート判定(所有者委任): **G-03・G-04・G-11・G-12をPASS**、G-10は24h実行中、G-01はPARTIAL継続(verified 357/394・partial 29・unsupported 8)。判断記録は`docs/DECISIONS.md`(G-11残余承認・G-01対象外判断・G-12実機承認・D-028〜D-033)。

## 2026-11-30 第2波統合: G-01残作業の開片(verified 357→365)

| 担当 | 最終SHA | CI run | 要点 |
| --- | --- | --- | --- |
| args-wiring2 | `849fbbb` | 46243150152 | MCP `additional_args`実動作化(拒否は起動前)、CLI `--dns-over-https`をChromium起動フラグへ(Obscuraは名前付き拒否・Chrome primary)。EVIDENCEのmcp 3行+cli行を更新 |
| fp-determinism | `f58b46c` | 46238990379 | fingerprint表の決定性・整合・pin一致試験(399行)。unsupported 2件をverifiedへ昇格 |
| w1-showpage | `7d9ca89` | 46240756448 | `view`が`$BROWSER`未設定でも既定ブラウザで開く(xdg-open/open、失敗は握って続行、引数は自前生成パスのみ) |
| w1-selector | `35ac94f` | 46241304838(5/6、parityは統合時再生成) | `Selector.attrib`が`AttributesHandler`相当に、`body`がstr/bytes区別に。fetchの生body空文字化バグ修正 |
| w1-logger | `e3e9741` | 46241448601 | `asctime`をローカル時刻へ(localtime_r/localtime_s、libcはlock既存)。TZ固定の決定的試験 |
| w1-docs(調査) | — | — | stale 2行(CLI.install/CLI.shell)をverified化、#17/#26はpartial維持と判定、9 kwarg配置表とverified基準・差分承認の下書き |

- EVIDENCE: **verified 365 / partial 22 / unsupported 7 / unmapped 0**。行の適用は統合時に親が実施(check_evidence.py・audit_parity.pyの--checkとM0テスト14件緑)。
- `convert_response`はPlan 1.2のScrapy対象外に合わせunsupported(`scrapling_response`と一貫)。
- **D-035**: verified基準の明文化、状態ファイル/URL伏字/CfT/IPython/fingerprintの差分承認、認証付きproxyとIndexedDBの実装判断、`init_script`実装判断、`page_action`/`page_setup`対象外判断を記録。
- 残りはpartial 22件(W2 parser・W3 browser/MCP・W4設計へ分割済み。仕分けは`_workspace/agent-kit/reports/partial-survey/report.md`)。

## 2026-11-30 W5: セキュリティレビューとG-01完成(verified 387/394、partial 0)

- **W5セキュリティレビュー(GLM 5.3、high 0/medium 2/low 5)**: `_workspace/agent-kit/reports/w5-security-review/report.md`。指摘は全対応:
  - M-1(THREAT_MODEL陳腐化): IndexedDB実装・認証付きproxy実装へ更新。uidゲートの再試行は参照ミス時のみに限定(`PeerGate`の3値化)。
  - M-2(ローカル文書タブの外部送信ゼロに直接証拠なし): モックCDPでabort分岐を実行(`failRequest` 6件固定、破壊確認で`left:0/right:6`で落ちることを実証)、実Chrome E2Eで要求行カウント=不増を固定(`agent/w5-medium`)。
  - low(資格情報proxy×ガード拒否・`Fetch`非有効化・非HTML本文の厳格decode): 試験追加と、非HTMLを寛容decodeへ(上流`convertor.py`の規則に一致、`agent/u3-binary`)。
- **EVIDENCE最終状態: verified 387 / partial 0 / unsupported 7(全てPlan 1.2対象外・D-035記録) / unmapped 0**。第2〜5波の全実装単位(21単位・子エージェント22本)を統合。
- G-01を**PASS判定**(所有者委任判断、基準はD-035に明文化)。台帳の他ゲートはG-10(24h soak実行中)を残しPASS。

## 2026-12-01 G-10 24時間耐久の完成とGA到達

- **run 46320073331**（head `fb3c44b`、5段×5時間chain）: **90,037.8秒（25.01時間）連続・101,802サイクル・操作失敗0**。段の境界では作業ディレクトリ全体（state・学習DB・累積JSONL・チェックポイント）をartifactで受け渡し、handoff probe 4回全ok（前段stateを新daemonで`load-state`し復元値を記録）、boundary gate 4/4 ok（前段末尾10サンプルと当段先頭5サンプルの中央値比較: RSS/FD/プロセス/Chrome/一時プロファイル/state数/学習DB、停止後は孤児プロセス0・一時プロファイル0）。
- リーク傾き（D-036の四分位中央値スロープ）: RSS 0.04MiB/h・一時プロファイル 0.0/h・FD/プロセス/Chrome/学習DB 0.0/h、いずれも上限内。最大RSS 24.7MiB（上限256MiBの約1/10）。初回run 46238391992は一過性ティアダウン観測をleast-squaresが偽陽性と読み、D-036で判定統計を修正した経緯を含む。
- 適格フラグはD-037: 集計コードのオフバイワン（自段を数える前の`segments`判定）を修正し、実測アーティファクトから再導出して7条件すべて真。26時間の再実行は追加情報を生まないため不要と判断。
- **これによりG-01〜G-13の全13ゲートがPASS。GA（本家Scrapling v0.5の機能互換・性能・品質・耐久の総合達成）を宣言する。** 統合ブランチ `integration/20261128` のPR #6 がマージ対象。

## 2026-12-01 stealth/ソルバ改善後のG-04再計測(run 46630535704、head `8388397`)

| モード | RustScrapling | 本家 | 差 |
| --- | --- | --- | --- |
| static | 117/141 | 116/141 | +0.7pt |
| browser(Chrome) | 124/141 | 120/141 | +2.8pt |
| 既定(Obscura+Chromeフォールバック) | **125/141** | 120/141 | **+3.5pt** |

- カテゴリ差(既定): academic+1・bot-challenge+1・js-rendered+1・news+1・other+1、他0。**8カテゴリすべて本家以上を維持**。
- 前回(GA時、`e7fd628`)は125/120と同率+3.5pt。差分の内訳が変わった(js-rendered+2・docs+1等、stealth改善の効果と窓揺れ)。
- 統合済み改善: UA-CH `userAgentMetadata`(指紋表から導出)・outer* = screen整合・`Runtime.enable`送信除去(検知実測でrebrowser runtimeEnableLeak 🟢、run 46619148797)・`solve_cloudflare`再試行3回と待機の本家一致・U3受理層(空本文/JSシェル/204を成功にしない)。
- wreq旧ALPS codepoint `0xCA34`欠損(D-030)は依存側未解決のため、staticのflask間欠429は継続。
