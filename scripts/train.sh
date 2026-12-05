#!/usr/bin/env bash
# 統合の列車（#188）: レビュー済みの PR を 1 本の統合ブランチにまとめ、試験を通す。
#
#   scripts/train.sh                  # ready ラベルの PR を番号の若い順に
#   scripts/train.sh 164 168 170      # 番号を指定
#   scripts/train.sh --publish ...    # push、統合 PR、外した PR へのコメントまで行う
#
# 引数:
#   --publish     GitHub に書く。付けないときは手元で止め、何も書かない。
#   --name NAME   統合ブランチの名前（既定 integrate/<今日の日付>）。
#   --base REF    基点（既定 origin/main）。
#   --no-tests    最後の試験を飛ばす（fmt と clippy は通す）。
#
# 手順:
#   1. 別の worktree（_workspace/train/<ブランチ名>）を基点から作る。
#   2. PR を 1 件ずつ --no-ff でマージする。互換監査の生成物だけの衝突は作り直して解き、
#      それ以外の衝突が出た PR は外す。
#   3. マージのたびに clippy（-D warnings）を通し、通らなければその PR を外して戻す。
#   4. 最後に生成物を作り直し、fmt、clippy、試験を通す。
#   5. 統合 PR の本文（入れた PR、外した PR と理由）を書き出す。
# cargo は scripts/cargo-safe（メモリの上限付き）で呼ぶ。
set -euo pipefail

publish=0; name=""; base="origin/main"; tests=1; prs=()
while [ $# -gt 0 ]; do
  case "$1" in
    --publish) publish=1 ;;
    --name) name="$2"; shift ;;
    --base) base="$2"; shift ;;
    --no-tests) tests=0 ;;
    -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
    [0-9]*) prs+=("$1") ;;
    *) echo "不明な引数: $1" >&2; exit 2 ;;
  esac
  shift
done

top="$(git rev-parse --show-toplevel)"
repo="$(gh repo view --json nameWithOwner -q .nameWithOwner)"
name="${name:-integrate/$(date +%F)}"
git -C "$top" fetch -q origin
if [ "${#prs[@]}" -eq 0 ]; then
  mapfile -t prs < <(gh pr list -R "$repo" --label ready --state open --limit 100 --json number -q '.[].number' | sort -n)
fi
[ "${#prs[@]}" -gt 0 ] || { echo "統合する PR がありません（ready ラベルなし）"; exit 0; }

common="$(cd "$top" && cd "$(git rev-parse --git-common-dir)/.." && pwd)"
wt="$common/_workspace/train/${name//\//-}"
if [ -e "$wt" ]; then echo "既に $wt があります。消すか --name で別の名前にしてください。" >&2; exit 1; fi
git -C "$top" worktree add -q -b "$name" "$wt" "$base"
cd "$wt"
cargo_safe="$wt/scripts/cargo-safe"
[ -x "$cargo_safe" ] || cargo_safe="$top/scripts/cargo-safe"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/rs-target/train}"
log="$wt/.git-train.log"; : > "$log"

merged=(); dropped=(); reasons=()
generated='^docs/compat/PARITY_(AUDIT\.json|MATRIX\.md)$'
regen() {
  python3 oracle/audit_parity.py >/dev/null
  git add docs/compat/PARITY_AUDIT.json docs/compat/PARITY_MATRIX.md
}
drop() { dropped+=("$1"); reasons+=("$2"); echo "  -> 外す: #$1（$2）"; }

for n in "${prs[@]}"; do
  title="$(gh pr view "$n" -R "$repo" --json title -q .title)"
  echo "== #$n $title"
  git fetch -q origin "pull/$n/head:train-pr$n" 2>/dev/null || { drop "$n" "head を取得できない"; continue; }
  before="$(git rev-parse HEAD)"
  # 生成物はマージで衝突させず、後で作り直す（#186）。設定は共有の git config に書かない。
  if ! git -c merge.parity-generated.driver=true merge -q --no-ff --no-edit -m "Merge #$n: $title" "train-pr$n" >>"$log" 2>&1; then
    conflicts="$(git diff --name-only --diff-filter=U)"
    if [ -n "$conflicts" ] && ! printf '%s\n' "$conflicts" | grep -vqE "$generated"; then
      regen; git commit -q --no-edit
    else
      git merge --abort
      drop "$n" "衝突: $(printf '%s\n' "$conflicts" | grep -vE "$generated" | tr '\n' ' ' | sed 's/ $//')"
      continue
    fi
  fi
  if [ "$(git rev-parse HEAD)" = "$before" ]; then
    echo "  -> 既に基点に入っている"; continue
  fi
  regen
  git diff --cached --quiet || git commit -q --amend --no-edit
  # check でなく clippy にする。lint で落ちる PR もここで特定して外すため。
  mark="$(wc -l <"$log")"
  if ! "$cargo_safe" clippy --workspace --all-targets --locked -- -D warnings >>"$log" 2>&1; then
    first="$(tail -n +"$((mark + 1))" "$log" | grep -m1 -E '^error' | tail -c 200)"
    git reset -q --hard "$before"
    drop "$n" "clippy（-D warnings）が通らない: ${first:-ログを見る}"
    continue
  fi
  merged+=("$n"); echo "  -> 入れた"
done

[ "${#merged[@]}" -gt 0 ] || { echo "入れられた PR がありません。$wt を消してください。"; exit 1; }

regen
git diff --cached --quiet || git commit -q -m "chore: 統合した木で互換監査のスナップショットを作り直す"
results=()
check() {
  local label="$1"; shift
  if "$@" >>"$log" 2>&1; then results+=("| $label | OK |"); else results+=("| $label | 失敗 |"); fi
}
check "cargo fmt --all -- --check" "$cargo_safe" fmt --all -- --check
check "cargo clippy --workspace --all-targets --locked -- -D warnings" "$cargo_safe" clippy --workspace --all-targets --locked -- -D warnings
if [ "$tests" = 1 ]; then
  check "cargo test --workspace --lib --tests --locked" "$cargo_safe" test --workspace --lib --tests --locked --no-fail-fast
  summary="$(grep -E '^test result:' "$log" | awk '{p+=$4; f+=$6; i+=$8} END {print p" passed, "f" failed, "i" ignored"}')"
  results+=("| 試験の合計 | $summary |")
fi
check "python3 oracle/audit_parity.py --check" python3 oracle/audit_parity.py --check

body="$wt/.git-train-body.md"
{
  echo "レビュー済みの PR を統合する（scripts/train.sh）。"
  echo
  echo "## 入れた PR"
  echo
  for n in "${merged[@]}"; do echo "- #$n"; done
  if [ "${#dropped[@]}" -gt 0 ]; then
    echo
    echo "## 外した PR"
    echo
    for i in "${!dropped[@]}"; do echo "- #${dropped[$i]}: ${reasons[$i]}"; done
  fi
  echo
  echo "## 手元の検証（基点 \`$(git rev-parse --short "$base")\`、統合の head \`$(git rev-parse --short HEAD)\`）"
  echo
  echo "| 検査 | 結果 |"
  echo "|---|---|"
  printf '%s\n' "${results[@]}"
  echo
  echo "🤖 Generated with [Claude Code](https://claude.com/claude-code)"
} > "$body"
cat "$body"
echo
echo "ログ: $log"

if printf '%s\n' "${results[@]}" | grep -q '失敗'; then
  echo "失敗した検査があるので、公開しません。ログを見て直してください。"; exit 1
fi
if [ "$publish" = 0 ]; then
  echo "手元で止めました。公開するには --publish を付けて実行し直すか、次を実行します:"
  echo "  git -C $wt push -u origin $name && gh pr create -R $repo -B main -H $name -F $body"
  exit 0
fi
git push -q -u origin "$name"
gh pr create -R "$repo" -B main -H "$name" -t "merge: レビュー済みの ${#merged[@]} 件を統合する" -F "$body"
for i in "${!dropped[@]}"; do
  n="${dropped[$i]}"
  gh pr comment "$n" -R "$repo" --body "統合の列車（$name）から外しました。理由: ${reasons[$i]}

main に追従して作り直してください（\`git rebase origin/main\` の後、\`python3 oracle/audit_parity.py\` と \`scripts/pre_pr.sh\`）。

🤖 Generated with [Claude Code](https://claude.com/claude-code)"
  gh pr edit "$n" -R "$repo" --add-label needs-rebase --remove-label ready >/dev/null
done
