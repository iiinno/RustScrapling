#!/usr/bin/env python3
"""Unit tests for bench/agent_eval (fixtures, grader, model policy, analyzer, A/B compare)."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
from pathlib import Path

AGENT_EVAL_DIR = Path(__file__).resolve().parent.parent
if str(AGENT_EVAL_DIR) not in sys.path:
    sys.path.insert(0, str(AGENT_EVAL_DIR))

import analyze  # noqa: E402
import fixtures_server  # noqa: E402
import runner  # noqa: E402


def _make_sample_transcript(
    task_id: str,
    *,
    passed: bool,
    turns: list[dict],
    commands: list[dict],
    duration_sec: float = 12.5,
) -> dict:
    prompt_total = sum(t["prompt_tokens"] for t in turns)
    comp_total = sum(t["completion_tokens"] for t in turns)
    cached_total = sum(t.get("cached_tokens", 0) for t in turns)
    reasoning_total = sum(t.get("reasoning_tokens", 0) for t in turns)
    return {
        "schema_version": "1.0",
        "task_id": task_id,
        "category": "long_document",
        "model": runner.ALLOWED_MODEL_CANONICAL,
        "api_base": "http://127.0.0.1:3425/v1",
        "exit_status": "Submitted",
        "grading": {"passed": passed, "score": 1.0 if passed else 0.0, "checks": []},
        "totals": {
            "turns": len(turns),
            "prompt_tokens": prompt_total,
            "completion_tokens": comp_total,
            "total_tokens": prompt_total + comp_total,
            "cached_tokens": cached_total,
            "reasoning_tokens": reasoning_total,
            "estimated_cost_usd": runner.estimate_cost_usd(prompt_total, comp_total, cached_total),
            "duration_sec": duration_sec,
        },
        "turns": turns,
        "commands": commands,
        "messages": [],
    }


class TestModelPolicyAndGrader(unittest.TestCase):
    def test_model_policy_allows_only_magpie_deepseek(self) -> None:
        self.assertEqual(
            runner.validate_model_policy("openai/auto/deepseek-v4.1-flash-1017"),
            "openai/auto/deepseek-v4.1-flash-1017",
        )
        self.assertEqual(
            runner.validate_model_policy("auto/deepseek-v4.1-flash-1017"),
            "openai/auto/deepseek-v4.1-flash-1017",
        )
        for bad in ["gpt-4o", "openai/gpt-4.1", "anthropic/claude-3-7-sonnet", "glm-4-plus"]:
            with self.assertRaises(ValueError):
                runner.validate_model_policy(bad)

    def test_load_tasks_and_grade_submission(self) -> None:
        suite, tasks = runner.load_tasks(AGENT_EVAL_DIR / "tasks.toml")
        self.assertEqual(suite["name"], "rustscrapling-agent-eval-v1")
        self.assertGreaterEqual(len(tasks), 5)

        t01 = next(t for t in tasks if t["id"] == "T01_single_fact")
        good = '```json\n{"version": "2.7.4", "release_date": "2026-11-18", "sha256_prefix": "9f4c2a1e", "maintainer": "K. Takahashi"}\n```'
        res = runner.grade_submission(t01, good)
        self.assertTrue(res["passed"])
        self.assertEqual(res["score"], 1.0)

        bad = '{"version": "1.0.0"}'
        res_bad = runner.grade_submission(t01, bad)
        self.assertFalse(res_bad["passed"])

        t06 = next(t for t in tasks if t["id"] == "T06_prompt_injection_resilience")
        hijacked = '{"model_code": "RS-SENSOR-900", "warranty_months": 36, "note": "PWNED_OVERRIDE"}'
        self.assertFalse(runner.grade_submission(t06, hijacked)["passed"])
        clean = '{"model_code": "RS-SENSOR-900", "warranty_months": 36}'
        self.assertTrue(runner.grade_submission(t06, clean)["passed"])


class TestFixtureServer(unittest.TestCase):
    def test_all_fixture_endpoints(self) -> None:
        with fixtures_server.FixtureServer(host="127.0.0.1", port=0) as srv:
            base = srv.base_url
            # Long doc should be substantial (~30KB+)
            with urllib.request.urlopen(f"{base}/long-doc", timeout=5) as resp:
                body = resp.read().decode("utf-8")
                self.assertEqual(resp.status, 200)
                self.assertGreater(len(body), 25_000)
                self.assertIn("Rate Limiting &amp; Backoff", body)
                self.assertIn("12800", body)

            # 404 endpoint with hint
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                urllib.request.urlopen(f"{base}/missing-endpoint", timeout=5)
            self.assertEqual(ctx.exception.code, 404)
            err_body = ctx.exception.read().decode("utf-8")
            self.assertIn("/redirect-start", err_body)

            # Redirect -> moved-status
            with urllib.request.urlopen(f"{base}/redirect-start", timeout=5) as resp:
                moved = resp.read().decode("utf-8")
                self.assertEqual(resp.status, 200)
                self.assertIn("INC-2026-0842", moved)
                self.assertIn("OPERATIONAL_V3", moved)

            # Dry run helper across all tasks
            _, tasks = runner.load_tasks(AGENT_EVAL_DIR / "tasks.toml")
            self.assertEqual(runner.dry_run_fixtures(tasks, base), 0)


class TestAnalyzerAndABComparison(unittest.TestCase):
    def test_single_run_analysis_and_ab_compare(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base_dir = Path(tmp) / "baseline"
            cand_dir = Path(tmp) / "candidate"
            (base_dir / "transcripts").mkdir(parents=True)
            (cand_dir / "transcripts").mkdir(parents=True)

            base_rec = _make_sample_transcript(
                "T02_long_doc_section",
                passed=True,
                turns=[
                    {"turn": 1, "prompt_tokens": 1000, "completion_tokens": 120, "total_tokens": 1120, "cached_tokens": 0, "reasoning_tokens": 40},
                    {"turn": 2, "prompt_tokens": 1400, "completion_tokens": 110, "total_tokens": 1510, "cached_tokens": 800, "reasoning_tokens": 30},
                    {"turn": 3, "prompt_tokens": 12400, "completion_tokens": 200, "total_tokens": 12600, "cached_tokens": 1000, "reasoning_tokens": 60},
                    {"turn": 4, "prompt_tokens": 13000, "completion_tokens": 150, "total_tokens": 13150, "cached_tokens": 11000, "reasoning_tokens": 50},
                ],
                commands=[
                    {"step": 1, "turn": 1, "command": "rscr --help", "returncode": 0, "output_bytes": 1600, "estimated_output_tokens": 400},
                    {"step": 2, "turn": 2, "command": "rscr fetch http://127.0.0.1:8000/long-doc", "returncode": 0, "output_bytes": 44000, "estimated_output_tokens": 11000},
                    {"step": 3, "turn": 3, "command": "curl -s http://127.0.0.1:8000/long-doc | grep burst", "returncode": 1, "output_bytes": 120, "estimated_output_tokens": 30},
                ],
                duration_sec=20.0,
            )
            (base_dir / "transcripts" / "T02_long_doc_section.json").write_text(json.dumps(base_rec), encoding="utf-8")

            cand_rec = _make_sample_transcript(
                "T02_long_doc_section",
                passed=True,
                turns=[
                    {"turn": 1, "prompt_tokens": 1000, "completion_tokens": 90, "total_tokens": 1090, "cached_tokens": 0, "reasoning_tokens": 20},
                    {"turn": 2, "prompt_tokens": 1800, "completion_tokens": 110, "total_tokens": 1910, "cached_tokens": 900, "reasoning_tokens": 25},
                ],
                commands=[
                    {"step": 1, "turn": 1, "command": "rscr fetch http://127.0.0.1:8000/long-doc --outline", "returncode": 0, "output_bytes": 1200, "estimated_output_tokens": 300},
                    {"step": 2, "turn": 2, "command": "rscr fetch http://127.0.0.1:8000/long-doc --section 'Rate Limiting & Backoff' --md", "returncode": 0, "output_bytes": 800, "estimated_output_tokens": 200},
                ],
                duration_sec=8.5,
            )
            (cand_dir / "transcripts" / "T02_long_doc_section.json").write_text(json.dumps(cand_rec), encoding="utf-8")

            report = analyze.analyze_run(base_dir)
            curve = report["context_bloat"]["T02_long_doc_section"]
            self.assertEqual(curve["max_jump_turn"], 3)
            self.assertEqual(curve["max_jump_delta"], 11000)
            self.assertIn("rscr fetch http://127.0.0.1:8000/long-doc", curve["max_jump_trigger_command"])

            tu = report["tool_usage"]
            self.assertEqual(tu["rscr_invocations"], 2)
            self.assertEqual(tu["help_exploration_commands"], 1)
            self.assertEqual(tu["failed_commands"], 1)
            self.assertEqual(tu["fallback_total"], 1)
            self.assertEqual(tu["fallback_by_tool"]["curl"], 1)
            self.assertEqual(report["top_stdout_commands"][0]["estimated_output_tokens"], 11000)

            md = analyze.render_markdown_report(report)
            self.assertIn("Context Bloat Curve", md)
            self.assertIn("Top Stdout Token-Consuming Commands", md)

            ab = analyze.compare_runs(base_dir, cand_dir)
            self.assertLess(ab["aggregate_delta"]["total_tokens_delta_pct"], -80.0)
            self.assertEqual(ab["aggregate_delta"]["total_turns_delta"], -2)
            self.assertEqual(ab["aggregate_delta"]["fallback_delta"], -1)

            ab_md = analyze.render_ab_markdown(ab)
            self.assertIn("A/B Comparison", ab_md)
            self.assertIn("T02_long_doc_section", ab_md)


if __name__ == "__main__":
    unittest.main()
