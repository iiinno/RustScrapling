"""bench/compare_research_ops.py の決定論的単体試験（ネットワーク不要）."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(BENCH_DIR))
import compare_research_ops as ops  # noqa: E402


class CompareResearchOpsTests(unittest.TestCase):
    def test_assess_quality_counts_headings_dups_and_noise(self) -> None:
        text = "Line A\nLine A\nPlease accept all cookies to continue.\nLine B\n"
        md = "# Title\n\n## Sub\n\nBody text\n"
        q = ops.assess_quality(text, markdown=md)
        self.assertEqual(q["line_count"], 4)
        self.assertEqual(q["unique_lines"], 3)
        self.assertAlmostEqual(q["dup_line_ratio"], 0.25, places=3)
        self.assertEqual(q["heading_count"], 2)
        self.assertEqual(q["noise_flags"], ["cookie_banner"])

    def test_summarize_and_render_markdown_excludes_route_errors(self) -> None:
        rows = [
            {
                "id": "R01",
                "category": "docs",
                "label": "Rust Book",
                "url": "https://example.test/1",
                "tool": "rustscrapling_auto",
                "verdict": "ok",
                "error_route": False,
                "error_message": None,
                "http_status": 200,
                "tier": "http",
                "elapsed_s": 0.4,
                "text_chars": 2000,
                "heading_count": 3,
                "noise_flags": [],
            },
            {
                "id": "R02",
                "category": "bot",
                "label": "CF Page",
                "url": "https://example.test/2",
                "tool": "rustscrapling_auto",
                "verdict": "timeout",
                "error_route": False,
                "error_message": "timeout: deadline",
                "http_status": None,
                "tier": "browser",
                "elapsed_s": 30.0,
                "text_chars": 0,
                "heading_count": 0,
                "noise_flags": [],
            },
            {
                "id": "R03",
                "category": "docs",
                "label": "DNS Flake",
                "url": "https://example.test/3",
                "tool": "rustscrapling_auto",
                "verdict": "error",
                "error_route": True,
                "error_message": "dns failure",
                "http_status": None,
                "tier": None,
                "elapsed_s": 0.1,
                "text_chars": 0,
                "heading_count": 0,
                "noise_flags": [],
            },
            {
                "id": "R01",
                "category": "docs",
                "label": "Rust Book",
                "url": "https://example.test/1",
                "tool": "scrapling_fetcher",
                "verdict": "ok",
                "error_route": False,
                "error_message": None,
                "http_status": 200,
                "tier": "http",
                "elapsed_s": 0.8,
                "text_chars": 1800,
                "heading_count": 0,
                "noise_flags": ["cookie_banner"],
            },
        ]
        summary = ops.summarize_rows(rows)
        rs = summary["per_tool"]["rustscrapling_auto"]
        self.assertEqual(rs["n"], 2)
        self.assertEqual(rs["ok"], 1)
        self.assertEqual(rs["route_errors"], 1)
        self.assertEqual(rs["p50_s"], 0.4)
        up = summary["per_tool"]["scrapling_fetcher"]
        self.assertEqual(up["noise_ok_count"], 1)

        md = ops.render_markdown(rows, git_sha="5b885f5", measured_at="2026-12-07T15:00:00Z")
        self.assertIn("`rustscrapling_auto` | 1/2 (50.0%) | 1 |", md)
        self.assertIn("R02 (CF Page)", md)
        self.assertIn("`timeout`", md)

    def test_cli_dry_run_and_render_only(self) -> None:
        script = BENCH_DIR / "compare_research_ops.py"
        dry = subprocess.run(
            [sys.executable, str(script), "--ids", "R01,R12", "--dry-run"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("Targets (2)", dry.stdout)

        with tempfile.TemporaryDirectory() as tmp:
            jsonl = Path(tmp) / "sample.jsonl"
            md_out = Path(tmp) / "out.md"
            jsonl.write_text(
                json.dumps(
                    {
                        "id": "R01",
                        "category": "docs",
                        "label": "Rust Book",
                        "url": "https://example.test/1",
                        "tool": "rustscrapling_auto",
                        "verdict": "ok",
                        "error_route": False,
                        "error_message": None,
                        "http_status": 200,
                        "tier": "http",
                        "elapsed_s": 0.25,
                        "text_chars": 1500,
                        "heading_count": 4,
                        "noise_flags": [],
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            subprocess.run(
                [sys.executable, str(script), "--render-only", str(jsonl), "--md-out", str(md_out)],
                check=True,
            )
            out = md_out.read_text(encoding="utf-8")
            self.assertIn("`rustscrapling_auto` | 1/1 (100.0%)", out)

    def test_build_row_integrates_with_verdict_decide(self) -> None:
        target = ops.ResearchTarget(
            id="T01",
            category="docs",
            label="Sample",
            url="https://example.test/sample",
            expected_text="hello",
            min_text_chars=5,
        )
        ok_row = ops._build_row(
            target,
            "rustscrapling_auto",
            0.2,
            {"status": 200, "final_url": "https://example.test/sample?x=1", "text": "hello world", "tier": "http"},
            timed_out=False,
            markdown="# Hello\n\nhello world",
            tier_attempts=[],
        )
        self.assertEqual(ok_row["verdict"], "ok")
        self.assertEqual(ok_row["final_url"], "https://example.test/sample")
        self.assertEqual(ok_row["heading_count"], 1)

        to_row = ops._build_row(target, "rustscrapling_auto", 25.0, None, timed_out=True, markdown="", tier_attempts=[])
        self.assertEqual(to_row["verdict"], "timeout")


if __name__ == "__main__":
    unittest.main()
