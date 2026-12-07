"""bench/fair/diagnose_cold.py の決定論的単体試験（ネットワーク不要）."""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

FAIR_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(FAIR_DIR))
import diagnose_cold as dc  # noqa: E402


class DiagnoseColdTests(unittest.TestCase):
    def test_parse_and_summarize_cdp_trace(self) -> None:
        sample = "\n".join(
            [
                "non-trace stderr line",
                "CDP t=120ms -> #1 Target.createTarget",
                "CDP t=420ms -> #2 Page.navigate",
                "CDP t=1800ms -> #3 Input.dispatchMouseEvent",
                "CDP t=2050ms -> #4 Input.dispatchMouseEvent",
                "CDP t=2400ms -> #5 Runtime.evaluate",
                "CDP t=3600ms content_wait extended past 2000ms reason=in_flight",
            ]
        )
        events = dc.parse_cdp_trace(sample)
        self.assertEqual(len(events), 6)
        s = dc.summarize_cdp_phases(events)
        self.assertEqual(s["runtime_evaluate_count"], 1)
        self.assertEqual(s["phases"]["cdp_span_ms"], 3480)
        self.assertEqual(s["phases"]["to_first_navigate_ms"], 300)
        self.assertEqual(s["phases"]["to_first_click_ms"], 1680)
        self.assertEqual(s["phases"]["click_span_ms"], 250)
        self.assertEqual(s["phases"]["post_last_click_to_end_ms"], 1550)
        self.assertEqual(len(s["content_wait_notes"]), 1)

    def test_compute_tier_windows_accumulates_offsets(self) -> None:
        windows = dc.compute_tier_windows(
            [
                {"tier": "http", "outcome": "blocked", "elapsed_ms": 620},
                {"tier": "browser", "outcome": "ok", "elapsed_ms": 6810},
            ]
        )
        self.assertEqual(windows[0]["start_ms"], 0)
        self.assertEqual(windows[0]["end_ms"], 620)
        self.assertEqual(windows[1]["start_ms"], 620)
        self.assertEqual(windows[1]["end_ms"], 7430)

    def test_render_markdown_includes_median(self) -> None:
        md = dc.render_markdown(
            [
                {
                    "url": "https://nowsecure.nl/",
                    "ok": True,
                    "wall_ms": 7400,
                    "http_ms": 500,
                    "browser_ms": 6800,
                    "chrome_boot_and_teardown_est_ms": 900,
                    "cli_overhead_est_ms": 100,
                    "text_chars": 120,
                    "cdp": {"phases": {"cdp_span_ms": 5900, "post_last_click_to_end_ms": 1400}},
                }
            ]
        )
        self.assertIn("7.40 s", md)
        self.assertIn("1/1", md)


if __name__ == "__main__":
    unittest.main()
