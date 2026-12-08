#!/usr/bin/env bash
set -euo pipefail

# RustScrapling AI-Native Agent Evaluation Sandbox Runner (Issue #266)
# Strictly uses Magpie DeepSeek auto-routing (auto/deepseek-v4.1-flash-1017) only.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IMAGE_NAME="${AGENT_EVAL_IMAGE:-rustscrapling-agent-eval:latest}"
MAGPIE_URL="${OPENAI_API_BASE:-http://127.0.0.1:3425/v1}"
ALLOWED_MODEL="openai/auto/deepseek-v4.1-flash-1017"
MODEL="${AGENT_EVAL_MODEL:-$ALLOWED_MODEL}"
RSCR_BINARY="${RSCR_BINARY:-$HOME/.cache/rs-target/gemini-110/release/rustscrapling}"
RUNS_DIR="${SCRIPT_DIR}/runs"

DO_BUILD=0
DO_SMOKE=0
DO_ANALYZE=1
DRY_RUN=0
WITH_SKILL=0
TASKS=""
RUN_NAME=""
COMPARE_BASELINE=""
MAX_STEPS="${AGENT_EVAL_MAX_STEPS:-15}"

usage() {
  cat <<'EOF'
Usage: run_sandbox.sh [OPTIONS]

Options:
  --build                 Build (or rebuild) the sandbox Docker image
  --smoke                 Run smoke subset (T01_single_fact,T02_long_doc_section)
  --tasks <csv>           Comma-separated task IDs (default: all tasks in tasks.toml)
  --run-name <name>       Output subdirectory under bench/agent_eval/runs/
  --binary <path>         Path to compiled rustscrapling binary (read-only mount)
  --magpie-url <url>      Magpie OpenAI-compatible base URL (default: http://127.0.0.1:3425/v1)
  --max-steps <n>         Max agent turns per task (default: 15)
  --with-skill            Preload `rscr skills get --compact` into agent system prompt
  --no-analyze            Skip running analyze.py after benchmark completion
  --compare <dir>         After run, compare against baseline run directory
  --dry-run               Validate fixture server & grader inside container without LLM calls
  -h, --help              Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --build) DO_BUILD=1; shift ;;
    --smoke) DO_SMOKE=1; shift ;;
    --tasks) TASKS="$2"; shift 2 ;;
    --run-name) RUN_NAME="$2"; shift 2 ;;
    --binary) RSCR_BINARY="$2"; shift 2 ;;
    --magpie-url) MAGPIE_URL="$2"; shift 2 ;;
    --max-steps) MAX_STEPS="$2"; shift 2 ;;
    --with-skill) WITH_SKILL=1; shift ;;
    --no-analyze) DO_ANALYZE=0; shift ;;
    --compare) COMPARE_BASELINE="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage; exit 2 ;;
  esac
done

# Strict model policy enforcement: Magpie DeepSeek only
if [[ "$MODEL" != "$ALLOWED_MODEL" ]]; then
  echo "ERROR: Only '$ALLOWED_MODEL' via Magpie is permitted (got '$MODEL')." >&2
  exit 1
fi

if [[ "$DO_SMOKE" -eq 1 && -z "$TASKS" ]]; then
  TASKS="T01_single_fact,T02_long_doc_section"
fi

if [[ -z "$RUN_NAME" ]]; then
  STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
  if [[ "$DO_SMOKE" -eq 1 ]]; then
    RUN_NAME="smoke_${STAMP}"
  else
    RUN_NAME="run_${STAMP}"
  fi
fi

if ! command -v docker >/dev/null 2>&1; then
  echo "ERROR: docker is not installed or not in PATH." >&2
  exit 1
fi

if [[ "$DO_BUILD" -eq 1 ]] || ! docker image inspect "$IMAGE_NAME" >/dev/null 2>&1; then
  echo "[sandbox] Building Docker image: $IMAGE_NAME"
  docker build -t "$IMAGE_NAME" "$SCRIPT_DIR"
fi

if [[ ! -x "$RSCR_BINARY" ]]; then
  echo "ERROR: rustscrapling binary not found or not executable at: $RSCR_BINARY" >&2
  echo "       Pass --binary /path/to/rustscrapling or build release binary first." >&2
  exit 1
fi

if [[ "$DRY_RUN" -eq 0 ]]; then
  echo "[sandbox] Checking Magpie gateway at ${MAGPIE_URL}/models ..."
  if ! curl -fsS -m 5 "${MAGPIE_URL}/models" >/dev/null 2>&1; then
    echo "ERROR: Magpie gateway is unreachable at ${MAGPIE_URL}/models." >&2
    echo "       Ensure Magpie is running locally before launching evaluation." >&2
    exit 1
  fi
fi

OUT_DIR="${RUNS_DIR}/${RUN_NAME}"
mkdir -p "$OUT_DIR"

DOCKER_ARGS=(
  run --rm
  --network host
  -v "${RSCR_BINARY}:/usr/local/bin/rustscrapling:ro"
  -v "${RSCR_BINARY}:/usr/local/bin/rscr:ro"
  -v "${OUT_DIR}:/runs:rw"
  -e "OPENAI_API_BASE=${MAGPIE_URL}"
  -e "OPENAI_API_KEY=magpie-local"
  -e "AGENT_EVAL_MODEL=${ALLOWED_MODEL}"
  -e "MSWEA_COST_TRACKING=ignore_errors"
)

RUNNER_ARGS=(
  --tasks-file /opt/agent_eval/tasks.toml
  --output-dir /runs
  --model "${ALLOWED_MODEL}"
  --api-base "${MAGPIE_URL}"
  --max-steps "${MAX_STEPS}"
)

if [[ -n "$TASKS" ]]; then
  RUNNER_ARGS+=(--tasks "$TASKS")
fi
if [[ "$DRY_RUN" -eq 1 ]]; then
  RUNNER_ARGS+=(--dry-run-fixtures)
fi
if [[ "$WITH_SKILL" -eq 1 ]]; then
  RUNNER_ARGS+=(--with-skill)
fi

echo "[sandbox] Running evaluation -> ${OUT_DIR}"
docker "${DOCKER_ARGS[@]}" "$IMAGE_NAME" "${RUNNER_ARGS[@]}"

if [[ "$DO_ANALYZE" -eq 1 && "$DRY_RUN" -eq 0 ]]; then
  echo "[sandbox] Generating analysis report..."
  python3 "${SCRIPT_DIR}/analyze.py" "$OUT_DIR" --markdown-out "${OUT_DIR}/report.md" --json-out "${OUT_DIR}/report.json"
  if [[ -n "$COMPARE_BASELINE" ]]; then
    echo "[sandbox] Generating A/B comparison against ${COMPARE_BASELINE}..."
    python3 "${SCRIPT_DIR}/analyze.py" --compare "$COMPARE_BASELINE" "$OUT_DIR" \
      --markdown-out "${OUT_DIR}/ab_compare.md" \
      --json-out "${OUT_DIR}/ab_compare.json"
  fi
fi

echo "[sandbox] Done. Results saved to: ${OUT_DIR}"
