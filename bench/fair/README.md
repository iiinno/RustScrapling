# 公平なベンチマーク (bench/fair)

RustScrapling、本家 Scrapling v0.5、類似ツールを、同じ URL・同じ時間制限・同じ判定で比べるハーネスです。
仕様は issue #94 のコメント(2026-12-04 決定)に従います。本文抽出の質(段 2)は含みません。

ここにあるのは道具だけです。本番の計測(全 URL × 5 回)はこの README の手順で別に回します。

## 構成

| ファイル | 役割 |
|---|---|
| `urls.toml` | URL 集合。分類 A(静的 12)、B(JS 描画 10)、C(bot 検知ページ 8)、D(日本語 9) |
| `run.py` | adapter を子プロセスで実行して 1 試行 1 行の JSON Lines に記録する |
| `verdict.py` | 8 値の判定と、経路の失敗の分類 |
| `report.py` | 分類 × ツールの集計(標準ライブラリのみ) |
| `adapters/` | ツールごとの adapter。URL を受け取り、状態・最終 URL・本文テキストを JSON で返す |
| `test_verdict.py` | 判定と集計関数の単体試験(ネットワーク不要) |

## 準備

Python の環境とブラウザはすべて `_workspace/bench-venv` に閉じます。`uv` を使います。

```bash
V=/home/inouemasaki/プロジェクト/rustscrapling/_workspace/bench-venv
uv venv --python 3.12 $V
UV_CACHE_DIR=$V/uv-cache uv pip install --python $V/bin/python \
  -e oracle/scrapling-src'[all]' curl_cffi playwright camoufox crawl4ai psutil
export PLAYWRIGHT_BROWSERS_PATH=$V/browsers XDG_CACHE_HOME=$V/cache
$V/bin/playwright install chromium     # 素の Playwright 用
$V/bin/patchright install chromium     # 本家 StealthyFetcher 用
$V/bin/camoufox fetch                  # Camoufox 用
```

本家は `oracle/scrapling-src`(コミット `95cf9019`)から editable で入れます。
RustScrapling は配備済みのバイナリを読むだけで使います(ビルドしません)。

| 環境変数 | 既定 |
|---|---|
| `RUSTSCRAPLING_BIN` | `/home/inouemasaki/services/research-stack/bin/rustscrapling` |
| `RUSTSCRAPLING_OBSCURA_PATH` | `/home/inouemasaki/services/research-stack/bin/obscura` |
| `RUSTSCRAPLING_CHROME_PATH` | `/home/inouemasaki/services/research-stack/chrome/chrome-156.0.8078.80-linux64/chrome-linux64/chrome` |
| `BENCH_VENV` | `_workspace/bench-venv`(リポジトリの親をたどって探す) |

## 実行

```bash
V=/home/inouemasaki/プロジェクト/rustscrapling/_workspace/bench-venv

# 計画だけ確認(URL 数、試行数)
$V/bin/python bench/fair/run.py --list

# 小さな動作確認(2 URL × 全ツール × 1 回)
$V/bin/python bench/fair/run.py --ids A01,B01 --iterations 1 --out /tmp/smoke.jsonl

# 本番(全 URL × 全ツール × 5 回)。メモリを制限し、優先度を下げて回す
systemd-run --user --scope -p MemoryMax=6G nice -n 10 \
  $V/bin/python bench/fair/run.py --network-note "回線の種類 (IP アドレスは書かない)"

# 集計
python3 bench/fair/report.py bench/results/public/fair-*.jsonl
python3 bench/fair/report.py --exclude-unverified bench/results/public/fair-*.jsonl
```

出力は `bench/results/public/fair-<日時>-<sha>.jsonl`(1 試行 1 行)と、同名の `.meta.json`(計測条件)です。
失敗した試行の本文の先頭 400 文字だけを `bench/results/failures/` に残します。ここは `.gitignore` 対象で、コミットしません。

### 主なオプション

`--tools a,b`(ツールで絞る)、`--ids A01,B02`、`--categories A,B`、`--iterations 5`、`--timeout 30`、`--delay 1.0`(試行の間隔)、`--seed 94`、`--venv`、`--out`。

## 試行の条件

- 1 試行 30 秒。超えたらプロセスグループごと KILL して `timeout` と記録します。
- 1 URL につき既定 5 回。URL の順は seed 固定でシャッフルし、各試行のツール順は回転させます(URL ごとに先頭のツールが変わる)。1 ツールを最後まで走らせてから次へ、とはしません。
- 同時実行は 1。プロキシなし。リトライは各ツールの既定のままです(RustScrapling は `--retries 2`、本家は既定値)。30 秒の枠は全ツールに共通で、リトライを含めた総時間として効きます。
- 子プロセスの環境は `env -i` 相当で、渡すのは `HOME`・`PATH`・`LANG` と、そのツールに必要な変数だけです(シェルの `LD_PRELOAD` で Chromium が落ちるため)。試行ごとに一時ディレクトリ(`TMPDIR`)を作って捨てます。
- Router は通さず、各ツールを直接呼びます。
- 事前に URL ごとに 1 回 DNS を引き、失敗していれば `preflight_dns_ok = false` と記録します。

## 判定

1 試行を次のどれかで記録します。HTTP の状態だけでは `ok` にしません。

| 値 | 条件 |
|---|---|
| `ok` | 状態が `allowed_status` にある、`expected_text` が本文にある、見える文字が `min_text_chars` 以上、確認画面の文言がない。すべて満たすとき |
| `captcha` | 本文に確認画面の文言(`Just a moment`、`Verify you are human` など)がある |
| `consent` | 同意画面の文言があり、`expected_text` が見つからない |
| `block` | 状態が 401・403・451 などの 4xx、または拒否の文言(`expected_text` なしで短い本文) |
| `throttle` | 状態が 429 |
| `empty` | 状態は許容範囲だが `expected_text` がない、または文字数が足りない |
| `error` | 5xx、状態なし、接続や DNS の失敗、adapter が JSON を返さなかった |
| `timeout` | 30 秒を超えた、またはツールが時間切れを返した |

経路の失敗(DNS、接続拒否、TLS、プロキシ)は `verdict = error` のまま `error_route = true` を付け、`error_kind` に `dns` か `route` を入れます。
集計では取得層の試行数 n に入れず、別の列に出します。判定の語句は `verdict.py` の先頭にあり、変更したら `test_verdict.py` を回してください。

## 測るもの

JSON Lines の 1 行に、`verdict`、`error_route`、`http_status`、`final_url`(クエリは落とす)、`tier`、`text_chars`、`expected_found`、`elapsed_s`、`cpu_s`、`peak_rss_mb` があります。本文は入れません。

- `elapsed_s`: 起動から終了までの実時間。
- `peak_rss_mb`: adapter の子プロセスツリーの RSS 合計の最大値(20 ms 間隔)。RSS は共有ページを二重に数えます。warm は専用 daemon のツリーを足します。
- `cpu_s`: `wait4` の rusage(待たれた子孫を含む)。warm は daemon ツリーの増分を足します。
- 親が別になったプロセス(daemon が起動して切り離したブラウザなど)は、メモリにも CPU にも入りません。ブラウザを自前で起動する製品どうし以外の資源値は、そのまま並べず注記してください。

`report.py` の規則は、分類 × ツールの組で n が 30 に満たないときは点推定を出さず内訳の件数だけを出すこと、成功と失敗の所要時間を分けること、取得率に Wilson の 95% 区間を付けることです。区間が重なる差を「速い」「高い」と書いてはいけません。

## adapter

どの adapter も `--url` と `--timeout` を受け取り、次の 1 行の JSON を標準出力に返します。

```json
{"status": 200, "final_url": "...", "text": "見える文字", "tier": "http|browser|...", "tool_version": "...", "error": null}
```

| ツール名 | 中身 | 本文の作り方 |
|---|---|---|
| `rustscrapling_cold` | CLI `auto --direct`。毎回起動、daemon なし | `content.text` |
| `rustscrapling_warm` | CLI `auto` + 専用 daemon | `content.text` |
| `scrapling_fetcher` | 本家 `Fetcher.get`(`impersonate="chrome"`) | `get_all_text` |
| `scrapling_stealthy` | 本家 `StealthyFetcher.fetch`(`network_idle`、`solve_cloudflare`) | `get_all_text` |
| `curl_cffi` | `requests.get(impersonate="chrome")` | HTML から script/style を除いた文字 |
| `playwright` | 素の Playwright Chromium(stealth なし) | `document.body.innerText` |
| `camoufox` | Camoufox(Firefox) | `document.body.innerText` |
| `crawl4ai` | Crawl4AI(`enable_stealth`) | `raw_markdown` |

本文の作り方が違うので、`text_chars` は 1 つの尺度としては比べられません(Crawl4AI は Markdown の記号を含みます)。`expected_text` の有無で判定するのはこのためです。
各ツールの設定は adapter のファイルに固定してあり、変えたら URL の版と同じく前の結果と混ぜません。

### warm の daemon

`rustscrapling_warm` を含めて実行すると、`run.py` は `tempfile.mkdtemp`(mode 700)に state ファイルを置いて専用の daemon を起動します。
配備中の `research-rustscrapling.service` や既定の state ファイルには触りません。終了時は自分が起動した PID だけを `daemon stop` で止め、残っていればその PID に SIGTERM を送ります。`pkill -f` は使いません。
CLI は `RUSTSCRAPLING_DAEMON_STATE_FILE` でこの daemon を見つけます。`--direct` や既定外の `--timeout`・`--retries` を付けると daemon を使わない作りなので、warm では付けません。
daemon は取得の段をホストごとに覚え、GET の応答を条件付きでキャッシュします。warm の数字はこの再利用を含みます。`warm_index` に、その run で何件目の試行かを記録します。

## URL 集合

- `bench/corpus.toml` で `allowed_for_testing = false` のサイトは入れていません。
- `expected_text` は、JS を実行した後にしか現れない文字列が理想です。`js_only = true` の URL(B01〜B05)は、2026-12-04 に RustScrapling で HTTP 段の本文に出ず、Chrome 段の本文にだけ出ることを確かめました。
- `expected_text_unverified = true` は、取得して確かめていないか、JS 必須か確かめられなかったものです。推測の文字列を確定扱いにしていません。集計では `--exclude-unverified` で分けて見ます。
- 新しく足した URL(`source = "new_2026_12_04"`)は 2026-12-04 に 1 回ずつ取得して存在を確かめました。
- 当初の候補から外したもの: `webscraper.io/test-sites/e-commerce/ajax` と `.../scroll`(商品の文字が HTTP 段にも Chrome 段にも出なかった)、`scrapingcourse.com/infinite-scrolling` と `/button-click`(商品名が HTTP 段の本文にも出る)、`github.com/D4Vinci/Scrapling`(403 の記録あり)、`creepjs` と `pixelscan`(重い)。
- B06〜B10(react.dev、vuejs.org、angular.dev、svelte.dev、nextjs.org)は、確認した時点で HTTP 段でも本文が返りました(SSR)。JS 必須の判定には使えず、実サイトの参考です。そのため B は 13 件に届かず 10 件です。
- C は検知ページの「ページが開くか」だけを見ます。検知結果(PASS/FAIL の色など)は判定していません。商用の WAF を持つ実サイトは、所有者の判断が出るまで入れていません。
- URL を差し替えたら `urls.toml` の `version` を上げ、前の版の結果と混ぜないでください。

## 既知の限界

- 回線の IP の評価が bot 検知の結果に効きます。`--network-note` に回線の種類だけを書き、IP アドレスは書かないでください。
- 本番の計測で出た結果を文書に引くときは、`.meta.json`(commit、バイナリの sha256、各ツールの版、OS、CPU、日時)を併記してください。
