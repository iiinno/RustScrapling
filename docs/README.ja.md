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

[docs/STATUS.md](STATUS.md) の、固定した 50 URL（日本語のサイトと、ボット対策のあるサイトを含む）の比較です。成功の判定は、2xx、見える文字が 120 字以上、ボット確認の文言なし、です。

| 対象 | 成功 | 成功時の所要時間（中央値 / 90 パーセンタイル） |
|---|---|---|
| RustScrapling（2026-12-04、run9、main 6e885f7） | 45/50 | 0.65 秒 / 4.7 秒 |
| RustScrapling（2026-12-04、run12、main 75b79ec） | 45/50 | 0.62 秒 / 5.9 秒 |
| 本家 Scrapling v0.5 StealthyFetcher（2026-12-03、run1） | 44/50 | 8.8 秒 / 12.6 秒 |

成功した取得のうち約 7 割は HTTP 段のままです（run12 では 45 件中 34 件）。nowsecure.nl と g2.com は両方が落とします。amazon.co.jp は RustScrapling の結果が揺れ、reddit.com は遅いです（issue #85）。

この数値は 1 台のマシンと 1 つの回線で、小さな URL 集合を測ったものです。2 つのツールを同じ日には測っていないので、統制した比較ではありません。公平なベンチマーク（`bench/fair`、issue #94）は準備中で、結果が出たらこの節を差し替えます。以前この文書にあった速度やメモリの倍率は、再現できる測定結果が公開物にないため削除しました。

## ライセンスと帰属

プロジェクトのコードは BSD-3-Clause です（[LICENSE](../LICENSE)）。RustScrapling は Karim Shoair 氏の Scrapling（BSD-3-Clause）を作り直したものです。本家とその他の第三者の表示は [NOTICE](../NOTICE) にあり、ライセンス全文は [licenses/](../licenses/) にあります。Obscura と Chrome for Testing は別に取得するもので、それぞれのライセンスに従います。依存関係の一覧は `SBOM.cdx.json` に収めています。バイナリを再配布するときは、依存のライセンスを確認してください。
