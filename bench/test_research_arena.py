"""Deterministic unit tests for Loop 4 (L4-01) Research & Obscura Arena harnesses."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import obscura_arena as oa  # noqa: E402
import research_arena as ra  # noqa: E402


class Loop4TargetsConfigTests(unittest.TestCase):
    def test_targets_toml_contains_all_required_categories_and_queries(self) -> None:
        targets, meta = oa.load_targets(oa.DEFAULT_TARGETS_PATH)
        self.assertEqual(meta["min_meaningful_chars"], 500)
        self.assertGreaterEqual(len(targets), 15)

        categories = {t.category for t in targets}
        expected_categories = {
            "academic_primary",
            "spa_hydration",
            "waf_protected",
            "jp_tech_news",
            "social_live",
        }
        self.assertTrue(expected_categories.issubset(categories))
        for t in targets:
            self.assertTrue(t.url.startswith("https://"), f"expected https URL: {t.url}")

        queries = ra.load_research_queries(oa.DEFAULT_TARGETS_PATH)
        self.assertEqual(len(queries), 3)
        langs = {q.language for q in queries}
        self.assertIn("ja", langs)
        self.assertIn("en", langs)
        for q in queries:
            self.assertTrue(q.query.strip())
            self.assertGreaterEqual(len(q.seed_urls), 3)


class ObscuraArenaTests(unittest.TestCase):
    def test_effective_yield_gates(self) -> None:
        good_body = "Rust async runtime primary specification. " * 20  # > 500 chars
        res_ok = oa.evaluate_effective_yield(http_status=200, text=good_body)
        self.assertTrue(res_ok["effective_yield"])
        self.assertFalse(res_ok["is_bot_wall"])
        self.assertIsNone(res_ok["failure_reason"])

        # Non-200 rejected even with long body
        res_403 = oa.evaluate_effective_yield(http_status=403, text=good_body)
        self.assertFalse(res_403["effective_yield"])
        self.assertEqual(res_403["failure_reason"], "http_403")

        # 200 OK with bot-wall interstitial rejected
        wall_body = "Just a moment... Verify you are human. " * 30
        res_wall = oa.evaluate_effective_yield(http_status=200, text=wall_body)
        self.assertFalse(res_wall["effective_yield"])
        self.assertTrue(res_wall["is_bot_wall"])
        self.assertTrue((res_wall["failure_reason"] or "").startswith("bot_wall:"))

        # 200 OK with < 500 chars rejected
        res_short = oa.evaluate_effective_yield(http_status=200, text="Short text only.")
        self.assertFalse(res_short["effective_yield"])
        self.assertTrue((res_short["failure_reason"] or "").startswith("short_content:"))

        # Pass marker overrides blocked marker when target passed challenge
        target = oa.ArenaTarget(
            id="waf-test",
            category="waf_protected",
            label="CF",
            url="https://example.test",
            blocked_markers=("Just a moment",),
            pass_markers=("You bypassed the Cloudflare challenge",),
        )
        passed_body = "You bypassed the Cloudflare challenge. " * 20
        res_pass = oa.evaluate_effective_yield(http_status=200, text=passed_body, target=target)
        self.assertTrue(res_pass["effective_yield"])
        self.assertFalse(res_pass["is_bot_wall"])

    def test_graduation_verdict_logic(self) -> None:
        # Tie on yield + strictly faster P95 + strictly lower Peak RSS => GRADUATED_OVER_OBSCURA
        per_backend_grad = {
            "browser": {
                "available_trials": 10,
                "effective_yield_rate": 0.90,
                "p95_s": 1.8,
                "peak_rss_mib": 140.0,
            },
            "obscura": {
                "available_trials": 10,
                "effective_yield_rate": 0.90,
                "p95_s": 2.4,
                "peak_rss_mib": 210.0,
            },
        }
        v_grad = oa.compute_graduation_verdict(per_backend_grad)
        self.assertEqual(v_grad["verdict"], "GRADUATED_OVER_OBSCURA")
        self.assertEqual(v_grad["failed_gates"], [])
        self.assertEqual(v_grad["deltas"]["yield_delta_pp"], 0.0)
        self.assertLess(v_grad["deltas"]["p95_delta_s"], 0.0)
        self.assertLess(v_grad["deltas"]["peak_rss_delta_mib"], 0.0)

        # Lower yield => NOT_YET_GRADUATED
        per_backend_low_yield = {
            "browser": {
                "available_trials": 10,
                "effective_yield_rate": 0.80,
                "p95_s": 1.5,
                "peak_rss_mib": 130.0,
            },
            "obscura": {
                "available_trials": 10,
                "effective_yield_rate": 0.90,
                "p95_s": 2.4,
                "peak_rss_mib": 210.0,
            },
        }
        v_low = oa.compute_graduation_verdict(per_backend_low_yield)
        self.assertEqual(v_low["verdict"], "NOT_YET_GRADUATED")
        self.assertIn("yield_below_obscura", v_low["failed_gates"])

        # Slower P95 & heavier RSS => NOT_YET_GRADUATED
        per_backend_heavy = {
            "browser": {
                "available_trials": 10,
                "effective_yield_rate": 0.95,
                "p95_s": 2.5,
                "peak_rss_mib": 220.0,
            },
            "obscura": {
                "available_trials": 10,
                "effective_yield_rate": 0.90,
                "p95_s": 2.4,
                "peak_rss_mib": 210.0,
            },
        }
        v_heavy = oa.compute_graduation_verdict(per_backend_heavy)
        self.assertEqual(v_heavy["verdict"], "NOT_YET_GRADUATED")
        self.assertEqual(
            set(v_heavy["failed_gates"]),
            {"p95_latency_not_faster", "peak_rss_not_lower"},
        )

        # Missing backend trials => INSUFFICIENT_DATA
        v_insuff = oa.compute_graduation_verdict(
            {"browser": {"available_trials": 0}, "obscura": {"available_trials": 10}}
        )
        self.assertEqual(v_insuff["verdict"], "INSUFFICIENT_DATA")

    def test_cli_offline_mock_baseline_and_graduated(self) -> None:
        script = BENCH_DIR / "obscura_arena.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            base_json = tmp_path / "base.json"
            base_md = tmp_path / "base.md"
            proc_base = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--mock-scenario",
                    "baseline",
                    "--json-out",
                    str(base_json),
                    "--md-out",
                    str(base_md),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            data_base = json.loads(base_json.read_text(encoding="utf-8"))
            self.assertEqual(data_base["graduation_verdict"]["verdict"], "NOT_YET_GRADUATED")
            self.assertIn("NOT_YET_GRADUATED", proc_base.stdout)
            self.assertIn("## Backend Summary", base_md.read_text(encoding="utf-8"))

            grad_json = tmp_path / "grad.json"
            proc_grad = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--mock-scenario",
                    "graduated",
                    "--json-out",
                    str(grad_json),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            data_grad = json.loads(grad_json.read_text(encoding="utf-8"))
            self.assertEqual(data_grad["graduation_verdict"]["verdict"], "GRADUATED_OVER_OBSCURA")
            self.assertIn("GRADUATED_OVER_OBSCURA", proc_grad.stdout)


class ResearchArenaTests(unittest.TestCase):
    def test_primary_domain_and_density_scoring(self) -> None:
        self.assertEqual(ra.normalize_domain("https://www.arxiv.org/abs/1706.03762"), "arxiv.org")
        self.assertTrue(ra.is_primary_source_domain("arxiv.org"))
        self.assertTrue(ra.is_primary_source_domain("datatracker.ietf.org"))
        self.assertTrue(ra.is_primary_source_domain("docs.custom.dev"))
        self.assertFalse(ra.is_primary_source_domain("random-aggregator-blog.com"))

        dense_md = (
            "# HTTP/3 Specification\n\n"
            "RFC 9114 defines HTTP/3 over QUIC (RFC 9000) with 35% lower overhead at 12ms RTT.\n"
            "See [IETF](https://datatracker.ietf.org/doc/html/rfc9114) and arXiv:2303.08774.\n"
        )
        dup_md = "Repeated boilerplate line for testing.\n" * 20
        self.assertGreater(ra.count_citations(dense_md), 2)
        self.assertGreater(
            ra.compute_info_density_per_1k_tokens(dense_md, dense_md),
            ra.compute_info_density_per_1k_tokens(dup_md, dup_md),
        )

    def test_parse_jsonl_and_score_task(self) -> None:
        spec = ra.ResearchQuerySpec(
            id="rq-test",
            language="en",
            style="grove-insight",
            label="Test Query",
            query="RFC 9114 HTTP/3",
            min_primary_sources=2,
            expected_primary_domains=("datatracker.ietf.org", "github.com"),
        )
        body_a = "# RFC 9114\n\nHTTP/3 QUIC transport spec with [RFC 9000](https://datatracker.ietf.org/doc/html/rfc9000) achieving 15ms RTT. " * 8
        body_b = "# quiche\n\nCloudflare QUIC implementation referencing RFC 9114 and [IETF](https://datatracker.ietf.org/doc/html/rfc9114) at 98.5% pass. " * 8
        jsonl = "\n".join(
            [
                json.dumps({"source_url": "https://datatracker.ietf.org/doc/html/rfc9114", "status": 200, "text": body_a[:300]}),
                json.dumps({"source_url": "https://datatracker.ietf.org/doc/html/rfc9114", "status": 200, "text": body_a[300:]}),
                json.dumps({"url": "https://github.com/cloudflare/quiche", "status": 200, "markdown": body_b}),
                json.dumps({"url": "https://blocked.example/post", "status": 200, "text": "Just a moment... Verify you are human"}),
            ]
        )
        records = ra.parse_research_jsonl(
            jsonl,
            expected_primary_domains=spec.expected_primary_domains,
            min_meaningful_chars=500,
        )
        self.assertEqual(len(records), 3)
        res = ra.score_research_task(spec, records, execution_route="test", e2e_latency_s=3.5)
        self.assertEqual(res.effective_primary_sources, 2)
        self.assertEqual(res.unique_primary_domains, 2)
        self.assertAlmostEqual(res.effective_primary_yield_rate, 2 / 3, places=3)
        self.assertTrue(res.meets_primary_target)
        self.assertGreater(res.citation_density_per_1k_chars, 0.0)
        self.assertGreater(res.info_density_per_1k_tokens, 0.0)

    def test_cli_offline_mock_produces_json_and_markdown(self) -> None:
        script = BENCH_DIR / "research_arena.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_json = tmp_path / "research.json"
            out_md = tmp_path / "research.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--json-out",
                    str(out_json),
                    "--md-out",
                    str(out_md),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            data = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(data["aggregate"]["queries_count"], 3)
            self.assertEqual(data["aggregate"]["queries_meeting_primary_target"], 3)
            self.assertGreater(data["aggregate"]["mean_effective_primary_yield_rate"], 0.7)
            self.assertIn("Exa / Firecrawl Parity Scorecard", proc.stdout)
            self.assertIn("rq-01", out_md.read_text(encoding="utf-8"))
            self.assertIn("rq-03", out_md.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
