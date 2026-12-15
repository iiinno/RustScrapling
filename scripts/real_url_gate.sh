#!/usr/bin/env bash
# Release gate: run a built rustscrapling binary against real public URLs
# (HTML and PDF) under a memory cap, and fail on crashes, hangs or memory
# blow-ups. Fetch errors (blocked, http_status, ...) are network noise and do
# not fail the gate, except that most PDFs must extract text and every `core`
# page but one must return at least 200 characters of text.
#
# usage: scripts/real_url_gate.sh <binary> [urls-file]
set -uo pipefail
bin=${1:?usage: real_url_gate.sh <binary> [urls-file]}
list=${2:-$(dirname "$0")/real_url_gate.txt}
mem_kb=${GATE_MEM_KB:-1500000}     # max RSS allowed per call
vm_kb=${GATE_VM_KB:-4000000}       # address-space cap so a runaway aborts fast
secs=${GATE_TIMEOUT:-90}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
timer=(); [ -x /usr/bin/time ] && timer=(/usr/bin/time -f %M -o "$work/rss")   # RSS check needs GNU time
fail=0 pdf_total=0 pdf_ok=0 core_total=0 core_ok=0
printf '%-6s %-5s %8s %8s  %s\n' kind exit rss_mb secs url
while read -r kind url; do
  case "$kind" in ''|\#*) continue ;; esac
  args=(auto "$url" --format text --max-chars 2000)
  [ "$kind" = pdf ] && args=(auto --tier http "$url" --format text --max-chars 2000)
  start=$(date +%s)
  ( ulimit -v "$vm_kb"; rm -f "$work/rss"; exec "${timer[@]}" \
      timeout -k 5 "$secs" "$bin" "${args[@]}" \
      >"$work/out" 2>"$work/err" )
  code=$?
  rss=$(tail -1 "$work/rss" 2>/dev/null | tr -dc 0-9); rss=${rss:-0}
  printf '%-6s %-5s %8s %8s  %s\n' "$kind" "$code" "$((rss / 1024))" "$(( $(date +%s) - start ))" "$url"
  if [ "$code" -ge 124 ]; then
    echo "  FAIL: crash, abort or timeout (exit $code)"; tail -c 400 "$work/err" | sed 's/^/  | /'; fail=1
  elif [ "$rss" -gt "$mem_kb" ]; then
    echo "  FAIL: max RSS $((rss / 1024)) MB > $((mem_kb / 1024)) MB"; fail=1
  fi
  chars=$(tr -d '[:space:]' <"$work/out" | wc -c)
  if [ "$kind" = core ]; then
    core_total=$((core_total + 1))
    if [ "$code" -eq 0 ] && [ "$chars" -ge 200 ]; then core_ok=$((core_ok + 1)); else echo "  core page without text (exit $code, $chars chars)"; fi
  fi
  if [ "$kind" = pdf ]; then
    pdf_total=$((pdf_total + 1))
    if [ "$code" -eq 0 ] && [ "$chars" -ge 200 ]; then pdf_ok=$((pdf_ok + 1)); fi
  fi
done <"$list"
echo "PDF with text: $pdf_ok/$pdf_total, core pages with text: $core_ok/$core_total"
if [ $((core_total - core_ok)) -gt 1 ]; then echo "FAIL: more than one core page returned no text"; fail=1; fi
if [ "$pdf_total" -gt 0 ] && [ $((pdf_ok * 4)) -lt $((pdf_total * 3)) ]; then
  echo "FAIL: fewer than 3/4 of the PDFs extracted text"; fail=1
fi
exit "$fail"
