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

import bench_axtree_tokens as axt  # noqa: E402
import eval_wcxb_fidelity as wcxb  # noqa: E402
import obscura_arena as oa  # noqa: E402
import research_arena as ra  # noqa: E402


class Loop4TargetsConfigTests(unittest.TestCase):
    def test_targets_toml_contains_all_required_categories_and_queries(self) -> None:
        targets, meta = oa.load_targets(oa.DEFAULT_TARGETS_PATH)
        self.assertEqual(meta["min_meaningful_chars"], 500)
        self.assertEqual(len(targets), 20)

        categories = {t.category for t in targets}
        expected_categories = {
            "academic_primary",
            "spa_hydration",
            "waf_protected",
            "jp_tech_news",
            "social_live",
        }
        self.assertEqual(categories, expected_categories)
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
    def test_cli14_backend_command_builder(self) -> None:
        target = oa.ArenaTarget(
            id="waf-01",
            category="waf_protected",
            label="CF",
            url="https://www.scrapingcourse.com/cloudflare-challenge",
        )
        cmd_http, _, err_http = oa.build_backend_command(
            binary="/bin/rscr",
            backend="http",
            target=target,
            timeout_s=25,
            chrome_path="/usr/bin/chrome",
            obscura_path="/usr/bin/obscura",
        )
        self.assertIsNone(err_http)
        self.assertEqual(
            cmd_http,
            [
                "/bin/rscr",
                "auto",
                target.url,
                "--tier",
                "http",
                "--direct",
                "--no-input",
                "--timeout",
                "25",
            ],
        )

        cmd_auto, env_auto, err_auto = oa.build_backend_command(
            binary="/bin/rscr",
            backend="auto",
            target=target,
            timeout_s=25,
            chrome_path="/usr/bin/chrome",
            obscura_path="/usr/bin/obscura",
        )
        self.assertIsNone(err_auto)
        self.assertEqual(
            cmd_auto,
            ["/bin/rscr", "auto", target.url, "--direct", "--no-input", "--timeout", "25"],
        )
        self.assertEqual(env_auto["RUSTSCRAPLING_CHROME_PATH"], "/usr/bin/chrome")
        self.assertEqual(env_auto["RUSTSCRAPLING_OBSCURA_PATH"], "/usr/bin/obscura")

        cmd_browser, _, err_browser = oa.build_backend_command(
            binary="/bin/rscr",
            backend="browser",
            target=target,
            timeout_s=25,
            chrome_path="/usr/bin/chrome",
            obscura_path=None,
        )
        self.assertIsNone(err_browser)
        self.assertEqual(
            cmd_browser,
            [
                "/bin/rscr",
                "auto",
                target.url,
                "--tier",
                "browser",
                "--direct",
                "--no-input",
                "--timeout",
                "25",
                "--chrome-path",
                "/usr/bin/chrome",
            ],
        )

        cmd_obscura, _, err_obscura = oa.build_backend_command(
            binary="/bin/rscr",
            backend="obscura",
            target=target,
            timeout_s=25,
            chrome_path=None,
            obscura_path="/usr/bin/obscura",
        )
        self.assertIsNone(err_obscura)
        self.assertEqual(
            cmd_obscura,
            [
                "/bin/rscr",
                "auto",
                target.url,
                "--tier",
                "browser",
                "--direct",
                "--no-input",
                "--timeout",
                "25",
                "--obscura-path",
                "/usr/bin/obscura",
            ],
        )

        # Missing browser/obscura returns None + error message
        cmd_missing, _, err_missing = oa.build_backend_command(
            binary="/bin/rscr",
            backend="browser",
            target=target,
            timeout_s=25,
            chrome_path=None,
            obscura_path=None,
        )
        self.assertIsNone(cmd_missing)
        self.assertIsNotNone(err_missing)

    def test_failure_taxonomy_classification(self) -> None:
        # Soft 404 on short HTTP 200 page
        soft_404_body = "404 Not Found - Page Not Found. Sorry, we couldn't find that page. " * 10
        res_soft = oa.evaluate_effective_yield(http_status=200, text=soft_404_body)
        self.assertFalse(res_soft["effective_yield"])
        self.assertTrue(res_soft["is_soft_404"])
        self.assertEqual(res_soft["failure_category"], "soft_404")

        # Long real article mentioning 404 is NOT flagged as soft_404
        long_article = (
            "Detailed HTTP status guide covering 404 Not Found semantics and caching behavior. " * 30
        )
        res_long = oa.evaluate_effective_yield(http_status=200, text=long_article)
        self.assertTrue(res_long["effective_yield"])
        self.assertFalse(res_long["is_soft_404"])
        self.assertIsNone(res_long["failure_category"])

        # All 6 taxonomy buckets map cleanly
        trials = [
            oa.TrialResult("t1", "waf_protected", "L1", "https://a.test", "http", True, 200, True, "Just a moment", 100, False, "bot_wall:Just a moment", 0.5, 20.0, "bot_wall"),
            oa.TrialResult("t2", "spa_hydration", "L2", "https://b.test", "http", True, 200, False, None, 200, False, "soft_404:page not found", 0.5, 20.0, "soft_404"),
            oa.TrialResult("t3", "spa_hydration", "L3", "https://c.test", "http", True, 200, False, None, 120, False, "short_content:120<500", 0.5, 20.0, "thin_content"),
            oa.TrialResult("t4", "waf_protected", "L4", "https://d.test", "http", True, None, False, None, 0, False, "timeout", 25.0, 20.0, "timeout"),
            oa.TrialResult("t5", "social_live", "L5", "https://e.test", "http", True, 403, False, None, 0, False, "http_403", 0.5, 20.0, "http_error"),
            oa.TrialResult("t6", "waf_protected", "L6", "https://f.test", "browser", False, None, False, None, 0, False, "backend_unavailable", 0.0, None, "unavailable"),
        ]
        tax = oa.count_failure_taxonomy(trials)
        self.assertEqual(
            tax,
            {
                "bot_wall": 1,
                "soft_404": 1,
                "thin_content": 1,
                "timeout": 1,
                "http_error": 1,
                "unavailable": 1,
            },
        )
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

        # Short challenge-bypass confirmation page respects target.min_text_chars
        short_cf_target = oa.ArenaTarget(
            id="waf-01",
            category="waf_protected",
            label="CF",
            url="https://www.scrapingcourse.com/cloudflare-challenge",
            min_text_chars=50,
            blocked_markers=("Just a moment",),
            pass_markers=("You bypassed the Cloudflare challenge",),
        )
        res_short_cf = oa.evaluate_effective_yield(
            http_status=200,
            text="Cloudflare Challenge\nYou bypassed the Cloudflare challenge! :D",
            target=short_cf_target,
        )
        self.assertTrue(res_short_cf["effective_yield"])
        self.assertIsNone(res_short_cf["failure_category"])

        # RustScrapling WAF error message is detected as bot_wall
        is_wall_err, marker_err = oa.detect_bot_wall("Source refused the request (WAF: cloudflare)")
        self.assertTrue(is_wall_err)
        self.assertEqual(marker_err, "(waf:")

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
            self.assertEqual(data_base["targets_count"], 20)
            self.assertEqual(
                set(data_base["per_category"].keys()),
                {"academic_primary", "spa_hydration", "waf_protected", "jp_tech_news", "social_live"},
            )
            self.assertEqual(
                set(data_base["per_category_graduation"].keys()),
                {"academic_primary", "spa_hydration", "waf_protected", "jp_tech_news", "social_live"},
            )
            self.assertEqual(
                set(data_base["failure_taxonomy"].keys()),
                set(oa.FAILURE_TAXONOMY),
            )
            self.assertIn("NOT_YET_GRADUATED", proc_base.stdout)
            md_text = base_md.read_text(encoding="utf-8")
            self.assertIn("## Backend Summary", md_text)
            self.assertIn("## Category Yield & Graduation Breakdown", md_text)
            self.assertIn("## Failure Taxonomy", md_text)

            grad_json = tmp_path / "grad.json"
            proc_grad = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--mock-scenario",
                    "graduated",
                    "--concurrency",
                    "4",
                    "--category",
                    "waf_protected",
                    "--json-out",
                    str(grad_json),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            data_grad = json.loads(grad_json.read_text(encoding="utf-8"))
            self.assertEqual(data_grad["graduation_verdict"]["verdict"], "GRADUATED_OVER_OBSCURA")
            self.assertEqual(data_grad["concurrency"], 4)
            self.assertEqual(data_grad["targets_count"], 4)
            self.assertEqual(list(data_grad["per_category"].keys()), ["waf_protected"])
            self.assertEqual(
                data_grad["per_category_graduation"]["waf_protected"]["verdict"],
                "GRADUATED_OVER_OBSCURA",
            )
            self.assertIn("GRADUATED_OVER_OBSCURA", proc_grad.stdout)

    def test_failure_diagnostics_collection_and_markdown_table(self) -> None:
        trials = [
            oa.TrialResult("ok-01", "academic_primary", "OK", "https://ok.test", "http", True, 200, False, None, 1200, True, None, 0.25, 22.0, None),
            oa.TrialResult("waf-02", "waf_protected", "WAF2", "https://w2.test", "auto", True, 200, True, "Just a moment", 80, False, "bot_wall:Just a moment", 3.456, 145.0, "bot_wall"),
            oa.TrialResult("waf-01", "waf_protected", "WAF1", "https://w1.test", "http", True, 403, True, "Access denied", 40, False, "http_403", 0.312, 24.0, "http_error"),
            oa.TrialResult("soc-01", "social_live", "SOC", "https://s1.test", "auto", True, None, False, None, 0, False, "timeout", 25.0, 110.0, "timeout"),
        ]
        rows = oa.collect_failure_diagnostics(trials, backends=["http", "auto", "browser"])
        self.assertEqual(len(rows), 3)
        # Ordered by backend order (http before auto), then target_id
        self.assertEqual(
            [(r["backend"], r["target_id"]) for r in rows],
            [("http", "waf-01"), ("auto", "soc-01"), ("auto", "waf-02")],
        )
        self.assertEqual(rows[0]["failure_bucket"], "http_error")
        self.assertEqual(rows[0]["http_status_reason"], "403 / http_403")
        self.assertEqual(rows[0]["elapsed_ms"], 312)
        self.assertEqual(rows[1]["http_status_reason"], "- / timeout")
        self.assertEqual(rows[1]["elapsed_ms"], 25000)
        self.assertEqual(rows[2]["http_status_reason"], "200 / bot_wall:Just a moment")
        self.assertEqual(rows[2]["elapsed_ms"], 3456)

        report = oa.summarize_arena(
            trials,
            backends=["http", "auto", "browser"],
            mode="offline-mock:test",
            obscura_deprecated=True,
        )
        md = oa.render_markdown_scorecard(report)
        self.assertIn("## Failure Diagnostics", md)
        self.assertIn(
            "| Target ID | Category | Backend | Failure Bucket | HTTP Status / Reason | Elapsed (ms) |",
            md,
        )
        self.assertIn("| `waf-02` | `waf_protected` | `auto` | `bot_wall` | `200 / bot_wall:Just a moment` | 3,456 |", md)
        self.assertIn("| `soc-01` | `social_live` | `auto` | `timeout` | `- / timeout` | 25,000 |", md)

        # Zero-failure report renders clean empty state
        ok_report = oa.summarize_arena(
            [trials[0]],
            backends=["http"],
            mode="offline-mock:test",
            obscura_deprecated=True,
        )
        ok_md = oa.render_markdown_scorecard(ok_report)
        self.assertIn("## Failure Diagnostics", ok_md)
        self.assertIn("_No failing targets._", ok_md)

    def test_without_obscura_deprecation_mode(self) -> None:
        # Unit-level verdict check
        v_dep = oa.compute_graduation_verdict(
            {"browser": {"available_trials": 20, "effective_yield_rate": 0.95}},
            obscura_deprecated=True,
        )
        self.assertEqual(v_dep["verdict"], "OBSCURA_DEPRECATED")
        self.assertTrue(v_dep["obscura_deprecated"])
        self.assertEqual(v_dep["failed_gates"], [])

        v_empty = oa.compute_graduation_verdict(
            {"browser": {"available_trials": 0}},
            obscura_deprecated=True,
        )
        self.assertEqual(v_empty["verdict"], "INSUFFICIENT_DATA")

        # End-to-end CLI check with --without-obscura
        script = BENCH_DIR / "obscura_arena.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_json = tmp_path / "no_obscura.json"
            out_md = tmp_path / "no_obscura.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--without-obscura",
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
            self.assertTrue(data["obscura_deprecated"])
            self.assertEqual(data["backends"], ["http", "auto", "browser"])
            self.assertNotIn("obscura", data["per_backend"])
            self.assertTrue(all(t["backend"] != "obscura" for t in data["trials"]))
            self.assertEqual(data["targets_count"], 20)
            self.assertEqual(data["graduation_verdict"]["verdict"], "OBSCURA_DEPRECATED")
            self.assertGreater(len(data["failure_diagnostics"]), 0)
            auto_diags = [d for d in data["failure_diagnostics"] if d["backend"] == "auto"]
            self.assertGreater(len(auto_diags), 0)

            md_text = out_md.read_text(encoding="utf-8")
            self.assertIn("OBSCURA_DEPRECATED", proc.stdout)
            self.assertIn("## Failure Diagnostics", md_text)
            self.assertIn("`waf-01`", md_text)
            self.assertNotIn("`browser` vs `obscura`", md_text)

            # Filtering out the only requested backend returns exit code 2
            proc_empty = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--backends",
                    "obscura",
                    "--without-obscura",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_empty.returncode, 2)


class ResearchArenaTests(unittest.TestCase):
    def test_cli14_research_command_builders(self) -> None:
        spec = ra.ResearchQuerySpec(
            id="rq-test",
            language="en",
            style="grove-insight",
            label="Test",
            query="RFC 9114 HTTP/3",
            categories="general,it",
            max_urls=6,
            timeout_s=20,
        )
        cmd_res = ra.build_research_command(
            spec,
            binary="/bin/rscr",
            timeout_s=20,
            rustxng_url="http://127.0.0.1:19104",
            rustxng_available=True,
        )
        self.assertEqual(cmd_res[:3], ["/bin/rscr", "research", "RFC 9114 HTTP/3"])
        self.assertIn("--provider-url", cmd_res)
        self.assertIn("--categories", cmd_res)

        cmd_seed_auto = ra.build_seed_auto_command(
            binary="/bin/rscr",
            url="https://example.com",
            timeout_s=20,
        )
        self.assertEqual(
            cmd_seed_auto,
            ["/bin/rscr", "auto", "https://example.com", "--direct", "--no-input", "--timeout", "20"],
        )
        cmd_seed_http = ra.build_seed_auto_command(
            binary="/bin/rscr",
            url="https://example.com",
            timeout_s=20,
            tier="http",
        )
        self.assertEqual(
            cmd_seed_http,
            [
                "/bin/rscr",
                "auto",
                "https://example.com",
                "--tier",
                "http",
                "--direct",
                "--no-input",
                "--timeout",
                "20",
            ],
        )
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
            self.assertEqual(set(data["failure_taxonomy"].keys()), set(oa.FAILURE_TAXONOMY))
            self.assertEqual(data["failure_taxonomy"]["bot_wall"], 1)
            self.assertIn("Exa / Firecrawl Parity Scorecard", proc.stdout)
            md_text = out_md.read_text(encoding="utf-8")
            self.assertIn("## Failure Taxonomy", md_text)
            self.assertIn("rq-01", md_text)
            self.assertIn("rq-03", md_text)

            # Test --category and --concurrency on research_arena.py
            cat_json = tmp_path / "research_ja.json"
            subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--category",
                    "ja",
                    "--concurrency",
                    "2",
                    "--json-out",
                    str(cat_json),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            cat_data = json.loads(cat_json.read_text(encoding="utf-8"))
            self.assertEqual(cat_data["aggregate"]["queries_count"], 1)
            self.assertEqual(cat_data["tasks"][0]["query_id"], "rq-01")
            self.assertEqual(cat_data["concurrency"], 2)


class LightpandaArenaSlotTests(unittest.TestCase):
    def test_lightpanda_backend_command_builder_and_unavailable_fallback(self) -> None:
        target = oa.ArenaTarget(
            id="spa-01",
            category="spa_hydration",
            label="Next.js Docs",
            url="https://nextjs.org/docs",
        )
        cmd_missing, _, err_missing = oa.build_backend_command(
            binary="/bin/rscr",
            backend="lightpanda",
            target=target,
            timeout_s=20,
            chrome_path=None,
            obscura_path=None,
            lightpanda_path=None,
        )
        self.assertIsNone(cmd_missing)
        self.assertIn("Lightpanda", err_missing or "")

        cmd_lp, env_lp, err_lp = oa.build_backend_command(
            binary="/bin/rscr",
            backend="lightpanda",
            target=target,
            timeout_s=20,
            chrome_path=None,
            obscura_path=None,
            lightpanda_path="/usr/local/bin/lightpanda",
        )
        self.assertIsNone(err_lp)
        self.assertEqual(env_lp["RUSTSCRAPLING_LIGHTPANDA_PATH"], "/usr/local/bin/lightpanda")
        self.assertEqual(
            cmd_lp,
            [
                "/bin/rscr",
                "auto",
                target.url,
                "--tier",
                "browser",
                "--direct",
                "--no-input",
                "--timeout",
                "20",
                "--lightpanda-path",
                "/usr/local/bin/lightpanda",
            ],
        )

        # Unavailable mock trial degrades cleanly into failure_category="unavailable"
        unavail = oa.run_mock_trial(
            backend="lightpanda",
            target=target,
            scenario="baseline",
            min_meaningful_chars=500,
            lightpanda_available=False,
        )
        self.assertFalse(unavail.available)
        self.assertFalse(unavail.effective_yield)
        self.assertEqual(unavail.failure_category, "unavailable")

        # Available mock trial yields cleanly on non-WAF targets with low RSS
        avail = oa.run_mock_trial(
            backend="lightpanda",
            target=target,
            scenario="baseline",
            min_meaningful_chars=500,
            lightpanda_available=True,
        )
        self.assertTrue(avail.available)
        self.assertTrue(avail.effective_yield)
        self.assertIsNotNone(avail.peak_rss_mib)
        self.assertLess(avail.peak_rss_mib or 999.0, 100.0)

    def test_cli_with_lightpanda_and_without_obscura(self) -> None:
        script = BENCH_DIR / "obscura_arena.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_json = tmp_path / "lp_unavail.json"
            out_md = tmp_path / "lp_unavail.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--offline-mock",
                    "--without-obscura",
                    "--with-lightpanda",
                    "--category",
                    "spa_hydration",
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
            self.assertEqual(data["backends"], ["http", "auto", "browser", "lightpanda"])
            self.assertTrue(data["obscura_deprecated"])
            self.assertEqual(data["graduation_verdict"]["verdict"], "OBSCURA_DEPRECATED")
            self.assertIn("lightpanda", data["per_backend"])
            self.assertIn("`lightpanda`", proc.stdout)
            self.assertIn("`lightpanda`", out_md.read_text(encoding="utf-8"))


class WcxbFidelityHarnessTests(unittest.TestCase):
    def test_all_seven_wcxb_types_and_structural_fidelity(self) -> None:
        fixtures = wcxb.build_wcxb_fixtures()
        self.assertEqual(len(fixtures), 7)
        self.assertEqual({f.page_type for f in fixtures}, set(wcxb.WCXB_PAGE_TYPES))

        scores = [wcxb.evaluate_fixture(fx, binary=None) for fx in fixtures]
        report = wcxb.summarize_scores(scores, mode="offline-mock")
        self.assertEqual(report["schema"], wcxb.SCHEMA_VERSION)
        self.assertEqual(len(report["page_types_covered"]), 7)
        self.assertEqual(report["summary"]["total_noise_leaks"], 0)
        self.assertGreaterEqual(report["summary"]["mean_recall"], 0.85)
        self.assertGreater(report["summary"]["mean_query_token_reduction_ratio"], 0.10)
        self.assertGreaterEqual(report["summary"]["mean_query_recall"], 0.95)

        struct = report["structural_fidelity"]
        self.assertGreaterEqual(struct["table_colspan_rowspan"], 0.90)
        self.assertGreaterEqual(struct["code_pre_indentation"], 0.90)
        self.assertGreaterEqual(struct["math_latex_mathml"], 0.90)

    def test_cli_offline_mock_json_and_markdown(self) -> None:
        script = BENCH_DIR / "eval_wcxb_fidelity.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_json = tmp_path / "wcxb.json"
            out_md = tmp_path / "wcxb.md"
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
            self.assertEqual(data["cases_count"], 7)
            self.assertEqual(set(data["page_types_covered"]), set(wcxb.WCXB_PAGE_TYPES))
            md = out_md.read_text(encoding="utf-8")
            self.assertIn("WCXB 7-Type", proc.stdout)
            self.assertIn("## Structural Fidelity (Table / Code / Math)", md)


class AxTreeTokensBenchTests(unittest.TestCase):
    def test_token_efficiency_hierarchy_and_diff_savings(self) -> None:
        cases = axt.build_axtree_cases()
        self.assertGreaterEqual(len(cases), 5)
        results = [axt.evaluate_case(c) for c in cases]
        for r in results:
            self.assertGreater(r.raw_html_tokens, r.markdown_tokens)
            self.assertGreater(r.full_axtree_tokens, r.scoped_axtree_tokens)
            self.assertGreater(r.scoped_axtree_tokens, r.scoped_diff_axtree_tokens)
            self.assertGreater(r.scoped_diff_vs_full_axtree_savings_pct, 80.0)

        report = axt.summarize_results(results)
        self.assertEqual(report["schema"], axt.SCHEMA_VERSION)
        self.assertGreater(report["aggregate_savings_pct"]["scoped_diff_axtree_vs_full_axtree"], 85.0)

    def test_cli_outputs_json_and_markdown(self) -> None:
        script = BENCH_DIR / "bench_axtree_tokens.py"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_json = tmp_path / "axtree.json"
            out_md = tmp_path / "axtree.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(script),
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
            self.assertEqual(data["cases_count"], 5)
            self.assertIn("AXTree Token-Efficiency Benchmark", proc.stdout)
            md = out_md.read_text(encoding="utf-8")
            self.assertIn("## Per-Scenario Token Breakdown", md)


if __name__ == "__main__":
    unittest.main()
