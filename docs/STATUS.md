# RustScrapling の現在地（2026-12-04）

この文書は、リポジトリと配備の今の状態を 1 か所にまとめたものです。方針は `docs/PRINCIPLES.md`、決定の経緯は `docs/DECISIONS.md` にあります。`docs/archive/HANDOFF.md`（2026-11-03）と `docs/archive/IMPLEMENTATION_STATUS.md`（2026-11-03）は当時の記録で、内容は古くなっています。

## リポジトリ

- 開発は `main` だけで行います。変更は作業ごとのブランチとワークツリーで作り、PR を `main` へマージします。マージ済みのブランチは消します。
- 2026-12-04 に、マージ済みのブランチと閉じた PR のブランチを消しました。PR のないまま残っていたブランチは `archive/*` のタグにしました。閉じた PR の中身は GitHub の `refs/pull/<番号>/head` から取り出せます。
- `Plan.md`（v5）に書かれた作業ブランチ `claude/laughing-clarke-xb55gw` は使っていません。
- 開いている PR はありません。

## 構成

- クレートは 11 個です（adaptive、browser、cli、daemon、dom、extract、fetch、http、mcp、select、spider）。
- 取得の段は HTTP、ブラウザ、Headed の 3 つです。自動の段階上げ（`auto`）は HTTP から始め、本文が薄いときやブロックされたときに上の段へ上がります。
- ブラウザの既定は Obscura 0.2.7 です。Chrome は Cloudflare の challenge を見たページだけに使います（D-041）。Headed 段も Cloudflare のときだけです（D-044）。
- Chrome が越えた Cloudflare の clearance は、同じ UA の HTTP で再利用します（D-049、D-052）。2 回目以降の同じホストは HTTP の 1 秒前後で取れます。
- daemon は取得の段をホストごとに覚え、再起動の直後と 10 分ごとに HTTP から試し直します（D-050）。
- 起動した Chrome は所有者と一緒に終わり、所有者の cgroup に留まります（D-053）。
- Cloudflare を解いた後のページは、静かになった時点で読みます（D-056）。`load` が来ないページは 3 秒で見切り、構文解析の完了で読みます（D-058）。

## 配備

- リサーチスタックの取得層は RustScrapling だけです。配備先は `~/services/research-stack/bin/rustscrapling` で、版は同じ場所の `rustscrapling.VERSION` に書いてあります。
- daemon は systemd のユーザーサービス `research-rustscrapling.service`（`MemoryMax=5G`、`TasksMax=1024`）です。Router は `iiinno/research-stack` の `router/` にあります。

## 取得の実測

固定の 50 URL（日本語のサイトと bot 対策のあるサイトを含む）で、リサーチスタック経由の取得を比べています。成功の判定は、2xx、見える文字が 120 字以上、ボット確認の文言なし、です。

| 対象 | 成功 | 成功時の所要時間（中央値 / 90 パーセンタイル） |
|---|---|---|
| RustScrapling（2026-12-04、run9、main 6e885f7） | 45/50 | 0.65 秒 / 4.7 秒 |
| RustScrapling（2026-12-04、run12、main 75b79ec） | 45/50 | 0.62 秒 / 5.9 秒 |
| 本家 Scrapling v0.5 StealthyFetcher（2026-12-03、run1） | 44/50 | 8.8 秒 / 12.6 秒 |

- 成功した取得のうち、約 7 割は HTTP 段です（run12 で 34 件、ブラウザ段 11 件）。
- 本家が落とし、RustScrapling が取れるもの: techcrunch.com、nytimes.com、asahi.com。
- 両方が落とすもの: nowsecure.nl、g2.com。reddit.com は本家が落とし、RustScrapling は Obscura で 22〜30 秒かかり、時間切れになることがあります（#85）。
- RustScrapling が時々落とすもの: amazon.co.jp（結果が揺れる）。
- scrapingcourse.com/cloudflare-challenge と stackoverflow.com は、Chrome の既定タブを使い回した後に 30 秒の制限に当たることがありました。#89（D-057）と #90（D-058）で直し、run12 ではどちらも約 12 秒で通りました。本家は cloudflare-challenge に 18.5 秒かかります。
- run10〜run12 では、Router の DNS 解決が 4 秒で時間切れになる失敗が毎回 1〜3 件出ています（run12 では nhk.or.jp、itmedia.co.jp、g2.com）。取得層に届く前の失敗で、原因は調べていません。

## 開いている issue

- 取得率と性能: #85（reddit が Obscura で遅い）。
- LimitBreak: #47（playbook・proxy・challenge hook が取得の経路に配線されていない）、#48（Python の provider 呼び出しが 1 回約 35 ms）。
- 提案（着手の条件を各 issue に書いた）: #66（WAF の判別）、#67（構造データの直取り）、#68（学習の腕を増やす）、#69（必要なときだけプロキシを使う）。

## 作業の決まり

- 手元の cargo は `systemd-run --user --scope` でメモリを制限し、`nice` と `timeout` を付けて走らせます。ブラウザの試験はシェルの `LD_PRELOAD` を外すため `env -i` で環境を絞ります。
- pub fn を変えたら `python3 oracle/audit_parity.py` と `bash scripts/quick_checks.sh` を実行します。
- 試験は修正前に落ちることを確かめてから入れます。実 Chrome の試験は `#[ignore]` で、CI の Chrome ジョブが `--ignored` で走らせます。
