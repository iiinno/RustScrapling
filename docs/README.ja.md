<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/brand/wordmark-dark.svg">
    <img alt="rustscrapling" src="../assets/brand/wordmark.svg" width="520">
  </picture>
</p>

# RustScrapling 日本語ガイド

英語版の [README.md](../README.md) と同じ構成です。細かいオプションは `rustscrapling --help` を見てください。

## これは何か

RustScrapling は、リサーチ用のエージェント向けに作った、Rust 製の単一バイナリです。ウェブページの取得と抽出を行います。Python 製の [Scrapling](https://github.com/D4Vinci/Scrapling) v0.5（コミット `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0` に固定）を Rust で作り直したもので、次の機能があります。

- 取得の 3 段: 素の HTTP、CDP（Chrome DevTools Protocol）で動かすヘッドレスブラウザ、画面ありのブラウザ。
- CSS/XPath のセレクタと、id を付けて保存した要素を後から探し直す Adaptive 再特定。
- TOML で指定する、範囲を限ったクロール（中断と再開ができる）。
- CLI、セッションを預かるローカル daemon、MCP サーバ（本家と同じ 16 ツール）。

本家の Python 版はテストの比較対象としてだけ使い、製品のコードは Rust です。未実装のオプションは成功を装わずに型付きのエラーを返します。設計の原則は [docs/PRINCIPLES.md](PRINCIPLES.md)、計画は [Plan.md](../Plan.md)（v5）、現在の状態は [docs/STATUS.md](STATUS.md) にあります。

## 本家 Scrapling との違い

- **Obscura が既定で、Chrome は Cloudflare のときだけ。** ブラウザ段は [Obscura](https://github.com/h4ckf0r0day/obscura) を既定で使います。Chrome を起動するのは Cloudflare の challenge が出たページだけです。画面ありの段も Cloudflare のときだけ使います（[docs/DECISIONS.md](DECISIONS.md) の D-041、D-044）。Chrome が通した clearance は、同じホストへの後続の取得で HTTP のまま再利用します。
- **HTTP、ブラウザ、Headed の自動の段階上げ。** `rustscrapling auto` は HTTP から始め、本文が薄いときやブロックされたときに上の段へ上がります。
- **daemon がホストごとの段を学習する。** daemon はホストごとに通った段を覚え、再起動の直後と 10 分ごとに HTTP から試し直します（D-050）。`rustscrapling learning` で、この統計（ドメイン単位で、URL や本文は含まない）を書き出し・読み込みできます。
- **MCP サーバ。** `rustscrapling mcp` は、本家の `tools/list` と同じカタログを stdio または streamable HTTP で提供します。
- **playbook、調整用のプロファイル、proxy の切り替え（`extensions/limitbreak/`）。** ドメイン別の playbook（`preferred_tier`・ヘッダ・`wait_selector`・`extract_selectors`）は、事前に索引を作って常に照合します。`--profile low-load|reliability|research` で同時接続数・待ち時間・再試行を調整できます。`RUSTSCRAPLING_PROXIES` に一覧を書くと、Rust 実装の重み付き選択で proxy を切り替えます（状態ファイルは `$XDG_STATE_HOME/limitbreak/` 配下に `0600` で保存し、`/tmp` は使いません）。どれも `fetch`・`auto`・`daemon`・`mcp`・`crawl`・`research` で同じように効きます（D-060、D-062）。
- **オプトインの LimitBreak モード。** サイトの意思を越える機能だけを `--limitbreak`（または `RUSTSCRAPLING_LIMITBREAK=1`）の後ろに置いています。robots.txt を無視する `speed` プロファイルと、チャレンジを検出したときだけ外部の解決手段を呼ぶ challenge hook の2つです（D-062）。
- **互換の範囲。** 本家の 7 項目は意図して未対応です（IPython ベースの shell の内部や Scrapy 連携など）。理由は [docs/compat/EVIDENCE.md](compat/EVIDENCE.md) にあります。挙動の違いは [docs/COMPAT.md](COMPAT.md) にあります。ボット対策を越えられるかはサイト次第で、保証はしません。

## 導入

リリースのバイナリを入れる方法(推奨)と、ソースからビルドする方法があります。どちらの場合も、`rustscrapling install obscura` で既定のブラウザを入れます。

### リリースのバイナリ: Linux x86_64(推奨)

**まだリリースを公開していません。次の手順は v0.1.0 の公開後に使えます。** それまではソースからビルドしてください。

```sh
curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh
```

[scripts/install.sh](../scripts/install.sh) は、最新の GitHub Release からアーカイブを落とし、`SHA256SUMS` と照合し、そのマシンでバイナリが動くことを確かめてから `~/.local/bin` に置き、`rustscrapling install obscura` を実行します。`sudo` は使いません。版は `RUSTSCRAPLING_VERSION=v0.1.0`、置き場所は `RUSTSCRAPLING_INSTALL_DIR` で変えられます。

Linux 版は Ubuntu 24.04 でビルドします。glibc 2.39 以上と `libxml2.so.2` が必要です(ないときは `sudo apt-get install libxml2`)。Debian 12(glibc が古い)と、`libxml2.so.16` しか配っていないディストリビューション(例: `libxml2-legacy` を入れていない Arch Linux)では動かないので、ソースからビルドしてください。macOS と ARM の Linux 向けのバイナリはありません。

### リリースのバイナリ: Windows x86_64

**まだリリースを公開していません。次の手順は v0.1.0 の公開後に使えます。** PowerShell で実行します。

```powershell
irm https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.ps1 | iex
```

[scripts/install.ps1](../scripts/install.ps1) は同じ確認をしたうえで、`rustscrapling.exe` を `%LOCALAPPDATA%\rustscrapling\bin` に置き、`rustscrapling install obscura` を実行します。管理者権限は要りません。`PATH` は書き換えず、追加するためのコマンドを表示します。実行には Microsoft Visual C++ 2015-2022 の x64 ランタイムが必要です(多くの Windows には入っています)。

Windows で自分でビルドするときは、vcpkg で `libxml2:x64-windows-static-md` を入れ、NASM と CMake を用意し、`VCPKG_ROOT` と `VCPKGRS_TRIPLET=x64-windows-static-md` を設定します。手順は [.github/workflows/windows-build.yml](../.github/workflows/windows-build.yml) と同じです。主に試験しているのは Linux です。Windows では CI が CLI をビルドし、Obscura を入れて localhost のページを描画します。

### ソースからビルドする

Ubuntu 24.04 と Debian 12 での手順は、英語版 [README.md](../README.md) の「Install」にあります。CI がその手順をそのまま実行して確かめます。

### ブラウザ

```sh
rustscrapling install obscura   # Obscura 0.2.7(既定のブラウザ)
rustscrapling install           # Chrome for Testing(Cloudflare の challenge 用)
```

どちらも固定した版を落とし、サイズと SHA-256 を確かめて、利用者ごとのディレクトリに展開します。場所は `RUSTSCRAPLING_BROWSERS_PATH` で指定でき、指定がなければ Linux は `~/.local/share/rustscrapling/browsers`、macOS は `~/Library/Application Support/rustscrapling/browsers`、Windows は `%LOCALAPPDATA%\rustscrapling\browsers` です。Obscura は別のプロジェクトなので、再配布するときはそのライセンスを確認してください。

使うブラウザは次の順で決まります。

1. `--cdp-url`、`--obscura-path`、`--chrome-path` のどれかを指定すると、そのブラウザだけを使います。
2. 指定がなければ Obscura を使います。`RUSTSCRAPLING_OBSCURA_PATH`、`rustscrapling install obscura` で入れたもの、`PATH` の順に探します。
3. Chrome は `RUSTSCRAPLING_CHROME_PATH`、`rustscrapling install` で入れたもの、OS の標準の場所の順に探します。Cloudflare の challenge を担当し、Obscura が答えられないときも引き継ぎます。Obscura がないときは Chrome だけを使います。

ブラウザが見つからないときは、`rustscrapling install obscura` を案内する型付きのエラーになります。daemon は起動時にブラウザを探すので、入れたあとは再起動してください。

## クイックスタート

```bash
# 記事を Markdown で取得（HTTP のみ）
rustscrapling get https://example.com --format md

# HTTP から始め、必要ならブラウザ段へ上がる
rustscrapling auto https://example.com --format md

# 保存した HTML から選択
rustscrapling select page.html --css 'article h1::text' --format text

# 本家の `scrapling extract get` に相当
rustscrapling extract get https://example.com page.md
```

出力は既定ではバージョン付きの JSON です。エラーは型付きの JSON で標準エラーに出ます。

## CLI の概要

コマンドは `rustscrapling --help` に出るものだけを挙げます。

| 分類 | コマンド |
|---|---|
| 取得 | `get`、`post`、`put`、`delete`（HTTP のみ）、`auto`（HTTP か、設定済みのブラウザ段）、`fetch`（ブラウザで描画）、`stealth` |
| 抽出 | `select`、`similar`、`relocate`、`selector-gen`、`md`、`extract`、`scrape`（Firecrawl v1 `/scrape` 互換の JSON） |
| クロールと調査 | `crawl`（TOML の仕様。出力は NDJSON、JSON、CSV、XML、WARC も可）、`research`（RustXNG/SearXNG で検索し、並列に取得して、引用付きの Markdown/JSONL を出す）、`replay`（保存した WARC から再現） |
| daemon とセッション | `daemon start/stop/status`、`session`、`network`、`learning` |
| 連携 | `mcp`、`shell`（対話コンソール）、`skills`（同梱のエージェント用 `SKILL.md` を出力）、`plugin`、`vault`（暗号化した資格情報の保管） |
| 準備 | `install`（Chrome for Testing）と `install obscura`。どちらもサイズと SHA-256 を確認して導入する。OS のパッケージは入れない |

```bash
rustscrapling select page.html --css '.product' --id product --auto-save --url https://example.com
rustscrapling relocate changed.html --id product --compat --url https://example.com
rustscrapling fetch https://example.com --obscura-path /path/to/obscura
rustscrapling install obscura --dry-run
rustscrapling daemon start
rustscrapling mcp
```

ブラウザを探す順は「導入」の「ブラウザ」にあります。Obscura には画面ありのモードがなく、`localStorage` の保存と復元もできません。これらの操作は成功を装わず、型付きのエラーを返します。

Python Scrapling との対応は次のとおりです。

| Python Scrapling | RustScrapling CLI |
| :--- | :--- |
| `Fetcher.get(url)` | `rustscrapling get <URL>`、`rustscrapling auto <URL>` |
| `scrapling extract get <URL> out.md` | `rustscrapling extract get <URL> out.md` |
| `Selector.css()`、`.xpath()` | `rustscrapling select <HTML> --css ...`（`--compat` で libxml2 互換） |
| `Selector.relocate()` | `rustscrapling relocate <HTML> --id <ID>` |
| `Spider` | `rustscrapling crawl <spec.toml>` |
| `scrapling mcp` | `rustscrapling mcp` |

## 実測

2026-12-04 に、公平なベンチマーク（[bench/fair](../bench/fair/README.md)、issue #94）で 39 URL × 8 ツール × 5 回を測りました。条件は、1 台のマシン（Ryzen 7 7735HS、EndeavourOS）、住宅用の 1 回線、プロキシなし、1 試行ずつ、1 試行 30 秒まで、試行ごとにツールの順番を回す、です。成功は、許容した状態コードで、返した本文に URL ごとの期待文字列があるときだけです。RustScrapling は main be2a874 のバイナリで、`cold` は URL ごとにプロセスを起動し、`warm` は常駐した daemon を通します。本家 Scrapling は v0.5 です。

| Tool | A docs | B JS | C Cloudflare | D general | All | Success time p50 / p90 (s) | Peak RSS p50 (MB) |
|---|---:|---:|---:|---:|---:|---|---:|
| rustscrapling_cold | 60/60 | 45/50 | 40/40 | 45/45 | 190/195 (97.4%) | 0.30 / 6.73 | 38 |
| rustscrapling_warm | 60/60 | 45/50 | 40/40 | 45/45 | 190/195 (97.4%) | 0.22 / 3.22 | 227 |
| scrapling_fetcher | 59/60 | 25/50 | 30/40 | 40/45 | 154/195 (79.0%) | 0.49 / 1.11 | 59 |
| scrapling_stealthy | 60/60 | 40/50 | 35/40 | 35/45 | 170/195 (87.2%) | 8.07 / 12.87 | 1512 |
| curl_cffi | 60/60 | 25/50 | 30/40 | 40/45 | 155/195 (79.5%) | 0.38 / 0.94 | 43 |
| playwright | 55/60 | 45/50 | 30/40 | 40/45 | 170/195 (87.2%) | 2.80 / 7.26 | 813 |
| camoufox | 60/60 | 43/50 | 30/40 | 45/45 | 178/195 (91.3%) | 7.14 / 12.42 | 1453 |
| crawl4ai | 45/60 | 42/50 | 30/40 | 35/45 | 152/195 (77.9%) | 2.78 / 4.84 | 922 |

分類は、A が文書サイト、B が JavaScript で描画するページ、C が Cloudflare などのボット確認、D が一般と日本語のサイトです。約 10 秒後に描画する `quotes.toscrape.com/js-delayed`（B02）は、どのツールも落とします（issue #98）。warm の daemon は一度起動したブラウザを残すので、RSS が大きくなります（issue #109）。

95% 区間つきの全表、失敗の内訳、計測条件は [bench/results/public/REPORT-20261204.md](../bench/results/public/REPORT-20261204.md) と、同じ場所の `.meta.json` にあります。URL 集合の v2 では、2 つの URL（B03、B07）の期待文字列を直しました。ページのヘッダーの題名で、本文だけを返すツールの出力には含まれないためです。この 2 つは同じバイナリで全ツールを測り直しました。

数値は 1 台のマシン、1 つの回線、1 日の計測です。区間が重なる差を「速い」「高い」とは言いません。

## ライセンスと帰属

プロジェクトのコードは BSD-3-Clause です（[LICENSE](../LICENSE)）。RustScrapling は Karim Shoair 氏の Scrapling（BSD-3-Clause）を作り直したものです。本家とその他の第三者の表示は [NOTICE](../NOTICE) にあり、ライセンス全文は [licenses/](../licenses/) にあります。Obscura と Chrome for Testing は別に取得するもので、それぞれのライセンスに従います。依存関係の一覧は `SBOM.cdx.json` に収めています。バイナリを再配布するときは、依存のライセンスを確認してください。
