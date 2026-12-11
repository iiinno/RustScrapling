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
        self.assertGreater(q["est_tokens"], 0)
        self.assertEqual(q["payload_bytes"], len(md.strip().encode("utf-8")))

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
        self.assertEqual(rs["median_est_tokens"], 500)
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

    def test_title_expected_found_flags_header_stripped_empty(self) -> None:
        target = ops.ResearchTarget(
            id="R08",
            category="jp_tech",
            label="GIGAZINE Top",
            url="https://gigazine.net/",
            expected_text="GIGAZINE",
            min_text_chars=50,
        )
        body = "記事本文のダミーテキスト。" * 10
        row = ops._build_row(
            target,
            "rustscrapling_auto",
            0.13,
            {"status": 200, "final_url": "https://gigazine.net/", "text": body, "title": "GIGAZINE", "tier": "http"},
            timed_out=False,
            markdown=f"## 記事\n\n{body}",
            tier_attempts=[],
        )
        self.assertEqual(row["verdict"], "empty")
        self.assertTrue(row["title_expected_found"])
        md = ops.render_markdown([row])
        self.assertIn("`<header>` 除去により `expected_text` は title のみに存在", md)

    def test_compare_jsonl_renders_deltas_and_transitions(self) -> None:
        script = BENCH_DIR / "compare_research_ops.py"
        base = [
            {
                "id": "R11",
                "category": "bot",
                "label": "ScrapingCourse CF Challenge",
                "url": "https://www.scrapingcourse.com/cloudflare-challenge",
                "tool": "rustscrapling_auto",
                "verdict": "timeout",
                "error_route": False,
                "elapsed_s": 22.61,
                "text_chars": 0,
                "heading_count": 0,
                "noise_flags": [],
            },
            {
                "id": "R12",
                "category": "bot",
                "label": "nowsecure.nl",
                "url": "https://nowsecure.nl/",
                "tool": "rustscrapling_auto",
                "verdict": "ok",
                "error_route": False,
                "elapsed_s": 12.21,
                "text_chars": 43,
                "heading_count": 4,
                "noise_flags": [],
            },
        ]
        cand = [
            {
                "id": "R11",
                "category": "bot",
                "label": "ScrapingCourse CF Challenge",
                "url": "https://www.scrapingcourse.com/cloudflare-challenge",
                "tool": "rustscrapling_auto",
                "verdict": "ok",
                "error_route": False,
                "elapsed_s": 6.17,
                "text_chars": 120,
                "est_tokens": 30,
                "heading_count": 1,
                "noise_flags": [],
            },
            {
                "id": "R12",
                "category": "bot",
                "label": "nowsecure.nl",
                "url": "https://nowsecure.nl/",
                "tool": "rustscrapling_auto",
                "verdict": "ok",
                "error_route": False,
                "elapsed_s": 6.27,
                "text_chars": 43,
                "est_tokens": 11,
                "heading_count": 4,
                "noise_flags": [],
            },
        ]
        with tempfile.TemporaryDirectory() as tmp:
            bpath = Path(tmp) / "v012.jsonl"
            cpath = Path(tmp) / "v013.jsonl"
            bpath.write_text("\n".join(json.dumps(r) for r in base) + "\n", encoding="utf-8")
            cpath.write_text("\n".join(json.dumps(r) for r in cand) + "\n", encoding="utf-8")
            proc = subprocess.run(
                [sys.executable, str(script), "--compare-jsonl", str(bpath), str(cpath)],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("1/2 | 2/2", proc.stdout)
            self.assertIn("`timeout` (22.61s) → `ok` (6.17s)", proc.stdout)
            self.assertIn("12.21s", proc.stdout)

    def test_cli_with_ai_native_dry_run_and_meta_schema(self) -> None:
        script = BENCH_DIR / "compare_research_ops.py"
        dry = subprocess.run(
            [sys.executable, str(script), "--ids", "R01", "--with-ai-native", "--dry-run"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("Tools (5):", dry.stdout)
        self.assertIn("rustscrapling_auto_md", dry.stdout)
        self.assertIn("rustscrapling_outline", dry.stdout)

        meta = ops.build_metadata(
            tools=list(ops.ALL_TOOLS),
            targets=list(ops.DEFAULT_TARGETS[:2]),
            iterations=1,
            timeout_s=28.0,
            delay_s=0.5,
            git_sha="85c946d",
            measured_at="2026-12-09T00:00:00Z",
        )
        self.assertEqual(meta["schema"], ops.SCHEMA_META)
        self.assertTrue(meta["research_stack_untouched"])
        self.assertEqual(meta["targets_count"], 2)

    def test_render_only_is_backward_compatible_with_20261207_jsonl(self) -> None:
        legacy = BENCH_DIR / "results" / "public" / "research-ops-20261207.jsonl"
        self.assertTrue(legacy.is_file())
        rows = ops._load_jsonl(legacy)
        md = ops.render_markdown(rows, git_sha="5b885f5", measured_at="2026-12-07T15:17:20Z")
        self.assertIn("`rustscrapling_auto` | 10/12 (83.3%) | 0 | 0.61 / 2.84 | 3,516 |", md)
        self.assertIn("`scrapling_fetcher` | 11/12 (91.7%) | 0 | 0.61 / 1.67 | 4,764 |", md)
        self.assertIn("`scrapling_stealthy` | 8/12 (66.7%) | 0 | 7.92 / 12.71 | 8,976 |", md)

    def test_outline_preserves_expected_text_on_http_403_doc_page(self) -> None:
        target = ops.ResearchTarget(
            id="R03",
            category="docs",
            label="MDN HTTP 403",
            url="https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Status/403",
            expected_text="Forbidden",
            min_text_chars=400,
        )
        outline = "- [1] 403 Forbidden (H1, id=403-forbidden, ~621 tok)\n  - [2] Status (H2, id=status, ~10 tok)\n"
        outline_target = ops.ResearchTarget(
            id=target.id,
            category=target.category,
            label=target.label,
            url=target.url,
            expected_text=target.expected_text,
            min_text_chars=10,
            allowed_status=target.allowed_status,
        )
        row = ops._build_row(
            outline_target,
            "rustscrapling_outline",
            0.12,
            {"status": 200, "final_url": target.url, "text": outline, "tier": "auto-outline"},
            timed_out=False,
            markdown=outline,
            tier_attempts=[],
        )
        self.assertEqual(row["verdict"], "ok")


if __name__ == "__main__":
    unittest.main()
