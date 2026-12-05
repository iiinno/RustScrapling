#!/usr/bin/env bash
# PR を出す前の検査（#189）。CI の速い検査と同じものを手元で通す。
#
#   scripts/pre_pr.sh           # 変更したクレートの試験だけ
#   scripts/pre_pr.sh --full    # ワークスペースの全試験
#   scripts/pre_pr.sh --no-cargo  # Python の検査と git の確認だけ（数秒）
#
# cargo は scripts/cargo-safe（メモリの上限付き）で呼ぶ。
# 1 つでも落ちたら、最後に落ちた項目を並べて 1 で終わる。
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

full=0; cargo=1
for arg in "$@"; do
  case "$arg" in
    --full) full=1 ;;
    --no-cargo) cargo=0 ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "不明な引数: $arg" >&2; exit 2 ;;
  esac
done

failed=()
step() {
  local label="$1"; shift
  printf '\n== %s\n' "$label"
  if "$@"; then echo "-- OK: $label"; else echo "-- 失敗: $label"; failed+=("$label"); fi
}

# 1. 基点の新しさ。遅れていても止めないが、数を出す。
if git fetch -q origin main 2>/dev/null; then
  behind="$(git rev-list --count HEAD..origin/main)"
  base="$(git merge-base HEAD origin/main)"
  if [ "$behind" -gt 0 ]; then
    echo "注意: origin/main より ${behind} コミット遅れています。git rebase origin/main で追従してください。"
    [ "$behind" -ge 20 ] && echo "注意: 20 コミット以上の遅れは、統合で衝突しやすくなります。"
  fi
else
  echo "注意: origin/main を取得できませんでした。基点の新しさは確かめていません。"
  base="$(git merge-base HEAD origin/main 2>/dev/null || git rev-parse HEAD~1)"
fi
changed="$(git diff --name-only "$base"...HEAD; git diff --name-only HEAD)"

no_conflict_markers() { ! git grep -nE '^(<<<<<<<|>>>>>>>) ' -- . ':!*.lock'; }
step "マージの衝突の印がない" no_conflict_markers
step "互換監査の生成物が最新（手で直していない）" python3 oracle/audit_parity.py --check
step "M0 の Python 試験" python3 -m unittest discover -s tests -p 'test_m0_*.py'
step "G-01 の証拠のリンク" python3 oracle/check_evidence.py --check

if [ "$cargo" = 1 ]; then
  step "rustfmt" scripts/cargo-safe fmt --all -- --check
  step "clippy" scripts/cargo-safe clippy --workspace --all-targets --locked -- -D warnings
  if [ "$full" = 1 ] || printf '%s\n' "$changed" | grep -qE '^(Cargo\.(toml|lock)|\.cargo/)'; then
    step "試験（ワークスペース全体）" scripts/cargo-safe test --workspace --lib --tests --locked --no-fail-fast
  else
    pkgs=()
    for dir in $(printf '%s\n' "$changed" | sed -nE 's#^crates/([^/]+)/.*#\1#p' | sort -u); do
      [ -f "crates/$dir/Cargo.toml" ] || continue
      pkg="$(sed -nE 's/^name *= *"([^"]+)".*/\1/p' "crates/$dir/Cargo.toml" | head -n1)"
      [ -n "$pkg" ] && pkgs+=(-p "$pkg")
    done
    if [ "${#pkgs[@]}" -gt 0 ]; then
      step "試験（変更したクレート: ${pkgs[*]//-p /}）" scripts/cargo-safe test "${pkgs[@]}" --lib --tests --locked --no-fail-fast
    else
      echo; echo "== 試験: crates/ の変更がないので飛ばします"
    fi
  fi
fi

echo
if [ "${#failed[@]}" -gt 0 ]; then
  echo "落ちた項目:"; printf '  - %s\n' "${failed[@]}"; exit 1
fi
echo "pre_pr: すべて OK"
