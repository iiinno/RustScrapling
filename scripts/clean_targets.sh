#!/usr/bin/env bash
# 使っていない cargo の target を消す（#189）。
#
#   scripts/clean_targets.sh          # 消す候補を出すだけ
#   scripts/clean_targets.sh --yes    # 実際に消す
#   DAYS=30 scripts/clean_targets.sh  # 日数を変える（既定 14 日）
#
# 対象は ~/.cache/rs-target/* と、git worktree list に出る各 worktree の target/。
# 中のファイルが DAYS 日以上更新されていないものだけを候補にする。
set -euo pipefail
days="${DAYS:-14}"
yes=0; [ "${1:-}" = --yes ] && yes=1

candidates=()
for dir in "$HOME"/.cache/rs-target/*/; do [ -d "$dir" ] && candidates+=("${dir%/}"); done
while read -r wt; do
  [ -d "$wt/target" ] && candidates+=("$wt/target")
done < <(git worktree list --porcelain | sed -n 's/^worktree //p')

total=0
for dir in "${candidates[@]}"; do
  # 期間内に更新されたファイルが 1 つでもあれば使用中とみなす。
  if [ -n "$(find "$dir" -newermt "-${days} days" -print -quit 2>/dev/null)" ]; then continue; fi
  size="$(du -sb "$dir" 2>/dev/null | cut -f1)"
  total=$((total + size))
  printf '%8s  %s\n' "$(numfmt --to=iec "$size")" "$dir"
  if [ "$yes" = 1 ]; then rm -rf -- "$dir"; fi
done
if [ "$yes" = 1 ]; then
  echo "消しました: 計 $(numfmt --to=iec "$total")"
else
  echo "候補: 計 $(numfmt --to=iec "$total")（${days} 日以上使っていないもの）。消すには --yes を付けます。"
fi
