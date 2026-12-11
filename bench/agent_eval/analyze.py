#!/usr/bin/env python3
"""Token, transcript, context-bloat, and tool-bottleneck analyzer for RustScrapling agent_eval."""

from __future__ import annotations

import argparse
import json
import re
import shlex
import sys
from collections import Counter
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

RSCR_BINARIES = {"rscr", "rustscrapling"}
TRACKED_FLAGS = {
    "--md",
    "--markdown",
    "--fields",
    "--outline",
    "--section",
    "--help-json",
    "--skill",
    "--json",
    "--text",
    "--selector",
    "--css",
    "--xpath",
    "--max-chars",
    "--limit",
    "--help",
    "-h",
}
FALLBACK_PATTERNS = [
    ("curl", re.compile(r"(?:^|[;&|]\s*)curl\b")),
    ("wget", re.compile(r"(?:^|[;&|]\s*)wget\b")),
    (
        "python_http",
        re.compile(r"\bpython3?\b.*(?:urllib|requests|httpx|http\.client|BeautifulSoup|bs4)"),
    ),
    ("text_browser", re.compile(r"(?:^|[;&|]\s*)(?:lynx|w3m|links)\b")),
]
HELP_PATTERN = re.compile(r"(?:--help-json|--help|\s-h(?:\s|$)|\bman\s+(?:rscr|rustscrapling))")
URL_PATTERN = re.compile(r"https?://[^\s'\"<>\\|),;\]]+")
FETCH_SUBCOMMANDS = {"auto", "get", "fetch", "stealth", "md", "research", "crawl"}
SHELL_PIPE_HACK_PATTERN = re.compile(r"\|\s*(?:head|tail|grep|egrep|rg|awk|sed|cut|jq|python3?)\b")
IDIOMATIC_FLAGS = {
    "--md",
    "--markdown",
    "--query",
    "--outline",
    "--section",
    "--max-chars",
    "--fields",
    "--stdin",
    "--posts-only",
    "--sort",
    "--min-likes",
    "--unroll",
    "--broad",
    "--limit",
    "--count",
    "--from",
    "--lang",
    "--exclude",
    "--since",
    "--until",
    "--max-urls",
    "-o",
    "--out",
}


def _normalize_audit_url(raw: str) -> str:
    url = raw.rstrip(".,;:)")
    return url.split("#", 1)[0]


def load_transcripts(run_dir: Path) -> list[dict[str, Any]]:
    """Load all task transcript JSON files from a run directory."""
    transcripts_dir = run_dir / "transcripts"
    files = sorted(transcripts_dir.glob("*.json")) if transcripts_dir.is_dir() else sorted(run_dir.glob("*.json"))
    records: list[dict[str, Any]] = []
    for path in files:
        if path.name in {"run_meta.json", "report.json", "ab_compare.json"}:
            continue
        data = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "task_id" in data:
            records.append(data)
    return records


def _parse_rscr_invocations(command: str) -> list[dict[str, Any]]:
    """Extract rscr/rustscrapling subcommands and flags from a shell command string."""
    invocations: list[dict[str, Any]] = []
    # Split compound shell pipelines/chains roughly on &&, ||, ;, |
    segments = re.split(r"\s*(?:&&|\|\||;|\|)\s*", command)
    for seg in segments:
        seg = seg.strip()
        if not seg:
            continue
        try:
            tokens = shlex.split(seg)
        except ValueError:
            tokens = seg.split()
        if not tokens:
            continue
        # Skip leading env assignments (FOO=bar rscr ...)
        idx = 0
        while idx < len(tokens) and "=" in tokens[idx] and not tokens[idx].startswith("-"):
            idx += 1
        if idx >= len(tokens):
            continue
        binary = Path(tokens[idx]).name
        if binary not in RSCR_BINARIES:
            continue

        rest = tokens[idx + 1 :]
        subcommand = "<none>"
        flags: list[str] = []
        for tok in rest:
            if tok.startswith("-"):
                flag_name = tok.split("=", 1)[0]
                flags.append(flag_name)
            elif subcommand == "<none>" and not tok.startswith("http://") and not tok.startswith("https://"):
                subcommand = tok
        invocations.append({"binary": binary, "subcommand": subcommand, "flags": flags})
    return invocations


def _detect_fallbacks(command: str) -> list[str]:
    """Detect non-RustScrapling HTTP/scraping fallback tools in a shell command."""
    hits: list[str] = []
    for label, pattern in FALLBACK_PATTERNS:
        if pattern.search(command):
            hits.append(label)
    return hits


def _safe_domains(urls: set[str]) -> set[str]:
    out: set[str] = set()
    for u in urls:
        try:
            netloc = urlparse(u).netloc.lower()
            if netloc:
                out.add(netloc)
        except ValueError:
            continue
    return out


def analyze_run(run_dir: Path, top_n: int = 10) -> dict[str, Any]:
    """Compute comprehensive token, context-bloat, and tool-bottleneck metrics for a run."""
    records = load_transcripts(run_dir)
    if not records:
        raise FileNotFoundError(f"No task transcripts found in {run_dir}")

    task_summaries: list[dict[str, Any]] = []
    context_curves: dict[str, dict[str, Any]] = {}
    subcommand_counts: Counter[str] = Counter()
    flag_counts: Counter[str] = Counter()
    fallback_counts: Counter[str] = Counter()
    fallback_events: list[dict[str, Any]] = []
    all_commands: list[dict[str, Any]] = []

    total_rscr_calls = 0
    idiomatic_rscr_calls = 0
    md_rscr_calls = 0
    pipe_hack_rscr_calls = 0
    failed_cmd_count = 0
    retry_cmd_count = 0
    help_cmd_count = 0
    wasted_turns_set: set[tuple[str, int]] = set()
    wasted_tokens = 0
    fetched_url_requests: list[str] = []
    unique_fetched_urls: set[str] = set()
    fetch_error_events: list[dict[str, Any]] = []
    research_calls = 0

    for rec in records:
        task_id = rec["task_id"]
        turns = rec.get("turns", [])
        commands = rec.get("commands", [])
        totals = rec.get("totals", {})
        grading = rec.get("grading", {})

        prompt_tokens = int(totals.get("prompt_tokens", sum(t.get("prompt_tokens", 0) for t in turns)))
        completion_tokens = int(totals.get("completion_tokens", sum(t.get("completion_tokens", 0) for t in turns)))
        total_tokens = int(totals.get("total_tokens", prompt_tokens + completion_tokens))
        cached_tokens = int(totals.get("cached_tokens", sum(t.get("cached_tokens", 0) for t in turns)))
        reasoning_tokens = int(totals.get("reasoning_tokens", sum(t.get("reasoning_tokens", 0) for t in turns)))
        duration_sec = float(totals.get("duration_sec", 0.0))
        cost_usd = float(totals.get("estimated_cost_usd", 0.0))
        cache_hit_rate = round((cached_tokens / prompt_tokens) * 100.0, 2) if prompt_tokens > 0 else 0.0

        task_summaries.append(
            {
                "task_id": task_id,
                "category": rec.get("category", ""),
                "passed": bool(grading.get("passed", False)),
                "score": float(grading.get("score", 0.0)),
                "turns": len(turns) or int(totals.get("turns", 0)),
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "cached_tokens": cached_tokens,
                "reasoning_tokens": reasoning_tokens,
                "total_tokens": total_tokens,
                "cache_hit_rate_pct": cache_hit_rate,
                "duration_sec": duration_sec,
                "estimated_cost_usd": cost_usd,
                "exit_status": rec.get("exit_status", ""),
            }
        )

        # Context bloat curve: prompt_tokens across turns 1..N
        prompt_series = [int(t.get("prompt_tokens", 0)) for t in turns]
        deltas = [prompt_series[i] - prompt_series[i - 1] for i in range(1, len(prompt_series))]
        max_jump_delta = max(deltas) if deltas else 0
        max_jump_turn = (deltas.index(max_jump_delta) + 2) if deltas else (1 if prompt_series else 0)
        # Find command executed on the turn before max_jump_turn
        trigger_cmd = ""
        if max_jump_turn >= 2:
            prior_cmds = [c["command"] for c in commands if int(c.get("turn", 0)) == max_jump_turn - 1]
            trigger_cmd = " ; ".join(prior_cmds)

        context_curves[task_id] = {
            "prompt_tokens_by_turn": prompt_series,
            "start_prompt_tokens": prompt_series[0] if prompt_series else 0,
            "end_prompt_tokens": prompt_series[-1] if prompt_series else 0,
            "total_growth_tokens": (prompt_series[-1] - prompt_series[0]) if len(prompt_series) >= 2 else 0,
            "avg_growth_per_turn": round(sum(deltas) / len(deltas), 1) if deltas else 0.0,
            "max_jump_turn": max_jump_turn,
            "max_jump_delta": max_jump_delta,
            "max_jump_trigger_command": trigger_cmd,
        }

        turn_token_map = {int(t.get("turn", i + 1)): int(t.get("total_tokens", 0)) for i, t in enumerate(turns)}
        seen_normalized_cmds: set[str] = set()

        for cmd_entry in commands:
            cmd = str(cmd_entry.get("command", "")).strip()
            rc = int(cmd_entry.get("returncode", 0))
            turn_idx = int(cmd_entry.get("turn", 0))
            out_bytes = int(cmd_entry.get("output_bytes", 0))
            est_out_tokens = int(cmd_entry.get("estimated_output_tokens", 0))

            invocations = _parse_rscr_invocations(cmd)
            total_rscr_calls += len(invocations)
            has_pipe_hack = bool(SHELL_PIPE_HACK_PATTERN.search(cmd))
            if invocations and has_pipe_hack:
                pipe_hack_rscr_calls += 1
            has_fetch_cmd = False
            has_research_cmd = False
            for inv in invocations:
                subcommand_counts[inv["subcommand"]] += 1
                inv_flags = set(inv["flags"])
                if inv_flags & IDIOMATIC_FLAGS:
                    idiomatic_rscr_calls += 1
                if "--md" in inv_flags or "--markdown" in inv_flags:
                    md_rscr_calls += 1
                if inv["subcommand"] in FETCH_SUBCOMMANDS or inv["subcommand"] == "<none>":
                    has_fetch_cmd = True
                if inv["subcommand"] == "research":
                    has_research_cmd = True
                    research_calls += 1
                for flg in inv["flags"]:
                    if flg in TRACKED_FLAGS or flg.startswith("--"):
                        flag_counts[flg] += 1

            out_preview = str(cmd_entry.get("output_preview", ""))
            if has_fetch_cmd and not HELP_PATTERN.search(cmd):
                cmd_urls = [_normalize_audit_url(u) for u in URL_PATTERN.findall(cmd)]
                if cmd_urls:
                    fetched_url_requests.extend(cmd_urls)
                    unique_fetched_urls.update(cmd_urls)
                elif has_research_cmd:
                    res_urls = [_normalize_audit_url(u) for u in URL_PATTERN.findall(out_preview)]
                    if res_urls:
                        fetched_url_requests.extend(res_urls)
                        unique_fetched_urls.update(res_urls)
                if (
                    rc != 0
                    or '"ok":false' in out_preview
                    or '"error":{' in out_preview
                ):
                    fetch_error_events.append(
                        {
                            "task_id": task_id,
                            "turn": turn_idx,
                            "returncode": rc,
                            "command": cmd[:120],
                        }
                    )

            is_failed = rc != 0
            norm_cmd = re.sub(r"\s+", " ", cmd)
            is_retry = norm_cmd in seen_normalized_cmds
            seen_normalized_cmds.add(norm_cmd)
            is_help = bool(HELP_PATTERN.search(cmd))

            if is_failed:
                failed_cmd_count += 1
            if is_retry:
                retry_cmd_count += 1
            if is_help:
                help_cmd_count += 1
            if (is_failed or is_retry or is_help) and (task_id, turn_idx) not in wasted_turns_set:
                wasted_turns_set.add((task_id, turn_idx))
                wasted_tokens += turn_token_map.get(turn_idx, 0)

            fallbacks = _detect_fallbacks(cmd)
            for fb in fallbacks:
                fallback_counts[fb] += 1
                fallback_events.append({"task_id": task_id, "turn": turn_idx, "tool": fb, "command": cmd})

            all_commands.append(
                {
                    "task_id": task_id,
                    "turn": turn_idx,
                    "returncode": rc,
                    "output_bytes": out_bytes,
                    "estimated_output_tokens": est_out_tokens,
                    "command": cmd,
                }
            )

    top_stdout_commands = sorted(
        all_commands,
        key=lambda c: (c["estimated_output_tokens"], c["output_bytes"]),
        reverse=True,
    )[:top_n]

    n_tasks = len(task_summaries)
    n_passed = sum(1 for t in task_summaries if t["passed"])
    agg_prompt = sum(t["prompt_tokens"] for t in task_summaries)
    agg_completion = sum(t["completion_tokens"] for t in task_summaries)
    agg_cached = sum(t["cached_tokens"] for t in task_summaries)
    agg_reasoning = sum(t["reasoning_tokens"] for t in task_summaries)
    agg_total = sum(t["total_tokens"] for t in task_summaries)
    agg_turns = sum(t["turns"] for t in task_summaries)
    agg_duration = round(sum(t["duration_sec"] for t in task_summaries), 3)
    agg_cost = round(sum(t["estimated_cost_usd"] for t in task_summaries), 6)

    # Agent Tool-Use Mastery Score (0-100): measures how skillfully the AI uses rscr
    pass_rate = (n_passed / n_tasks) if n_tasks else 0.0
    pass_score = round(pass_rate * 30.0, 1)

    idiomatic_ratio = (idiomatic_rscr_calls / total_rscr_calls) if total_rscr_calls else 0.0
    md_ratio = (md_rscr_calls / total_rscr_calls) if total_rscr_calls else 0.0
    pipe_hack_ratio = (pipe_hack_rscr_calls / total_rscr_calls) if total_rscr_calls else 0.0
    idiomatic_rscr_score = round(
        max(0.0, min(25.0, idiomatic_ratio * 15.0 + md_ratio * 10.0 - pipe_hack_ratio * 12.0)),
        1,
    )

    waste_ratio = (len(wasted_turns_set) / agg_turns) if agg_turns else 0.0
    fb_total = sum(fallback_counts.values())
    zero_waste_score = round(
        max(0.0, 20.0 - waste_ratio * 25.0 - fb_total * 5.0),
        1,
    )

    dup_fetches = max(0, len(fetched_url_requests) - len(unique_fetched_urls))
    dup_ratio = (dup_fetches / len(fetched_url_requests)) if fetched_url_requests else 0.0
    fetch_discipline_score = round(
        max(0.0, min(15.0, 15.0 * (1.0 - min(1.0, dup_ratio)) - len(fetch_error_events) * 1.5)),
        1,
    )

    avg_tokens_per_task = (agg_total / n_tasks) if n_tasks else 0.0
    # Full 10 pts at <= 15k tokens/task, linearly tapering down to 0 at >= 55k tokens/task
    token_efficiency_score = round(
        max(0.0, min(10.0, 10.0 * (1.0 - max(0.0, avg_tokens_per_task - 15000.0) / 40000.0))),
        1,
    )
    mastery_total = round(
        pass_score
        + idiomatic_rscr_score
        + zero_waste_score
        + fetch_discipline_score
        + token_efficiency_score,
        1,
    )

    return {
        "run_dir": str(run_dir),
        "model": records[0].get("model", "unknown"),
        "aggregate": {
            "tasks_total": n_tasks,
            "tasks_passed": n_passed,
            "pass_rate_pct": round((n_passed / n_tasks) * 100.0, 2) if n_tasks else 0.0,
            "total_turns": agg_turns,
            "avg_turns_per_task": round(agg_turns / n_tasks, 2) if n_tasks else 0.0,
            "prompt_tokens": agg_prompt,
            "completion_tokens": agg_completion,
            "cached_tokens": agg_cached,
            "reasoning_tokens": agg_reasoning,
            "total_tokens": agg_total,
            "cache_hit_rate_pct": round((agg_cached / agg_prompt) * 100.0, 2) if agg_prompt else 0.0,
            "total_duration_sec": agg_duration,
            "estimated_cost_usd": agg_cost,
            "mastery_score": mastery_total,
        },
        "agent_mastery": {
            "total_score": mastery_total,
            "pass_score_30": pass_score,
            "idiomatic_rscr_score_25": idiomatic_rscr_score,
            "zero_waste_score_20": zero_waste_score,
            "fetch_discipline_score_15": fetch_discipline_score,
            "token_efficiency_score_10": token_efficiency_score,
            "idiomatic_flag_rate_pct": round(idiomatic_ratio * 100.0, 1),
            "md_adoption_rate_pct": round(md_ratio * 100.0, 1),
            "shell_pipe_hack_count": pipe_hack_rscr_calls,
        },
        "tasks": task_summaries,
        "context_bloat": context_curves,
        "tool_usage": {
            "total_commands": len(all_commands),
            "rscr_invocations": total_rscr_calls,
            "subcommands": dict(subcommand_counts.most_common()),
            "flags": dict(flag_counts.most_common()),
            "failed_commands": failed_cmd_count,
            "retry_commands": retry_cmd_count,
            "help_exploration_commands": help_cmd_count,
            "wasted_turns": len(wasted_turns_set),
            "wasted_tokens": wasted_tokens,
            "fallback_total": sum(fallback_counts.values()),
            "fallback_by_tool": dict(fallback_counts.most_common()),
            "fallback_events": fallback_events,
        },
        "web_fetch_audit": {
            "total_url_requests": len(fetched_url_requests),
            "unique_urls_fetched": len(unique_fetched_urls),
            "unique_domains_fetched": len(_safe_domains(unique_fetched_urls)),
            "domains": sorted(_safe_domains(unique_fetched_urls)),
            "duplicate_url_fetches": max(0, len(fetched_url_requests) - len(unique_fetched_urls)),
            "research_calls": research_calls,
            "fetch_error_count": len(fetch_error_events),
            "fetch_error_events": fetch_error_events,
            "tokens_per_unique_page": round(agg_total / len(unique_fetched_urls), 1)
            if unique_fetched_urls
            else 0.0,
            "unique_urls": sorted(unique_fetched_urls)[:50],
        },
        "top_stdout_commands": top_stdout_commands,
    }


def _pct_delta(baseline: float, candidate: float) -> float | None:
    if baseline == 0:
        return None
    return round(((candidate - baseline) / baseline) * 100.0, 2)


def compare_runs(baseline_dir: Path, candidate_dir: Path, top_n: int = 10) -> dict[str, Any]:
    """Compare baseline vs candidate run directories for A/B loop engineering."""
    base = analyze_run(baseline_dir, top_n=top_n)
    cand = analyze_run(candidate_dir, top_n=top_n)

    b_agg = base["aggregate"]
    c_agg = cand["aggregate"]

    base_by_id = {t["task_id"]: t for t in base["tasks"]}
    cand_by_id = {t["task_id"]: t for t in cand["tasks"]}
    common_ids = sorted(set(base_by_id) | set(cand_by_id))

    per_task: list[dict[str, Any]] = []
    for tid in common_ids:
        bt = base_by_id.get(tid)
        ct = cand_by_id.get(tid)
        per_task.append(
            {
                "task_id": tid,
                "baseline_passed": bt["passed"] if bt else None,
                "candidate_passed": ct["passed"] if ct else None,
                "baseline_turns": bt["turns"] if bt else None,
                "candidate_turns": ct["turns"] if ct else None,
                "turns_delta_pct": _pct_delta(bt["turns"], ct["turns"]) if (bt and ct) else None,
                "baseline_tokens": bt["total_tokens"] if bt else None,
                "candidate_tokens": ct["total_tokens"] if ct else None,
                "tokens_delta_pct": _pct_delta(bt["total_tokens"], ct["total_tokens"]) if (bt and ct) else None,
                "baseline_duration_sec": bt["duration_sec"] if bt else None,
                "candidate_duration_sec": ct["duration_sec"] if ct else None,
            }
        )

    return {
        "baseline_dir": str(baseline_dir),
        "candidate_dir": str(candidate_dir),
        "aggregate_delta": {
            "pass_rate_pp": round(c_agg["pass_rate_pct"] - b_agg["pass_rate_pct"], 2),
            "total_tokens_delta": c_agg["total_tokens"] - b_agg["total_tokens"],
            "total_tokens_delta_pct": _pct_delta(b_agg["total_tokens"], c_agg["total_tokens"]),
            "prompt_tokens_delta_pct": _pct_delta(b_agg["prompt_tokens"], c_agg["prompt_tokens"]),
            "completion_tokens_delta_pct": _pct_delta(b_agg["completion_tokens"], c_agg["completion_tokens"]),
            "total_turns_delta": c_agg["total_turns"] - b_agg["total_turns"],
            "total_turns_delta_pct": _pct_delta(b_agg["total_turns"], c_agg["total_turns"]),
            "duration_sec_delta": round(c_agg["total_duration_sec"] - b_agg["total_duration_sec"], 3),
            "wasted_turns_delta": cand["tool_usage"]["wasted_turns"] - base["tool_usage"]["wasted_turns"],
            "fallback_delta": cand["tool_usage"]["fallback_total"] - base["tool_usage"]["fallback_total"],
            "mastery_score_delta": round(c_agg.get("mastery_score", 0.0) - b_agg.get("mastery_score", 0.0), 1),
        },
        "baseline": base,
        "candidate": cand,
        "per_task": per_task,
    }


def render_markdown_report(report: dict[str, Any]) -> str:
    """Render single-run analysis JSON into a readable Markdown report."""
    agg = report["aggregate"]
    tu = report["tool_usage"]
    lines = [
        "# RustScrapling Agent Evaluation Report",
        "",
        f"- **Model**: `{report['model']}`",
        f"- **Pass Rate**: **{agg['tasks_passed']}/{agg['tasks_total']}** ({agg['pass_rate_pct']}%)",
        f"- **Total Tokens**: `{agg['total_tokens']:,}` (prompt: `{agg['prompt_tokens']:,}`, completion: `{agg['completion_tokens']:,}`, cached: `{agg['cached_tokens']:,}` [{agg['cache_hit_rate_pct']}%], reasoning: `{agg['reasoning_tokens']:,}`)",
        f"- **Turns / Duration / Est. Cost**: `{agg['total_turns']}` turns (avg `{agg['avg_turns_per_task']}`/task) | `{agg['total_duration_sec']}s` | `${agg['estimated_cost_usd']:.5f}`",
        "",
        "## 1. Task Summary",
        "",
        "| Task | Pass | Turns | Prompt | Completion | Cached | Reasoning | Total | Time (s) | Cost ($) |",
        "| :--- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for t in report["tasks"]:
        mark = "PASS" if t["passed"] else "FAIL"
        lines.append(
            f"| `{t['task_id']}` | {mark} | {t['turns']} | {t['prompt_tokens']:,} | "
            f"{t['completion_tokens']:,} | {t['cached_tokens']:,} | {t['reasoning_tokens']:,} | "
            f"{t['total_tokens']:,} | {t['duration_sec']:.2f} | {t['estimated_cost_usd']:.5f} |"
        )

    lines.extend(["", "## 2. Context Bloat Curve (Prompt Tokens per Turn)", ""])
    lines.append("| Task | Curve (Turn 1 -> N) | Total Growth | Max Jump Turn | Max Jump (+tokens) | Trigger Command |")
    lines.append("| :--- | :--- | ---: | :---: | ---: | :--- |")
    for tid, curve in report["context_bloat"].items():
        series_str = " -> ".join(str(x) for x in curve["prompt_tokens_by_turn"]) or "-"
        trig = curve["max_jump_trigger_command"].replace("|", "\\|")[:80] or "-"
        lines.append(
            f"| `{tid}` | `{series_str}` | +{curve['total_growth_tokens']:,} | T{curve['max_jump_turn']} | "
            f"+{curve['max_jump_delta']:,} | `{trig}` |"
        )

    lines.extend(
        [
            "",
            "## 3. Tool Usage & Bottleneck Analysis",
            "",
            f"- **`rscr` / `rustscrapling` invocations**: `{tu['rscr_invocations']}` / `{tu['total_commands']}` total shell commands",
            f"- **Subcommands**: `{json.dumps(tu['subcommands'], ensure_ascii=False)}`",
            f"- **Flags**: `{json.dumps(tu['flags'], ensure_ascii=False)}`",
            f"- **Wasted overhead**: failed=`{tu['failed_commands']}`, retries=`{tu['retry_commands']}`, help_exploration=`{tu['help_exploration_commands']}` -> `{tu['wasted_turns']}` turns (`{tu['wasted_tokens']:,}` tokens)",
            f"- **Non-`rscr` fallbacks (`curl`/`wget`/`python`)**: `{tu['fallback_total']}` (`{json.dumps(tu['fallback_by_tool'], ensure_ascii=False)}`)",
            "",
            "### Top Stdout Token-Consuming Commands",
            "",
            "| Rank | Task | Turn | RC | Output Bytes | Est. Tokens | Command |",
            "| ---: | :--- | :---: | :---: | ---: | ---: | :--- |",
        ]
    )
    for idx, cmd in enumerate(report["top_stdout_commands"], start=1):
        snippet = cmd["command"].replace("|", "\\|")[:90]
        lines.append(
            f"| {idx} | `{cmd['task_id']}` | T{cmd['turn']} | {cmd['returncode']} | "
            f"{cmd['output_bytes']:,} | {cmd['estimated_output_tokens']:,} | `{snippet}` |"
        )

    wfa = report.get("web_fetch_audit", {})
    if wfa:
        lines.extend(
            [
                "",
                "## 4. Web Fetch Audit (Pages, Errors & Waste)",
                "",
                f"- **Unique Pages Fetched**: `{wfa.get('unique_urls_fetched', 0)}` across **`{wfa.get('unique_domains_fetched', 0)}` domains** (total URL requests: `{wfa.get('total_url_requests', 0)}`, duplicate fetches: `{wfa.get('duplicate_url_fetches', 0)}`)",
                f"- **Domains**: `{json.dumps(wfa.get('domains', []), ensure_ascii=False)}`",
                f"- **Fetch Errors / Partial Failures**: `{wfa.get('fetch_error_count', 0)}` | **`rscr research` calls**: `{wfa.get('research_calls', 0)}`",
                f"- **Token Efficiency**: `{wfa.get('tokens_per_unique_page', 0.0):,.1f}` tokens / unique fetched page",
            ]
        )

    am = report.get("agent_mastery", {})
    if am:
        lines.extend(
            [
                "",
                "## 5. Agent Tool-Use Mastery Score (0-100)",
                "",
                f"- **Mastery Score**: **{am.get('total_score', 0.0):.1f} / 100** "
                f"(Pass `{am.get('pass_score_30', 0):.1f}/30` | Idiomatic `rscr` `{am.get('idiomatic_rscr_score_25', 0):.1f}/25` | "
                f"Zero-Waste `{am.get('zero_waste_score_20', 0):.1f}/20` | Fetch Discipline `{am.get('fetch_discipline_score_15', 0):.1f}/15` | "
                f"Token Efficiency `{am.get('token_efficiency_score_10', 0):.1f}/10`)",
                f"- **Tool Hygiene**: idiomatic flags=`{am.get('idiomatic_flag_rate_pct', 0):.1f}%` | `--md` adoption=`{am.get('md_adoption_rate_pct', 0):.1f}%` | shell pipe hacks (`| head`/`grep`/`jq`/`py`)=`{am.get('shell_pipe_hack_count', 0)}`",
            ]
        )

    return "\n".join(lines) + "\n"


def render_ab_markdown(comparison: dict[str, Any]) -> str:
    """Render A/B comparison JSON into a readable Markdown table."""
    d = comparison["aggregate_delta"]
    b_agg = comparison["baseline"]["aggregate"]
    c_agg = comparison["candidate"]["aggregate"]

    def _fmt_pct(val: float | None) -> str:
        if val is None:
            return "n/a"
        sign = "+" if val > 0 else ""
        return f"{sign}{val:.2f}%"

    lines = [
        "# RustScrapling Agent Evaluation A/B Comparison",
        "",
        f"- **Baseline**: `{comparison['baseline_dir']}`",
        f"- **Candidate**: `{comparison['candidate_dir']}`",
        "",
        "## Aggregate Delta",
        "",
        "| Metric | Baseline | Candidate | Delta |",
        "| :--- | ---: | ---: | ---: |",
        f"| Pass Rate | {b_agg['pass_rate_pct']}% | {c_agg['pass_rate_pct']}% | {d['pass_rate_pp']:+.2f} pp |",
        f"| Agent Mastery Score | {b_agg.get('mastery_score', 0.0):.1f}/100 | {c_agg.get('mastery_score', 0.0):.1f}/100 | {d.get('mastery_score_delta', 0.0):+.1f} |",
        f"| Total Tokens | {b_agg['total_tokens']:,} | {c_agg['total_tokens']:,} | {d['total_tokens_delta']:+,} ({_fmt_pct(d['total_tokens_delta_pct'])}) |",
        f"| Total Turns | {b_agg['total_turns']} | {c_agg['total_turns']} | {d['total_turns_delta']:+d} ({_fmt_pct(d['total_turns_delta_pct'])}) |",
        f"| Wasted Turns | {comparison['baseline']['tool_usage']['wasted_turns']} | {comparison['candidate']['tool_usage']['wasted_turns']} | {d['wasted_turns_delta']:+d} |",
        f"| Fallbacks (`curl`/`py`) | {comparison['baseline']['tool_usage']['fallback_total']} | {comparison['candidate']['tool_usage']['fallback_total']} | {d['fallback_delta']:+d} |",
        f"| Unique Pages Fetched | {comparison['baseline'].get('web_fetch_audit', {}).get('unique_urls_fetched', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('unique_urls_fetched', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('unique_urls_fetched', 0) - comparison['baseline'].get('web_fetch_audit', {}).get('unique_urls_fetched', 0):+d} |",
        f"| Unique Domains | {comparison['baseline'].get('web_fetch_audit', {}).get('unique_domains_fetched', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('unique_domains_fetched', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('unique_domains_fetched', 0) - comparison['baseline'].get('web_fetch_audit', {}).get('unique_domains_fetched', 0):+d} |",
        f"| Duplicate URL Fetches | {comparison['baseline'].get('web_fetch_audit', {}).get('duplicate_url_fetches', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('duplicate_url_fetches', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('duplicate_url_fetches', 0) - comparison['baseline'].get('web_fetch_audit', {}).get('duplicate_url_fetches', 0):+d} |",
        f"| Fetch Errors | {comparison['baseline'].get('web_fetch_audit', {}).get('fetch_error_count', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('fetch_error_count', 0)} | {comparison['candidate'].get('web_fetch_audit', {}).get('fetch_error_count', 0) - comparison['baseline'].get('web_fetch_audit', {}).get('fetch_error_count', 0):+d} |",
        f"| Tokens / Unique Page | {comparison['baseline'].get('web_fetch_audit', {}).get('tokens_per_unique_page', 0.0):,.1f} | {comparison['candidate'].get('web_fetch_audit', {}).get('tokens_per_unique_page', 0.0):,.1f} | {comparison['candidate'].get('web_fetch_audit', {}).get('tokens_per_unique_page', 0.0) - comparison['baseline'].get('web_fetch_audit', {}).get('tokens_per_unique_page', 0.0):+,.1f} |",
        f"| Duration (s) | {b_agg['total_duration_sec']:.2f} | {c_agg['total_duration_sec']:.2f} | {d['duration_sec_delta']:+.2f}s |",
        "",
        "## Per-Task Comparison",
        "",
        "| Task | Pass (B -> C) | Turns (B -> C) | Tokens (B -> C) | Token Delta |",
        "| :--- | :---: | :---: | :---: | ---: |",
    ]
    for row in comparison["per_task"]:
        bp = "PASS" if row["baseline_passed"] else "FAIL"
        cp = "PASS" if row["candidate_passed"] else "FAIL"
        lines.append(
            f"| `{row['task_id']}` | {bp} -> {cp} | {row['baseline_turns']} -> {row['candidate_turns']} | "
            f"{row['baseline_tokens']:,} -> {row['candidate_tokens']:,} | {_fmt_pct(row['tokens_delta_pct'])} |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Analyze agent_eval transcripts or compare baseline vs candidate.")
    parser.add_argument("run_dir", nargs="?", type=Path, help="Single run directory containing transcripts/")
    parser.add_argument(
        "--compare",
        nargs=2,
        metavar=("BASELINE_DIR", "CANDIDATE_DIR"),
        type=Path,
        help="Compare two run directories (baseline vs candidate)",
    )
    parser.add_argument("--top-n", type=int, default=10, help="Number of top stdout-consuming commands to show")
    parser.add_argument("--markdown-out", type=Path, help="Write Markdown report to this path")
    parser.add_argument("--json-out", type=Path, help="Write JSON report to this path")
    args = parser.parse_args()

    if args.compare:
        result = compare_runs(args.compare[0], args.compare[1], top_n=args.top_n)
        md = render_ab_markdown(result)
    elif args.run_dir:
        result = analyze_run(args.run_dir, top_n=args.top_n)
        md = render_markdown_report(result)
    else:
        parser.error("Provide either run_dir or --compare BASELINE_DIR CANDIDATE_DIR")

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(result, indent=2, ensure_ascii=False), encoding="utf-8")
    if args.markdown_out:
        args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
        args.markdown_out.write_text(md, encoding="utf-8")

    print(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
