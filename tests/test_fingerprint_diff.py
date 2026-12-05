"""Standard-library unit tests for the Obscura vs Chrome fingerprint diff engine."""

from __future__ import annotations

import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "oracle"))

from fingerprint_diff import (  # noqa: E402
    PROBE_HTML_PATH,
    STATUS_MATCH,
    STATUS_MISMATCH,
    STATUS_OBSCURA_MISSING,
    classify_surface,
    detect_regressions,
    diff_fingerprints,
    main,
    render_markdown,
)


def _sample_chrome_snapshot() -> dict:
    return {
        "schema_version": 1,
        "surfaces": {
            "navigator": {
                "webdriver": False,
                "plugins_length": 5,
                "languages": ["en-US", "en"],
                "hardware_concurrency": 8,
                "user_agent_data_present": True,
                "user_agent_data_high_entropy": {
                    "architecture": "x86",
                    "bitness": "64",
                },
            },
            "webgl": {
                "available": True,
                "vendor": "WebKit",
                "unmasked_renderer": "ANGLE (Google, Vulkan 1.3.0 (SwiftShader))",
                "max_texture_size": 16384,
            },
            "canvas": {
                "available": True,
                "data_url_hash": "a1b2c3d4e5f60708",
                "winding_rule_supported": True,
            },
            "audio": {
                "offline_audio_context_available": True,
                "sample_rate": 44100,
                "fingerprint_hash": "1122334455667788",
            },
            "fonts": {
                "detected_fonts": ["Arial", "DejaVu Sans", "Liberation Sans"],
                "detected_count": 3,
            },
            "window_chrome": {
                "present": True,
                "runtime_present": True,
            },
            "permissions": {
                "present": True,
                "notifications": "denied",
                "geolocation": "prompt",
            },
            "iframe_consistency": {
                "iframe_accessible": True,
                "webdriver_match": True,
                "chrome_present_match": True,
            },
            "js_engine": {
                "error_stack_format": "v8",
                "to_string_function_native": True,
                "to_string_canvas_to_data_url_native": True,
            },
        },
    }


def _sample_obscura_snapshot() -> dict:
    return {
        "schema_version": 1,
        "surfaces": {
            "navigator": {
                "webdriver": False,  # match
                "plugins_length": 0,  # mismatch
                "languages": ["en-US", "en"],  # match
                "hardware_concurrency": 4,  # mismatch
                "user_agent_data_present": False,  # mismatch
                "user_agent_data_high_entropy": {
                    "architecture": None,  # obscura_missing
                    # bitness key omitted -> obscura_missing
                },
            },
            "webgl": {
                "available": True,  # match
                "vendor": "WebKit",  # match
                "unmasked_renderer": None,  # obscura_missing
                "max_texture_size": 8192,  # mismatch
            },
            "canvas": {
                "available": True,  # match
                "data_url_hash": "deadbeefcafebabe",  # mismatch
                "winding_rule_supported": True,  # match
            },
            "audio": {
                "offline_audio_context_available": False,  # mismatch
                "sample_rate": None,  # obscura_missing
                "fingerprint_hash": None,  # obscura_missing
            },
            "fonts": {
                "detected_fonts": ["DejaVu Sans"],  # mismatch
                "detected_count": 1,  # mismatch
            },
            "window_chrome": {
                "present": False,  # mismatch
                "runtime_present": False,  # mismatch
            },
            "permissions": {
                "present": True,  # match
                "notifications": "denied",  # match
                "geolocation": None,  # obscura_missing
            },
            "iframe_consistency": {
                "iframe_accessible": True,  # match
                "webdriver_match": True,  # match
                "chrome_present_match": False,  # mismatch
            },
            "js_engine": {
                "error_stack_format": "spidermonkey_jsc",  # mismatch
                "to_string_function_native": True,  # match
                "to_string_canvas_to_data_url_native": False,  # mismatch
            },
        },
    }


class FingerprintDiffEngineTests(unittest.TestCase):
    def test_classify_surface_distinguishes_all_three_statuses_and_bool_int(self) -> None:
        self.assertEqual(classify_surface(False, False), STATUS_MATCH)
        self.assertEqual(classify_surface(None, None), STATUS_MATCH)
        self.assertEqual(classify_surface(True, 1), STATUS_MISMATCH)
        self.assertEqual(classify_surface(False, 0), STATUS_MISMATCH)
        self.assertEqual(classify_surface("v8", "spidermonkey_jsc"), STATUS_MISMATCH)
        self.assertEqual(classify_surface(None, "extra"), STATUS_MISMATCH)
        self.assertEqual(classify_surface("ANGLE", None), STATUS_OBSCURA_MISSING)

    def test_diff_fingerprints_classifies_surfaces_and_summarizes_counts(self) -> None:
        report = diff_fingerprints(_sample_chrome_snapshot(), _sample_obscura_snapshot())
        surfaces = report["surfaces"]

        self.assertEqual(surfaces["navigator.webdriver"]["status"], STATUS_MATCH)
        self.assertEqual(surfaces["navigator.plugins_length"]["status"], STATUS_MISMATCH)
        self.assertEqual(
            surfaces["navigator.user_agent_data_high_entropy.architecture"]["status"],
            STATUS_OBSCURA_MISSING,
        )
        self.assertEqual(
            surfaces["navigator.user_agent_data_high_entropy.bitness"]["status"],
            STATUS_OBSCURA_MISSING,
        )
        self.assertFalse(
            surfaces["navigator.user_agent_data_high_entropy.bitness"]["obscura_present"]
        )
        self.assertEqual(surfaces["webgl.unmasked_renderer"]["status"], STATUS_OBSCURA_MISSING)
        self.assertEqual(surfaces["audio.fingerprint_hash"]["status"], STATUS_OBSCURA_MISSING)
        self.assertEqual(surfaces["js_engine.error_stack_format"]["status"], STATUS_MISMATCH)

        summary = report["summary"]
        self.assertEqual(summary["total"], len(surfaces))
        self.assertEqual(
            summary["total"],
            summary[STATUS_MATCH] + summary[STATUS_MISMATCH] + summary[STATUS_OBSCURA_MISSING],
        )
        self.assertEqual(summary[STATUS_MATCH], 11)
        self.assertEqual(summary[STATUS_MISMATCH], 13)
        self.assertEqual(summary[STATUS_OBSCURA_MISSING], 6)

        by_cat = report["by_category"]
        self.assertEqual(by_cat["audio"][STATUS_OBSCURA_MISSING], 2)
        self.assertEqual(by_cat["window_chrome"][STATUS_MISMATCH], 2)
        self.assertEqual(by_cat["permissions"][STATUS_MATCH], 2)

    def test_detect_regressions_identifies_degradations_new_diffs_and_improvements(self) -> None:
        baseline = diff_fingerprints(_sample_chrome_snapshot(), _sample_obscura_snapshot())

        # Identical report has zero regressions.
        clean = detect_regressions(baseline, baseline)
        self.assertFalse(clean["has_regression"])
        self.assertEqual(clean["summary"]["regression_count"], 0)
        self.assertEqual(clean["summary"]["improvement_count"], 0)

        # Build a regressed snapshot:
        # - navigator.webdriver degrades: match -> mismatch
        # - permissions.notifications degrades: match -> obscura_missing
        # - webgl.max_texture_size degrades: mismatch -> obscura_missing
        # - navigator.plugins_length improves: mismatch -> match
        # - new surface canvas.extra_probe appears as mismatch
        chrome_next = _sample_chrome_snapshot()
        obscura_next = _sample_obscura_snapshot()
        chrome_next["surfaces"]["canvas"]["extra_probe"] = "chrome-val"
        obscura_next["surfaces"]["canvas"]["extra_probe"] = "obscura-val"
        obscura_next["surfaces"]["navigator"]["webdriver"] = True
        obscura_next["surfaces"]["permissions"]["notifications"] = None
        obscura_next["surfaces"]["webgl"]["max_texture_size"] = None
        obscura_next["surfaces"]["navigator"]["plugins_length"] = 5

        current = diff_fingerprints(chrome_next, obscura_next)
        reg = detect_regressions(current, baseline)

        self.assertTrue(reg["has_regression"])
        self.assertEqual(reg["summary"]["regression_count"], 4)
        self.assertEqual(reg["summary"]["improvement_count"], 1)

        reg_by_surface = {item["surface"]: item for item in reg["regressions"]}
        self.assertEqual(reg_by_surface["navigator.webdriver"]["reason"], "degraded")
        self.assertEqual(reg_by_surface["navigator.webdriver"]["baseline_status"], STATUS_MATCH)
        self.assertEqual(reg_by_surface["navigator.webdriver"]["current_status"], STATUS_MISMATCH)
        self.assertEqual(
            reg_by_surface["permissions.notifications"]["current_status"],
            STATUS_OBSCURA_MISSING,
        )
        self.assertEqual(
            reg_by_surface["webgl.max_texture_size"]["current_status"],
            STATUS_OBSCURA_MISSING,
        )
        self.assertEqual(reg_by_surface["canvas.extra_probe"]["reason"], "new_diff")
        self.assertEqual(reg["improvements"][0]["surface"], "navigator.plugins_length")

    def test_cli_offline_mode_exit_codes_and_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            chrome_path = root / "chrome.json"
            obscura_path = root / "obscura.json"
            baseline_path = root / "baseline.json"
            out_path = root / "report.json"
            md_path = root / "summary.md"

            chrome_snap = _sample_chrome_snapshot()
            obscura_snap = _sample_obscura_snapshot()
            baseline_report = diff_fingerprints(chrome_snap, obscura_snap)

            chrome_path.write_text(json.dumps(chrome_snap), encoding="utf-8")
            obscura_path.write_text(json.dumps(obscura_snap), encoding="utf-8")
            baseline_path.write_text(json.dumps(baseline_report), encoding="utf-8")

            rc_clean = main(
                [
                    "--chrome-json",
                    str(chrome_path),
                    "--obscura-json",
                    str(obscura_path),
                    "--baseline",
                    str(baseline_path),
                    "--out",
                    str(out_path),
                    "--markdown-out",
                    str(md_path),
                    "--fail-on-regression",
                ]
            )
            self.assertEqual(rc_clean, 0)
            written = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertFalse(written["regression"]["has_regression"])
            md = md_path.read_text(encoding="utf-8")
            self.assertIn("Obscura vs Chrome Fingerprint Diff", md)
            self.assertIn("Baseline Regression Check", md)

            # Introduce a regression and verify exit code 2.
            obscura_snap["surfaces"]["navigator"]["webdriver"] = True
            obscura_path.write_text(json.dumps(obscura_snap), encoding="utf-8")
            rc_reg = main(
                [
                    "--chrome-json",
                    str(chrome_path),
                    "--obscura-json",
                    str(obscura_path),
                    "--baseline",
                    str(baseline_path),
                    "--out",
                    str(out_path),
                    "--fail-on-regression",
                ]
            )
            self.assertEqual(rc_reg, 2)
            reg_written = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertTrue(reg_written["regression"]["has_regression"])
            self.assertIn("navigator.webdriver", render_markdown(reg_written))

    def test_probe_html_covers_required_surfaces_without_external_urls(self) -> None:
        html = PROBE_HTML_PATH.read_text(encoding="utf-8")
        for marker in (
            "collectNavigator",
            "collectWebGL",
            "collectCanvas",
            "collectAudio",
            "collectFonts",
            "collectWindowChrome",
            "collectPermissions",
            "collectIframeConsistency",
            "collectJsEngine",
            "__FINGERPRINT_REPORT__",
            "__FINGERPRINT_READY__",
        ):
            self.assertIn(marker, html)
        self.assertIsNone(re.search(r"https?://", html))


if __name__ == "__main__":
    unittest.main()
