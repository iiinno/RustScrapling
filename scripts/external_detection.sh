#!/bin/sh
# G-03: 外部ボット検知ページの実測記録を実 Chrome（headless）で取る。
#   scripts/external_detection.sh <chrome-binary> <out-dir>
#
# 記録する内容（<out-dir> 配下）:
#   results.json        全ページの記録（ナビゲーション成否・本文長・マーカー一致・
#                       指紋フラグ・スクリーンショットのパス）
#   <id>.json           ページ単位の同じ記録
#   <id>.html           Runtime.enable を送る前の DOM（DOM.getOuterHTML）
#   <id>.png            スクリーンショット（テストは base64 で書き、ここで復号）
#   summary.md          人間が読む要約（CI の step summary にも出す）
#
# サイトへのアクセスは 1 ページ 1 回。再試行しない。テストが失敗しても
# 記録は artifact に残すため、復号と要約はテストの成否に関わらず実行する。
set -u

if [ $# -lt 2 ]; then
  echo "usage: $0 <chrome-binary> <out-dir>" >&2
  exit 2
fi
chrome=$1
out=$2
targets=${RUSTSCRAPLING_EXTERNAL_DETECTION_TARGETS:-bench/bot_detection_targets.json}
export RUSTSCRAPLING_EXTERNAL_DETECTION_TARGETS="$targets"

mkdir -p "$out" || exit 2
"$chrome" --version > "$out/chrome-version.txt" 2>&1 || true
cp "$targets" "$out/targets.json" || exit 2
git rev-parse HEAD > "$out/commit.txt" 2>/dev/null || true

status=0
RUSTSCRAPLING_CHROME_FOR_TESTING="$chrome" \
RUSTSCRAPLING_EXTERNAL_DETECTION_OUT="$out" \
  cargo test --locked -p rustscrapling-browser --test external_detection_chrome_e2e \
    -- --ignored --nocapture --test-threads=1 || status=$?

# スクリーンショット（base64）を PNG へ。クレートに base64 依存を足さない。
for encoded in "$out"/*.png.b64; do
  [ -e "$encoded" ] || continue
  if base64 -d "$encoded" > "${encoded%.b64}" 2>/dev/null; then
    rm -f "$encoded"
  else
    echo "could not decode ${encoded}" >&2
    status=1
  fi
done

python3 - "$out" <<'PY' | tee "$out/summary.md"
import json
import pathlib
import sys

out = pathlib.Path(sys.argv[1])
results_path = out / "results.json"
if not results_path.exists():
    print("### G-03 external bot-detection pages\n")
    print("results.json が無い（テストが起動前に失敗した）。raw 出力を参照。")
    raise SystemExit(0)

data = json.loads(results_path.read_text())
print("### G-03 external bot-detection pages (real Chrome, headless)\n")
print(f"- targets: `{data.get('targets_file')}`", end="")
print(f" / chrome: `{data.get('chrome')}` / pages: {data.get('pages')}"
      f" / navigated: {data.get('navigated')}")
print(f"- raw records: artifact `results.json`, page DOM `<id>.html`,")
print(f"  screenshots `<id>.png`\n")

print("| id | url | navigate | chars | blocked markers | pass markers | webdriver | title |")
print("| --- | --- | --- | --- | --- | --- | --- | --- |")
for record in data.get("records", []):
    probe = record.get("probe") or {}
    blocked = record.get("source_marker_hits") or []
    passed = record.get("source_pass_hits") or []
    print("| {id} | {url} | {navigate}{error} | {chars} | {blocked} | {passed} | {webdriver} | {title} |".format(
        id=record.get("id"),
        url=record.get("url"),
        navigate=record.get("navigate"),
        error="" if record.get("navigate") == "ok" else " `"
        + str(record.get("navigate_error") or record.get("probe_error") or "")[:80] + "`",
        chars=record.get("source_chars"),
        blocked=", ".join(blocked) or "-",
        passed=", ".join(passed) or "-",
        webdriver=probe.get("navigator_webdriver"),
        title=(probe.get("title") or "").replace("|", "\\|")[:60],
    ))

print("\n#### 検知フラグ（docs/STEALTH.md の検出点に対応）\n")
print("| id | ua | ch-platform | langs | tz | plugins | window.chrome | webgl vendor | cdp markers |")
print("| --- | --- | --- | --- | --- | --- | --- | --- | --- |")
for record in data.get("records", []):
    probe = record.get("probe") or {}
    webgl = probe.get("webgl") or {}
    markers = probe.get("automation_markers") or {}
    flagged = [name for name, value in markers.items() if value not in (False, 0, None)]
    print("| {id} | {ua} | {platform} | {langs} | {tz} | {plugins} | {chrome} | {vendor} | {markers} |".format(
        id=record.get("id"),
        ua=(probe.get("user_agent") or "-").replace("|", "\\|")[:70],
        platform=probe.get("ua_ch_platform"),
        langs=probe.get("languages"),
        tz=probe.get("timezone"),
        plugins=probe.get("plugins"),
        chrome=probe.get("window_chrome"),
        vendor=(webgl.get("vendor") or "-").replace("|", "\\|")[:40],
        markers=", ".join(flagged) or "none",
    ))

print("\n#### 本文の先頭（判定の根拠、各ページ 400 字まで）\n")
for record in data.get("records", []):
    probe = record.get("probe") or {}
    head = " ".join((probe.get("text_head") or "").split())[:400]
    print(f"- **{record.get('id')}** ({record.get('url')}): {head or '(本文なし)'}")
PY

exit $status
