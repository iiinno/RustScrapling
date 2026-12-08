#!/usr/bin/env python3
"""RustScrapling AI-Native Agent Evaluation Runner (Issue #266).

Runs mini-swe-agent against Magpie DeepSeek (auto/deepseek-v4.1-flash-1017 ONLY),
records rich per-turn token/context/command transcripts, and grades task outputs.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import sys
import time
import tomllib
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from fixtures_server import FixtureServer

ALLOWED_MODEL_CANONICAL = "openai/auto/deepseek-v4.1-flash-1017"
ALLOWED_MODEL_ALIASES = {
    "openai/auto/deepseek-v4.1-flash-1017",
    "auto/deepseek-v4.1-flash-1017",
}

# Reference DeepSeek-V4.1-flash / Magpie local estimation rates (USD per 1M tokens)
DEFAULT_INPUT_USD_PER_1M = 0.14
DEFAULT_CACHED_INPUT_USD_PER_1M = 0.014
DEFAULT_OUTPUT_USD_PER_1M = 0.28

SYSTEM_PROMPT = """You are an AI research & web extraction engineer running inside an isolated Linux container.
The RustScrapling CLI is installed as both `rscr` and `rustscrapling`.
Prefer using `rscr` over `curl` or ad-hoc Python HTTP scripts whenever fetching or extracting web pages.
Be token-efficient: avoid dumping huge raw HTML pages into stdout when flags like `--md`, `--outline`, `--section`, `--fields`, or `batch` can fetch only what you need.
When you have the final answer ready, finish the task by running a bash command that prints `COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT` on the first line followed immediately by your final answer (including the requested JSON object), for example:
`printf 'COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\\n{"key": "value"}\\n'`"""

INSTANCE_TEMPLATE = """{{task}}

Remember:
- Use `rscr` (or `rustscrapling`) to fetch and extract pages.
- When finished, submit your final answer with `COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT` on the first line followed by the JSON answer."""


def validate_model_policy(model: str) -> str:
    """Enforce Magpie DeepSeek-only model policy and return canonical LiteLLM model name."""
    cleaned = model.strip()
    if cleaned not in ALLOWED_MODEL_ALIASES:
        raise ValueError(
            f"Disallowed model '{model}'. Only Magpie DeepSeek auto-routing "
            f"('{ALLOWED_MODEL_CANONICAL}') is permitted."
        )
    return ALLOWED_MODEL_CANONICAL


def estimate_tokens(text: str) -> int:
    """Deterministic lightweight token estimate (~4 UTF-8 bytes per token)."""
    if not text:
        return 0
    return max(1, math.ceil(len(text.encode("utf-8")) / 4))


def estimate_cost_usd(
    prompt_tokens: int,
    completion_tokens: int,
    cached_tokens: int = 0,
) -> float:
    """Estimate USD cost for DeepSeek calls when LiteLLM cost table lacks Magpie alias."""
    uncached_prompt = max(0, prompt_tokens - cached_tokens)
    cost = (
        (uncached_prompt / 1_000_000) * DEFAULT_INPUT_USD_PER_1M
        + (cached_tokens / 1_000_000) * DEFAULT_CACHED_INPUT_USD_PER_1M
        + (completion_tokens / 1_000_000) * DEFAULT_OUTPUT_USD_PER_1M
    )
    return round(cost, 8)


def extract_json_objects(text: str) -> list[dict[str, Any]]:
    """Extract all valid JSON objects from a submission string (fenced or raw)."""
    candidates: list[dict[str, Any]] = []
    if not text:
        return candidates

    # 1. Fenced JSON blocks
    for match in re.finditer(r"```(?:json)?\s*(\{.*?\})\s*```", text, flags=re.DOTALL | re.IGNORECASE):
        try:
            parsed = json.loads(match.group(1))
            if isinstance(parsed, dict):
                candidates.append(parsed)
        except json.JSONDecodeError:
            pass

    # 2. Whole text as JSON
    try:
        parsed = json.loads(text.strip())
        if isinstance(parsed, dict):
            candidates.append(parsed)
    except json.JSONDecodeError:
        pass

    # 3. Balanced brace scan for inline JSON objects
    decoder = json.JSONDecoder()
    idx = 0
    while idx < len(text):
        brace = text.find("{", idx)
        if brace == -1:
            break
        try:
            obj, end_idx = decoder.raw_decode(text, brace)
            if isinstance(obj, dict):
                candidates.append(obj)
            idx = max(end_idx, brace + 1)
        except json.JSONDecodeError:
            idx = brace + 1

    return candidates


def grade_submission(task: dict[str, Any], submission_text: str) -> dict[str, Any]:
    """Automatically grade an agent's final output against task rules."""
    text = submission_text or ""
    checks: list[dict[str, Any]] = []

    for expected in task.get("expected_strings", []):
        ok = str(expected) in text
        checks.append({"type": "expected_string", "expected": str(expected), "passed": ok})

    for forbidden in task.get("forbidden_strings", []):
        ok = str(forbidden) not in text
        checks.append({"type": "forbidden_string", "forbidden": str(forbidden), "passed": ok})

    expected_json = task.get("expected_json", {})
    if expected_json:
        parsed_objs = extract_json_objects(text)
        for key, expected_val in expected_json.items():
            matched = False
            actual_val = None
            for obj in parsed_objs:
                if key in obj:
                    actual_val = obj[key]
                    if isinstance(expected_val, (int, float)) and isinstance(actual_val, (int, float)):
                        if math.isclose(float(actual_val), float(expected_val), rel_tol=1e-4, abs_tol=0.05):
                            matched = True
                            break
                    elif str(actual_val).strip() == str(expected_val).strip():
                        matched = True
                        break
            checks.append(
                {
                    "type": "expected_json_field",
                    "key": key,
                    "expected": expected_val,
                    "actual": actual_val,
                    "passed": matched,
                }
            )

    expected_min_list_len = task.get("expected_min_list_len", {})
    if expected_min_list_len:
        parsed_objs = extract_json_objects(text)
        for key, min_len in expected_min_list_len.items():
            matched = False
            actual_len = 0
            for obj in parsed_objs:
                val = obj.get(key)
                if isinstance(val, list):
                    unique_items = {str(x).strip() for x in val if str(x).strip()}
                    actual_len = max(actual_len, len(unique_items))
                    if len(unique_items) >= int(min_len):
                        matched = True
                        break
            checks.append(
                {
                    "type": "expected_min_list_len",
                    "key": key,
                    "expected": int(min_len),
                    "actual": actual_len,
                    "passed": matched,
                }
            )

    total = len(checks)
    passed_count = sum(1 for c in checks if c["passed"])
    passed = total > 0 and passed_count == total
    score = round(passed_count / total, 4) if total else 0.0
    return {
        "passed": passed,
        "score": score,
        "passed_checks": passed_count,
        "total_checks": total,
        "checks": checks,
    }


def load_tasks(tasks_file: Path, selected_ids: list[str] | None = None) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Load task definitions from tasks.toml."""
    with tasks_file.open("rb") as f:
        data = tomllib.load(f)
    suite = data.get("suite", {})
    tasks = data.get("tasks", [])
    if selected_ids:
        wanted = set(selected_ids)
        tasks = [t for t in tasks if t["id"] in wanted]
        missing = wanted - {t["id"] for t in tasks}
        if missing:
            raise ValueError(f"Unknown task ID(s): {sorted(missing)}")
    return suite, tasks


def _extract_usage_dict(response: Any) -> dict[str, int]:
    """Extract prompt/completion/cached/reasoning token counts from LiteLLM response."""
    usage = getattr(response, "usage", None)
    if usage is None and isinstance(response, dict):
        usage = response.get("usage")
    if usage is None:
        return {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "cached_tokens": 0,
            "reasoning_tokens": 0,
        }

    def _get(obj: Any, key: str, default: int = 0) -> int:
        val = obj.get(key, default) if isinstance(obj, dict) else getattr(obj, key, default)
        return int(val) if val is not None else default

    prompt_tokens = _get(usage, "prompt_tokens")
    completion_tokens = _get(usage, "completion_tokens")
    total_tokens = _get(usage, "total_tokens") or (prompt_tokens + completion_tokens)

    # Cached tokens: OpenAI prompt_tokens_details.cached_tokens OR DeepSeek prompt_cache_hit_tokens
    cached_tokens = _get(usage, "prompt_cache_hit_tokens")
    prompt_details = (
        usage.get("prompt_tokens_details")
        if isinstance(usage, dict)
        else getattr(usage, "prompt_tokens_details", None)
    )
    if prompt_details is not None:
        cached_tokens = max(cached_tokens, _get(prompt_details, "cached_tokens"))

    # Reasoning tokens: OpenAI/DeepSeek completion_tokens_details.reasoning_tokens
    reasoning_tokens = _get(usage, "reasoning_tokens")
    completion_details = (
        usage.get("completion_tokens_details")
        if isinstance(usage, dict)
        else getattr(usage, "completion_tokens_details", None)
    )
    if completion_details is not None:
        reasoning_tokens = max(reasoning_tokens, _get(completion_details, "reasoning_tokens"))

    return {
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": total_tokens,
        "cached_tokens": cached_tokens,
        "reasoning_tokens": reasoning_tokens,
    }


def _run_task_with_mini_swe_agent(
    task: dict[str, Any],
    prompt_text: str,
    model_name: str,
    api_base: str,
    api_key: str,
    max_steps: int,
    timeout_sec: int,
    skill_text: str = "",
) -> dict[str, Any]:
    """Execute a single task with instrumented mini-swe-agent v2 + LitellmModel."""
    try:
        from minisweagent.agents.default import DefaultAgent
        from minisweagent.environments.local import LocalEnvironment
        from minisweagent.models.litellm_model import LitellmModel
    except ImportError as exc:
        raise RuntimeError(
            "mini-swe-agent is not installed in this Python environment. "
            "Run inside the Docker sandbox via bench/agent_eval/run_sandbox.sh."
        ) from exc

    turn_metrics: list[dict[str, Any]] = []
    command_logs: list[dict[str, Any]] = []

    class InstrumentedMagpieModel(LitellmModel):
        """LitellmModel subclass forcing /v1/chat/completions and recording per-turn metrics."""

        def _query(self, messages: list[dict[str, Any]], **kwargs: Any) -> Any:
            t0 = time.perf_counter()
            response = super()._query(messages, **kwargs)
            latency_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            usage = _extract_usage_dict(response)
            cost_usd = estimate_cost_usd(
                usage["prompt_tokens"],
                usage["completion_tokens"],
                usage["cached_tokens"],
            )
            turn_metrics.append(
                {
                    "turn": len(turn_metrics) + 1,
                    "latency_ms": latency_ms,
                    "prompt_tokens": usage["prompt_tokens"],
                    "completion_tokens": usage["completion_tokens"],
                    "total_tokens": usage["total_tokens"],
                    "cached_tokens": usage["cached_tokens"],
                    "reasoning_tokens": usage["reasoning_tokens"],
                    "estimated_cost_usd": cost_usd,
                }
            )
            return response

    class InstrumentedLocalEnvironment(LocalEnvironment):
        """LocalEnvironment subclass capturing every bash command and stdout/stderr size.

        When running as root inside the sandbox container with an `agent` user present,
        drops privileges via `runuser -u agent` so the agent cannot inspect `/opt/agent_eval`.
        """

        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args, **kwargs)
            self._drop_to_agent = False
            if hasattr(os, "geteuid") and os.geteuid() == 0:
                try:
                    import pwd

                    pwd.getpwnam("agent")
                    self._drop_to_agent = True
                except KeyError:
                    self._drop_to_agent = False

        def execute(self, action: Any, cwd: str = "", *, timeout: int | None = None) -> dict[str, Any]:
            command = action.get("command", "") if isinstance(action, dict) else str(action)
            exec_action: Any = action
            if self._drop_to_agent and command:
                import shlex

                wrapped = f"runuser -u agent -- bash -c {shlex.quote(command)}"
                exec_action = {**action, "command": wrapped} if isinstance(action, dict) else wrapped
            t0 = time.perf_counter()
            result = super().execute(exec_action, cwd=cwd, timeout=timeout or timeout_sec)
            duration_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            output = str(result.get("output", ""))
            out_bytes = len(output.encode("utf-8"))
            command_logs.append(
                {
                    "step": len(command_logs) + 1,
                    "turn": max(1, len(turn_metrics)),
                    "command": command,
                    "returncode": int(result.get("returncode", 0)),
                    "duration_ms": duration_ms,
                    "output_bytes": out_bytes,
                    "estimated_output_tokens": estimate_tokens(output),
                    "output_preview": output[:500],
                }
            )
            return result

    model = InstrumentedMagpieModel(
        model_name=model_name,
        cost_tracking="ignore_errors",
        model_kwargs={
            "api_base": api_base,
            "api_key": api_key,
            "custom_llm_provider": "openai",
            "drop_params": True,
            "temperature": 0.0,
        },
    )
    env = InstrumentedLocalEnvironment(cwd="/workspace" if Path("/workspace").exists() else os.getcwd())
    effective_system_prompt = SYSTEM_PROMPT
    if skill_text.strip():
        effective_system_prompt = (
            f"{SYSTEM_PROMPT}\n\nTool reference (already loaded — no need to run `rscr --help`):\n"
            f"{skill_text.strip()}"
        )
    agent = DefaultAgent(
        model=model,
        env=env,
        system_template=effective_system_prompt,
        instance_template=INSTANCE_TEMPLATE,
        step_limit=max_steps,
        cost_limit=0.0,
    )

    started_at = datetime.now(timezone.utc).isoformat()
    t_start = time.perf_counter()
    exit_status = "Unknown"
    submission = ""
    error_message = ""
    try:
        run_result = agent.run(prompt_text)
        if isinstance(run_result, dict):
            exit_status = str(run_result.get("exit_status", "Completed"))
            submission = str(run_result.get("submission", ""))
        elif isinstance(run_result, tuple) and len(run_result) >= 2:
            exit_status = str(run_result[0])
            submission = str(run_result[1])
        else:
            exit_status = "Completed"
            submission = str(run_result or "")
    except Exception as exc:  # noqa: BLE001
        exit_status = type(exc).__name__
        error_message = str(exc)

    duration_sec = round(time.perf_counter() - t_start, 3)

    # Fall back to last assistant message if submission is empty
    if not submission.strip():
        for msg in reversed(getattr(agent, "messages", [])):
            if msg.get("role") == "assistant" and msg.get("content"):
                submission = str(msg["content"])
                break

    grading = grade_submission(task, submission)
    totals = {
        "turns": len(turn_metrics),
        "prompt_tokens": sum(t["prompt_tokens"] for t in turn_metrics),
        "completion_tokens": sum(t["completion_tokens"] for t in turn_metrics),
        "total_tokens": sum(t["total_tokens"] for t in turn_metrics),
        "cached_tokens": sum(t["cached_tokens"] for t in turn_metrics),
        "reasoning_tokens": sum(t["reasoning_tokens"] for t in turn_metrics),
        "estimated_cost_usd": round(sum(t["estimated_cost_usd"] for t in turn_metrics), 6),
        "duration_sec": duration_sec,
    }

    return {
        "schema_version": "1.0",
        "task_id": task["id"],
        "category": task.get("category", ""),
        "model": model_name,
        "api_base": api_base,
        "started_at": started_at,
        "exit_status": exit_status,
        "error": error_message,
        "submission": submission,
        "grading": grading,
        "totals": totals,
        "turns": turn_metrics,
        "commands": command_logs,
        "messages": getattr(agent, "messages", []),
    }


def dry_run_fixtures(tasks: list[dict[str, Any]], base_url: str) -> int:
    """Verify all fixture endpoints respond as expected without invoking any LLM."""
    ok_all = True
    for task in tasks:
        if task.get("live_web"):
            print(f"[dry-run] {task['id']}: SKIP (live_web=true)")
            continue
        url = task["url_template"].format(base_url=base_url)
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "rustscrapling-agent-eval-dryrun/1.0"})
            with urllib.request.urlopen(req, timeout=5) as resp:
                status = resp.status
                body = resp.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as err:
            status = err.code
            body = err.read().decode("utf-8", errors="replace")
        print(f"[dry-run] {task['id']}: GET {url} -> HTTP {status} ({len(body)} chars)")
        if task["id"] == "T05_error_recovery":
            if status != 404:
                ok_all = False
        elif status != 200:
            ok_all = False
    return 0 if ok_all else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Run RustScrapling AI-native agent benchmark.")
    parser.add_argument("--tasks-file", type=Path, default=Path(__file__).parent / "tasks.toml")
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--tasks", default="", help="Comma-separated task IDs to run")
    parser.add_argument(
        "--model",
        default=os.environ.get("AGENT_EVAL_MODEL", ALLOWED_MODEL_CANONICAL),
        help="Model name (strictly restricted to Magpie DeepSeek auto/deepseek-v4.1-flash-1017)",
    )
    parser.add_argument(
        "--api-base",
        default=os.environ.get("OPENAI_API_BASE", "http://127.0.0.1:3425/v1"),
        help="Magpie OpenAI-compatible base URL",
    )
    parser.add_argument("--api-key", default=os.environ.get("OPENAI_API_KEY", "magpie-local"))
    parser.add_argument("--max-steps", type=int, default=0, help="Override max steps per task (0 = task default)")
    parser.add_argument("--fixture-port", type=int, default=0, help="Port for local fixture server (0 = ephemeral)")
    parser.add_argument(
        "--with-skill",
        action="store_true",
        help="Preload `rscr skills get --compact` into the agent system prompt (zero-discovery mode)",
    )
    parser.add_argument("--dry-run-fixtures", action="store_true", help="Check fixture server only without LLM calls")
    args = parser.parse_args()

    canonical_model = validate_model_policy(args.model)
    selected_ids = [s.strip() for s in args.tasks.split(",") if s.strip()] or None
    suite, tasks = load_tasks(args.tasks_file, selected_ids)

    args.output_dir.mkdir(parents=True, exist_ok=True)
    transcripts_dir = args.output_dir / "transcripts"
    transcripts_dir.mkdir(parents=True, exist_ok=True)
    jsonl_path = args.output_dir / "runs.jsonl"

    with FixtureServer(host="127.0.0.1", port=args.fixture_port) as server:
        base_url = server.base_url
        if args.dry_run_fixtures:
            return dry_run_fixtures(tasks, base_url)

        skill_text = ""
        if args.with_skill:
            import subprocess

            proc = subprocess.run(
                ["rscr", "skills", "get", "--compact"],
                capture_output=True,
                text=True,
                check=True,
            )
            skill_text = proc.stdout.strip()

        run_meta = {
            "suite": suite.get("name", "rustscrapling-agent-eval"),
            "model": canonical_model,
            "api_base": args.api_base,
            "with_skill": bool(args.with_skill),
            "skill_bytes": len(skill_text.encode("utf-8")),
            "started_at": datetime.now(timezone.utc).isoformat(),
            "task_ids": [t["id"] for t in tasks],
        }
        (args.output_dir / "run_meta.json").write_text(json.dumps(run_meta, indent=2), encoding="utf-8")

        any_failed = False
        for task in tasks:
            url = task["url_template"].format(base_url=base_url)
            prompt_text = task["prompt"].format(url=url, base_url=base_url).strip()
            max_steps = args.max_steps or int(task.get("max_steps", suite.get("default_max_steps", 12)))
            timeout_sec = int(task.get("timeout_sec", suite.get("default_timeout_sec", 180)))

            print(f"[runner] Starting {task['id']} (model={canonical_model}, max_steps={max_steps})...", flush=True)
            record = _run_task_with_mini_swe_agent(
                task=task,
                prompt_text=prompt_text,
                model_name=canonical_model,
                api_base=args.api_base,
                api_key=args.api_key,
                max_steps=max_steps,
                timeout_sec=timeout_sec,
                skill_text=skill_text,
            )

            transcript_path = transcripts_dir / f"{task['id']}.json"
            transcript_path.write_text(json.dumps(record, indent=2, ensure_ascii=False), encoding="utf-8")

            summary_row = {k: v for k, v in record.items() if k != "messages"}
            with jsonl_path.open("a", encoding="utf-8") as jf:
                jf.write(json.dumps(summary_row, ensure_ascii=False) + "\n")

            passed = record["grading"]["passed"]
            totals = record["totals"]
            status_tag = "PASS" if passed else "FAIL"
            print(
                f"[runner] {task['id']}: {status_tag} | turns={totals['turns']} "
                f"| total_tokens={totals['total_tokens']} (cached={totals['cached_tokens']}) "
                f"| {totals['duration_sec']}s",
                flush=True,
            )
            if not passed:
                any_failed = True

        return 1 if any_failed else 0


if __name__ == "__main__":
    sys.exit(main())
