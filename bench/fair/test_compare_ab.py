"""Deterministic unit tests for bench/fair/compare_ab.py and run.py A/B daemon config."""
from __future__ import annotations

import importlib
import json
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

FAIR_DIR = Path(__file__).resolve().parent
if str(FAIR_DIR) not in sys.path:
    sys.path.insert(0, str(FAIR_DIR))

import compare_ab  # noqa: E402


def _row(
    tool: str,
    category: str,
    verdict: str,
    elapsed_s: float,
    *,
    peak_rss_mb: float = 120.0,
    cpu_s: float = 0.25,
    error_route: bool = False,
    unverified: bool = False,
) -> dict:
    return {
        "tool": tool,
        "category": category,
        "verdict": verdict,
        "elapsed_s": elapsed_s,
        "peak_rss_mb": peak_rss_mb,
        "cpu_s": cpu_s,
        "error_route": error_route,
        "expected_text_unverified": unverified,
    }


def _write_jsonl(directory: Path, name: str, rows: list[dict]) -> Path:
    path = directory / name
    with path.open("w", encoding="utf-8") as fh:
        for row in rows:
            fh.write(json.dumps(row) + "\n")
    return path


class CompareABTests(unittest.TestCase):
    def test_gate_pass_and_markdown_deltas(self) -> None:
        base_rows = [
            _row("rustscrapling_warm_nohedge", "A", "ok", 0.50, peak_rss_mb=100.0, cpu_s=0.20),
            _row("rustscrapling_warm_nohedge", "B", "ok", 1.00, peak_rss_mb=120.0, cpu_s=0.30),
            _row("rustscrapling_warm_nohedge", "C", "block", 4.50, peak_rss_mb=140.0, cpu_s=0.40),
            _row("rustscrapling_warm_nohedge", "D", "ok", 4.00, peak_rss_mb=160.0, cpu_s=0.50),
            # Route error excluded from denominator
            _row("rustscrapling_warm_nohedge", "D", "error", 0.10, error_route=True),
        ]
        cand_rows = [
            _row("rustscrapling_warm", "A", "ok", 0.40, peak_rss_mb=110.0, cpu_s=0.25),
            _row("rustscrapling_warm", "B", "ok", 0.80, peak_rss_mb=130.0, cpu_s=0.35),
            _row("rustscrapling_warm", "C", "ok", 2.50, peak_rss_mb=150.0, cpu_s=0.45),
            _row("rustscrapling_warm", "D", "ok", 2.80, peak_rss_mb=170.0, cpu_s=0.55),
        ]
        report = compare_ab.compare_rows(base_rows + cand_rows, p90_target=3.0)
        self.assertEqual(report["gate"]["verdict"], "PASS")
        self.assertTrue(report["gate"]["passed"])
        self.assertEqual(report["baseline"]["ok"], 3)
        self.assertEqual(report["baseline"]["n"], 4)
        self.assertEqual(report["baseline"]["route_errors"], 1)
        self.assertEqual(report["candidate"]["ok"], 4)
        self.assertEqual(report["candidate"]["n"], 4)
        self.assertAlmostEqual(report["baseline"]["ok_p50_s"], 1.00)
        self.assertAlmostEqual(report["baseline"]["ok_p90_s"], 4.00)
        self.assertAlmostEqual(report["candidate"]["ok_p50_s"], 1.65)
        self.assertAlmostEqual(report["candidate"]["ok_p90_s"], 2.80)
        self.assertAlmostEqual(report["delta"]["ok_p90_delta_s"], -1.20)
        self.assertAlmostEqual(report["delta"]["ok_p90_delta_pct"], -30.0)
        self.assertEqual(report["categories"]["C"]["baseline"]["ok"], 0)
        self.assertEqual(report["categories"]["C"]["candidate"]["ok"], 1)

        md = compare_ab.render_markdown(report)
        self.assertIn("**Issue #93 Gate: PASS**", md)
        self.assertIn("`rustscrapling_warm_nohedge` (baseline)", md)
        self.assertIn("`rustscrapling_warm` (candidate)", md)
        self.assertIn("-1.20s (-30.0%)", md)
        self.assertIn("Route errors excluded: baseline=1, candidate=0.", md)

    def test_gate_fail_when_p90_exceeds_target(self) -> None:
        rows = [
            _row("rustscrapling_warm_nohedge", "A", "ok", 1.00),
            _row("rustscrapling_warm_nohedge", "B", "ok", 3.50),
            _row("rustscrapling_warm", "A", "ok", 0.90),
            _row("rustscrapling_warm", "B", "ok", 3.10),
        ]
        report = compare_ab.compare_rows(rows, p90_target=3.0)
        self.assertEqual(report["gate"]["verdict"], "FAIL")
        self.assertFalse(report["gate"]["passed"])
        self.assertTrue(report["gate"]["ok_non_regression"])
        self.assertFalse(report["gate"]["p90_meets_target"])
        self.assertTrue(
            any("exceeds target" in r for r in report["gate"]["reasons"]),
            report["gate"]["reasons"],
        )
        self.assertIn("**Issue #93 Gate: FAIL**", compare_ab.render_markdown(report))

    def test_gate_fail_on_success_regression(self) -> None:
        rows = [
            _row("rustscrapling_warm_nohedge", "A", "ok", 1.00),
            _row("rustscrapling_warm_nohedge", "B", "ok", 2.00),
            _row("rustscrapling_warm", "A", "ok", 0.50),
            _row("rustscrapling_warm", "B", "timeout", 30.00),
        ]
        report = compare_ab.compare_rows(rows, p90_target=3.0)
        self.assertEqual(report["gate"]["verdict"], "FAIL")
        self.assertFalse(report["gate"]["passed"])
        self.assertFalse(report["gate"]["ok_non_regression"])
        self.assertTrue(report["gate"]["p90_meets_target"])
        self.assertTrue(
            any("regressed" in r for r in report["gate"]["reasons"]),
            report["gate"]["reasons"],
        )

    def test_empty_and_exclude_unverified_handling(self) -> None:
        empty_report = compare_ab.compare_rows([])
        self.assertEqual(empty_report["gate"]["verdict"], "FAIL")
        self.assertEqual(len(empty_report["gate"]["reasons"]), 2)
        md_empty = compare_ab.render_markdown(empty_report)
        self.assertIn("**Issue #93 Gate: FAIL**", md_empty)
        self.assertIn("0/0", md_empty)

        rows = [
            _row("rustscrapling_warm_nohedge", "A", "ok", 1.00),
            _row("rustscrapling_warm", "A", "ok", 1.00),
            # Unverified slow candidate row would fail p90 unless excluded
            _row("rustscrapling_warm_nohedge", "D", "ok", 5.00, unverified=True),
            _row("rustscrapling_warm", "D", "ok", 4.50, unverified=True),
        ]
        incl = compare_ab.compare_rows(rows, p90_target=3.0, exclude_unverified=False)
        self.assertEqual(incl["gate"]["verdict"], "FAIL")
        self.assertEqual(incl["unverified_rows"], 2)
        self.assertEqual(incl["excluded_unverified_rows"], 0)

        excl = compare_ab.compare_rows(rows, p90_target=3.0, exclude_unverified=True)
        self.assertEqual(excl["gate"]["verdict"], "PASS")
        self.assertEqual(excl["excluded_unverified_rows"], 2)
        self.assertEqual(excl["candidate"]["n"], 1)

    def test_cli_markdown_and_json_multiple_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            p1 = _write_jsonl(
                tmp_dir,
                "part1.jsonl",
                [
                    _row("base_tool", "A", "ok", 1.2, peak_rss_mb=100.0, cpu_s=0.3),
                    _row("cand_tool", "A", "ok", 0.9, peak_rss_mb=115.0, cpu_s=0.4),
                ],
            )
            p2 = _write_jsonl(
                tmp_dir,
                "part2.jsonl",
                [
                    _row("base_tool", "B", "ok", 3.6, peak_rss_mb=140.0, cpu_s=0.5),
                    _row("cand_tool", "B", "ok", 2.4, peak_rss_mb=155.0, cpu_s=0.6),
                ],
            )
            script = str(FAIR_DIR / "compare_ab.py")

            proc_md = subprocess.run(
                [
                    sys.executable,
                    script,
                    str(p1),
                    str(p2),
                    "--baseline",
                    "base_tool",
                    "--candidate",
                    "cand_tool",
                    "--p90-target",
                    "3.0",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_md.returncode, 0, proc_md.stderr)
            self.assertIn("**Issue #93 Gate: PASS**", proc_md.stdout)
            self.assertIn("part1.jsonl, part2.jsonl", proc_md.stdout)

            proc_json = subprocess.run(
                [
                    sys.executable,
                    script,
                    str(p1),
                    str(p2),
                    "--baseline",
                    "base_tool",
                    "--candidate",
                    "cand_tool",
                    "--p90-target",
                    "2.0",
                    "--json",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_json.returncode, 0, proc_json.stderr)
            payload = json.loads(proc_json.stdout)
            self.assertEqual(payload["gate"]["verdict"], "FAIL")
            self.assertEqual(payload["baseline_tool"], "base_tool")
            self.assertEqual(payload["candidate_tool"], "cand_tool")
            self.assertEqual(payload["filtered_rows"], 4)
            self.assertAlmostEqual(payload["candidate"]["ok_p90_s"], 2.4)

    def test_run_py_registers_isolated_nohedge_daemon(self) -> None:
        fake_psutil = types.SimpleNamespace(Process=object, Error=Exception, pid_exists=lambda _pid: False)
        with mock.patch.dict(sys.modules, {"psutil": fake_psutil}):
            sys.modules.pop("run", None)
            run_mod = importlib.import_module("run")
        try:
            self.assertIn("rustscrapling_warm", run_mod.TOOLS)
            self.assertIn("rustscrapling_warm_nohedge", run_mod.TOOLS)
            nohedge = run_mod.TOOLS["rustscrapling_warm_nohedge"]
            self.assertTrue(nohedge["daemon"])
            self.assertEqual(nohedge["script"], "rustscrapling_warm_nohedge.py")
            self.assertEqual(
                nohedge["daemon_env"],
                {"RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES": "0"},
            )
            self.assertTrue((FAIR_DIR / "adapters" / nohedge["script"]).is_file())

            d_warm = run_mod.Daemon(Path("/tmp"))
            d_nohedge = run_mod.Daemon(Path("/tmp"), extra_env=nohedge["daemon_env"])
            try:
                self.assertNotEqual(d_warm.state, d_nohedge.state)
                self.assertNotIn("RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES", d_warm.env)
                self.assertEqual(
                    d_nohedge.env["RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES"],
                    "0",
                )
            finally:
                shutil.rmtree(d_warm.dir, ignore_errors=True)
                shutil.rmtree(d_nohedge.dir, ignore_errors=True)
        finally:
            sys.modules.pop("run", None)


if __name__ == "__main__":
    unittest.main()
