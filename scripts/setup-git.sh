#!/bin/sh
# この clone の git に、互換監査の生成物を扱うマージの設定を入れる（#186）。
# 何度実行しても同じ結果になる。
#
# - マージのドライバ `parity-generated`: docs/compat/PARITY_AUDIT.json と
#   PARITY_MATRIX.md が両方の側で変わっても衝突させず、手元の側を残す。
# - post-merge フック: マージが終わったら `oracle/audit_parity.py` で作り直し、
#   変わったら知らせる。作り直した結果はコミットしない（利用者がコミットする）。
#   衝突で止まったマージでは git がフックを呼ばないので、解決した後に
#   `python3 oracle/audit_parity.py` を手で実行する。
set -eu
cd "$(dirname "$0")/.."

git config merge.parity-generated.name "互換監査の生成物（マージの後に作り直す）"
git config merge.parity-generated.driver true

hooks="$(git config --get core.hooksPath || true)"
if [ -z "$hooks" ]; then
  hooks="$(git rev-parse --git-common-dir)/hooks"
fi
hook="$hooks/post-merge"
marker="# rustscrapling: regenerate parity audit"
if [ -e "$hook" ] && ! grep -qF "$marker" "$hook"; then
  echo "既に $hook があるので書き換えません。次の行をそのフックに足してください:"
  echo "  python3 oracle/audit_parity.py >/dev/null && git diff --quiet -- docs/compat || echo '互換監査を作り直しました。コミットしてください。'"
else
  mkdir -p "$hooks"
  cat > "$hook" <<'HOOK'
#!/bin/sh
# rustscrapling: regenerate parity audit
# scripts/setup-git.sh が置いた。マージの後に互換監査を作り直す。
command -v python3 >/dev/null 2>&1 || exit 0
[ -f oracle/audit_parity.py ] || exit 0
python3 oracle/audit_parity.py >/dev/null || exit 0
git diff --quiet -- docs/compat/PARITY_AUDIT.json docs/compat/PARITY_MATRIX.md \
  || echo "互換監査を作り直しました（docs/compat/PARITY_*）。コミットしてください。"
HOOK
  chmod +x "$hook"
fi
echo "設定しました: merge.parity-generated、$hook"
