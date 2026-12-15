#!/usr/bin/env python3
"""Loop 5 (L5-01): Full 20-Target Live WAF Arena & 14-Command CLI Scorecard.

Runs `rscr` / `rustscrapling` via the consolidated 14-command CLI across backends
(`http` -> `auto --tier http`, `auto` -> `auto`, `browser` -> `auto --tier browser
--chrome-path ...`, `obscura` -> `auto --tier browser --obscura-path ...`) against
the 20-target categorized researcher-grade battery in `bench/loop4_targets.toml`.

Metrics:
  - Effective Primary Source Yield: HTTP 200 OK AND non-bot-wall AND non-soft-404
    AND >= 500 chars meaningful content.
  - Per-category yield & graduation breakdown (`academic_primary`, `spa_hydration`,
    `waf_protected`, `jp_tech_news`, `social_live`).
  - Failure taxonomy (`bot_wall`, `soft_404`, `thin_content`, `timeout`,
    `http_error`, `unavailable`).
  - P50 / P95 latency (seconds) and Peak RSS (MiB, measured via wait4 rusage on POSIX).
  - Automatic Graduation Verdict:
      `GRADUATED_OVER_OBSCURA` when Native Chrome beats or ties Obscura on
      Effective Primary Source Yield AND strictly beats Obscura on P95 latency
      AND strictly beats Obscura on Peak RSS.

Supports `--offline-mock` for deterministic CI testing, `--live` for real-world
benchmarking, `--concurrency N`, and `--category <cat>` filtering, emitting both
JSON and a crisp Markdown scorecard.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import glob
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
DEFAULT_TARGETS_PATH = HERE / "loop4_targets.toml"
SCHEMA_VERSION = "rustscrapling-obscura-arena/2"
ALL_BACKENDS: tuple[str, ...] = ("http", "auto", "browser", "obscura")
OPTIONAL_BACKENDS: tuple[str, ...] = ("lightpanda",)
SUPPORTED_BACKENDS: tuple[str, ...] = ALL_BACKENDS + OPTIONAL_BACKENDS
NATIVE_BACKENDS: tuple[str, ...] = ("http", "auto", "browser")
DEFAULT_MIN_MEANINGFUL_CHARS = 500

FAILURE_TAXONOMY: tuple[str, ...] = (
    "bot_wall",
    "soft_404",
    "thin_content",
    "timeout",
    "http_error",
    "unavailable",
)

DEFAULT_BOT_WALL_MARKERS: tuple[str, ...] = (
    "just a moment",
    "verify you are human",
    "checking your browser",
    "enable javascript and cookies to continue",
    "attention required",
    "access denied",
    "vercel security checkpoint",
    "request blocked",
    "whoa there, pardner",
    "you've been blocked by network security",
    "please turn javascript on and reload the page",
    "cf-browser-verification",
    "hcaptcha",
    "recaptcha",
    "waf challenge",
    "(waf:",
)

DEFAULT_SOFT_404_MARKERS: tuple[str, ...] = (
    "page not found",
    "404 not found",
    "404 error",
    "we couldn't find that page",
    "this page could not be found",
    "the requested url was not found",
    "sorry, we couldn't find",
    "お探しのページは見つかりませんでした",
    "ページが見つかりません",
)

_WS_RE = re.compile(r"\s+")
_HTML_TAG_RE = re.compile(r"<[^>]+>")


@dataclass(frozen=True)
class ArenaTarget:
    id: str
    category: str
    label: str
    url: str
    expected_text: str = ""
    min_text_chars: int = DEFAULT_MIN_MEANINGFUL_CHARS
    primary_source: bool = True
    needs_js: bool = False
    timeout_s: int = 30
    blocked_markers: tuple[str, ...] = ()
    pass_markers: tuple[str, ...] = ()


@dataclass
class TrialResult:
    target_id: str
    category: str
    label: str
    url: str
    backend: str
    available: bool
    http_status: int | None
    is_bot_wall: bool
    bot_wall_marker: str | None
    meaningful_chars: int
    effective_yield: bool
    failure_reason: str | None
    elapsed_s: float
    peak_rss_mib: float | None
    failure_category: str | None = None
    tier: str | None = None
    error_message: str | None = None


def load_targets(
    path: Path = DEFAULT_TARGETS_PATH,
    *,
    categories: list[str] | None = None,
    ids: list[str] | None = None,
    limit: int | None = None,
) -> tuple[list[ArenaTarget], dict[str, Any]]:
    with path.open("rb") as fh:
        raw = tomllib.load(fh)
    meta = {
        "schema_version": raw.get("schema_version", 1),
        "suite": raw.get("suite", "loop4-research-arena"),
        "min_meaningful_chars": int(raw.get("min_meaningful_chars", DEFAULT_MIN_MEANINGFUL_CHARS)),
    }
    targets: list[ArenaTarget] = []
    for item in raw.get("targets", []):
        targets.append(
            ArenaTarget(
                id=str(item["id"]),
                category=str(item["category"]),
                label=str(item["label"]),
                url=str(item["url"]),
                expected_text=str(item.get("expected_text", "")),
                min_text_chars=int(item.get("min_text_chars", meta["min_meaningful_chars"])),
                primary_source=bool(item.get("primary_source", True)),
                needs_js=bool(item.get("needs_js", False)),
                timeout_s=int(item.get("timeout_s", 30)),
                blocked_markers=tuple(item.get("blocked_markers", ())),
                pass_markers=tuple(item.get("pass_markers", ())),
            )
        )
    if categories:
        cat_set = {c.strip() for c in categories if c.strip()}
        targets = [t for t in targets if t.category in cat_set]
    if ids:
        id_set = {i.strip() for i in ids if i.strip()}
        targets = [t for t in targets if t.id in id_set]
    if limit is not None and limit > 0:
        targets = targets[:limit]
    return targets, meta


def meaningful_char_count(text: str, markdown: str = "") -> int:
    basis = markdown.strip() if markdown and markdown.strip() else text.strip()
    if not basis:
        return 0
    cleaned = _HTML_TAG_RE.sub(" ", basis)
    normalized = _WS_RE.sub(" ", cleaned).strip()
    return len(normalized)


def detect_bot_wall(
    text: str,
    *,
    blocked_markers: tuple[str, ...] = (),
    pass_markers: tuple[str, ...] = (),
) -> tuple[bool, str | None]:
    lowered = text.lower()
    if pass_markers and any(m.lower() in lowered for m in pass_markers):
        return False, None
    combined = list(blocked_markers) + list(DEFAULT_BOT_WALL_MARKERS)
    for marker in combined:
        if marker and marker.lower() in lowered:
            return True, marker
    return False, None


def detect_soft_404(
    text: str,
    *,
    pass_markers: tuple[str, ...] = (),
    meaningful_chars: int = 0,
    threshold: int = DEFAULT_MIN_MEANINGFUL_CHARS,
) -> tuple[bool, str | None]:
    lowered = text.lower()
    if pass_markers and any(m.lower() in lowered for m in pass_markers):
        return False, None
    # Long real articles may mention "404" or "page not found" in passing.
    if meaningful_chars >= max(threshold * 3, 1500):
        return False, None
    for marker in DEFAULT_SOFT_404_MARKERS:
        if marker in lowered:
            return True, marker
    return False, None


def classify_failure_category(
    *,
    effective_yield: bool,
    available: bool = True,
    is_bot_wall: bool = False,
    is_soft_404: bool = False,
    failure_reason: str | None = None,
) -> str | None:
    """Classify a failed trial into the 6-bucket failure taxonomy."""
    if effective_yield:
        return None
    reason = (failure_reason or "").lower()
    if not available or reason == "backend_unavailable":
        return "unavailable"
    if reason == "timeout" or "timeout" in reason:
        return "timeout"
    if is_bot_wall or reason.startswith("bot_wall:"):
        return "bot_wall"
    if is_soft_404 or reason.startswith("soft_404:"):
        return "soft_404"
    if reason.startswith(("short_content:", "thin_content:")):
        return "thin_content"
    return "http_error"


def evaluate_effective_yield(
    *,
    http_status: int | None,
    text: str,
    markdown: str = "",
    target: ArenaTarget | None = None,
    min_meaningful_chars: int = DEFAULT_MIN_MEANINGFUL_CHARS,
) -> dict[str, Any]:
    """Evaluate Effective Primary Source Yield: 200 OK AND non-bot-wall AND non-soft-404 AND >= min chars."""
    combined_text = "\n".join(part for part in (text, markdown) if part)
    blocked_markers = target.blocked_markers if target else ()
    pass_markers = target.pass_markers if target else ()
    is_wall, wall_marker = detect_bot_wall(
        combined_text,
        blocked_markers=blocked_markers,
        pass_markers=pass_markers,
    )
    chars = meaningful_char_count(text, markdown)
    if target is not None and min_meaningful_chars == DEFAULT_MIN_MEANINGFUL_CHARS:
        threshold = max(1, int(target.min_text_chars))
    else:
        threshold = max(1, int(min_meaningful_chars))
    is_soft_404, soft_404_marker = detect_soft_404(
        combined_text,
        pass_markers=pass_markers,
        meaningful_chars=chars,
        threshold=threshold,
    )

    if http_status != 200:
        reason = f"http_{http_status}" if http_status is not None else "no_http_status"
        ok = False
    elif is_wall:
        reason = f"bot_wall:{wall_marker}"
        ok = False
    elif is_soft_404:
        reason = f"soft_404:{soft_404_marker}"
        ok = False
    elif chars < threshold:
        reason = f"short_content:{chars}<{threshold}"
        ok = False
    else:
        reason = None
        ok = True

    failure_category = classify_failure_category(
        effective_yield=ok,
        available=True,
        is_bot_wall=is_wall,
        is_soft_404=is_soft_404,
        failure_reason=reason,
    )

    return {
        "effective_yield": ok,
        "is_bot_wall": is_wall,
        "bot_wall_marker": wall_marker,
        "is_soft_404": is_soft_404,
        "soft_404_marker": soft_404_marker,
        "meaningful_chars": chars,
        "failure_reason": reason,
        "failure_category": failure_category,
    }


def nearest_rank_percentile(values: list[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil((pct / 100.0) * len(ordered)))
    idx = min(len(ordered) - 1, rank - 1)
    return ordered[idx]


def discover_binary(explicit_bin: str | None = None) -> str:
    if explicit_bin:
        return explicit_bin
    env_bin = os.environ.get("RUSTSCRAPLING_BIN")
    if env_bin and Path(env_bin).is_file():
        return env_bin
    release_candidates: list[Path] = []
    cargo_target_dir = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target_dir:
        release_candidates.extend(
            (
                Path(cargo_target_dir) / "release" / "rustscrapling",
                Path(cargo_target_dir) / "release" / "rscr",
            )
        )
    release_candidates.extend(
        (
            Path.home() / ".cache" / "rs-target" / "rustscrapling" / "release" / "rustscrapling",
            REPO / "target" / "release" / "rustscrapling",
            REPO / "target" / "release" / "rscr",
        )
    )
    for cand in release_candidates:
        if cand.is_file():
            return str(cand)
    for name in ("rscr", "rustscrapling"):
        found = shutil.which(name)
        if found:
            return found
    return "rscr"


def probe_doctor_browsers(binary: str) -> dict[str, str | None]:
    result: dict[str, str | None] = {"chrome": None, "obscura": None, "lightpanda": None}
    try:
        proc = subprocess.run(
            [binary, "doctor"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        data = json.loads((proc.stdout or "").strip() or "{}")
        chrome = data.get("chrome") or {}
        obscura = data.get("obscura") or {}
        lightpanda = data.get("lightpanda") or {}
        if chrome.get("installed") and chrome.get("executable"):
            result["chrome"] = str(chrome["executable"])
        if obscura.get("installed") and obscura.get("executable"):
            result["obscura"] = str(obscura["executable"])
        if lightpanda.get("installed") and lightpanda.get("executable"):
            result["lightpanda"] = str(lightpanda["executable"])
    except (OSError, subprocess.SubprocessError, json.JSONDecodeError):
        pass
    return result


def discover_chrome_path(explicit: str | None, doctor_chrome: str | None) -> str | None:
    if explicit and Path(explicit).is_file():
        return explicit
    env_val = os.environ.get("RUSTSCRAPLING_CHROME_PATH")
    if env_val and Path(env_val).is_file():
        return env_val
    if doctor_chrome and Path(doctor_chrome).is_file():
        return doctor_chrome
    for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "brave"):
        found = shutil.which(name)
        if found:
            return found
    home = Path.home()
    patterns = [
        str(home / ".cache" / "ms-playwright" / "chromium_headless_shell-*" / "chrome-headless-shell-*" / "chrome-headless-shell"),
        str(home / ".cache" / "ms-playwright" / "chromium-*" / "chrome-linux" / "chrome"),
        "/opt/brave-bin/brave",
    ]
    for pat in patterns:
        matches = sorted(glob.glob(pat))
        for m in reversed(matches):
            if os.path.isfile(m) and os.access(m, os.X_OK):
                return m
    return None


def discover_obscura_path(explicit: str | None, doctor_obscura: str | None) -> str | None:
    if explicit and Path(explicit).is_file():
        return explicit
    env_val = os.environ.get("RUSTSCRAPLING_OBSCURA_PATH")
    if env_val and Path(env_val).is_file():
        return env_val
    if doctor_obscura and Path(doctor_obscura).is_file():
        return doctor_obscura
    return shutil.which("obscura")


def discover_lightpanda_path(explicit: str | None, doctor_lightpanda: str | None) -> str | None:
    if explicit and Path(explicit).is_file():
        return explicit
    env_val = os.environ.get("RUSTSCRAPLING_LIGHTPANDA_PATH")
    if env_val and Path(env_val).is_file():
        return env_val
    if doctor_lightpanda and Path(doctor_lightpanda).is_file():
        return doctor_lightpanda
    return shutil.which("lightpanda")


def _ru_maxrss_to_mib(ru_maxrss: int) -> float:
    if ru_maxrss <= 0:
        return 0.0
    if sys.platform == "darwin":
        return round(ru_maxrss / (1024.0 * 1024.0), 2)
    return round(ru_maxrss / 1024.0, 2)


def _run_subprocess_with_rusage(
    cmd: list[str],
    *,
    env: dict[str, str],
    timeout_s: float,
) -> tuple[int, str, str, float, float | None, bool]:
    """Run command capturing stdout/stderr, elapsed time, and child peak RSS (MiB)."""
    t0 = time.perf_counter()
    with tempfile.TemporaryFile(mode="w+b") as out_f, tempfile.TemporaryFile(mode="w+b") as err_f:
        proc = subprocess.Popen(cmd, env=env, stdout=out_f, stderr=err_f)
        timed_out = False
        peak_rss_mib: float | None = None
        deadline = t0 + timeout_s
        while True:
            if hasattr(os, "wait4"):
                pid, status, rusage = os.wait4(proc.pid, os.WNOHANG)
                if pid != 0:
                    proc.returncode = os.waitstatus_to_exitcode(status)
                    peak_rss_mib = _ru_maxrss_to_mib(rusage.ru_maxrss)
                    break
            else:
                rc = proc.poll()
                if rc is not None:
                    break
            if time.perf_counter() >= deadline:
                timed_out = True
                proc.kill()
                if hasattr(os, "wait4"):
                    _, status, rusage = os.wait4(proc.pid, 0)
                    proc.returncode = os.waitstatus_to_exitcode(status)
                    peak_rss_mib = _ru_maxrss_to_mib(rusage.ru_maxrss)
                else:
                    proc.wait()
                break
            time.sleep(0.02)

        elapsed_s = time.perf_counter() - t0
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode("utf-8", errors="replace")
        stderr = err_f.read().decode("utf-8", errors="replace")
        return proc.returncode or 0, stdout, stderr, elapsed_s, peak_rss_mib, timed_out


def build_backend_command(
    *,
    binary: str,
    backend: str,
    target: ArenaTarget,
    timeout_s: int,
    chrome_path: str | None,
    obscura_path: str | None,
    lightpanda_path: str | None = None,
) -> tuple[list[str] | None, dict[str, str], str | None]:
    env = {
        "HOME": os.environ.get("HOME", ""),
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "LANG": "C.UTF-8",
    }
    if backend == "http":
        return [
            binary,
            "auto",
            target.url,
            "--tier",
            "http",
            "--direct",
            "--no-input",
            "--timeout",
            str(timeout_s),
        ], env, None
    if backend == "auto":
        if chrome_path:
            env["RUSTSCRAPLING_CHROME_PATH"] = chrome_path
        if obscura_path:
            env["RUSTSCRAPLING_OBSCURA_PATH"] = obscura_path
        return [
            binary,
            "auto",
            target.url,
            "--direct",
            "--no-input",
            "--timeout",
            str(timeout_s),
        ], env, None
    if backend == "browser":
        if not chrome_path:
            return None, env, "Native Chrome binary not found (set --chrome-path or RUSTSCRAPLING_CHROME_PATH)"
        env["RUSTSCRAPLING_CHROME_PATH"] = chrome_path
        return [
            binary,
            "auto",
            target.url,
            "--tier",
            "browser",
            "--direct",
            "--no-input",
            "--timeout",
            str(timeout_s),
            "--chrome-path",
            chrome_path,
        ], env, None
    if backend == "obscura":
        if not obscura_path:
            return None, env, "Obscura binary not found (set --obscura-path or RUSTSCRAPLING_OBSCURA_PATH)"
        env["RUSTSCRAPLING_OBSCURA_PATH"] = obscura_path
        return [
            binary,
            "auto",
            target.url,
            "--tier",
            "browser",
            "--direct",
            "--no-input",
            "--timeout",
            str(timeout_s),
            "--obscura-path",
            obscura_path,
        ], env, None
    if backend == "lightpanda":
        if not lightpanda_path:
            return (
                None,
                env,
                "Lightpanda binary not found (set --lightpanda-path or RUSTSCRAPLING_LIGHTPANDA_PATH)",
            )
        env["RUSTSCRAPLING_LIGHTPANDA_PATH"] = lightpanda_path
        return [
            binary,
            "auto",
            target.url,
            "--tier",
            "browser",
            "--direct",
            "--no-input",
            "--timeout",
            str(timeout_s),
            "--lightpanda-path",
            lightpanda_path,
        ], env, None
    raise ValueError(f"Unsupported backend: {backend}")


def run_live_trial(
    *,
    binary: str,
    backend: str,
    target: ArenaTarget,
    timeout_override: int | None,
    chrome_path: str | None,
    obscura_path: str | None,
    min_meaningful_chars: int,
    lightpanda_path: str | None = None,
) -> TrialResult:
    timeout_s = timeout_override if timeout_override is not None else target.timeout_s
    cmd, env, missing_err = build_backend_command(
        binary=binary,
        backend=backend,
        target=target,
        timeout_s=timeout_s,
        chrome_path=chrome_path,
        obscura_path=obscura_path,
        lightpanda_path=lightpanda_path,
    )
    if cmd is None:
        return TrialResult(
            target_id=target.id,
            category=target.category,
            label=target.label,
            url=target.url,
            backend=backend,
            available=False,
            http_status=None,
            is_bot_wall=False,
            bot_wall_marker=None,
            meaningful_chars=0,
            effective_yield=False,
            failure_reason="backend_unavailable",
            failure_category="unavailable",
            elapsed_s=0.0,
            peak_rss_mib=None,
            error_message=missing_err,
        )

    with tempfile.TemporaryDirectory(prefix=f"rs-arena-{backend}-") as tmp:
        env["TMPDIR"] = tmp
        rc, stdout, stderr, elapsed_s, peak_rss_mib, timed_out = _run_subprocess_with_rusage(
            cmd,
            env=env,
            timeout_s=float(timeout_s) + 8.0,
        )

    if timed_out:
        return TrialResult(
            target_id=target.id,
            category=target.category,
            label=target.label,
            url=target.url,
            backend=backend,
            available=True,
            http_status=None,
            is_bot_wall=False,
            bot_wall_marker=None,
            meaningful_chars=0,
            effective_yield=False,
            failure_reason="timeout",
            failure_category="timeout",
            elapsed_s=round(elapsed_s, 3),
            peak_rss_mib=peak_rss_mib,
            error_message=f"harness timeout after {elapsed_s:.1f}s",
        )

    raw_json = stdout.strip() or stderr.strip()
    try:
        payload = json.loads(raw_json)
    except json.JSONDecodeError:
        snippet = (stderr.strip() or stdout.strip())[-200:]
        return TrialResult(
            target_id=target.id,
            category=target.category,
            label=target.label,
            url=target.url,
            backend=backend,
            available=True,
            http_status=None,
            is_bot_wall=False,
            bot_wall_marker=None,
            meaningful_chars=0,
            effective_yield=False,
            failure_reason=f"cli_error:rc={rc}",
            failure_category="http_error",
            elapsed_s=round(elapsed_s, 3),
            peak_rss_mib=peak_rss_mib,
            error_message=snippet,
        )

    if "error" in payload and isinstance(payload["error"], dict):
        err = payload["error"]
        kind = str(err.get("kind") or "error")
        msg = str(err.get("message") or "")[:200]
        status = err.get("status")
        excerpt = str(err.get("body_excerpt") or "")
        is_wall, wall_marker = detect_bot_wall(
            f"{msg}\n{excerpt}",
            blocked_markers=target.blocked_markers,
            pass_markers=target.pass_markers,
        )
        failure_reason = f"bot_wall:{wall_marker}" if is_wall else f"error:{kind}"
        failure_category = classify_failure_category(
            effective_yield=False,
            available=True,
            is_bot_wall=is_wall,
            failure_reason=failure_reason,
        )
        return TrialResult(
            target_id=target.id,
            category=target.category,
            label=target.label,
            url=target.url,
            backend=backend,
            available=True,
            http_status=int(status) if isinstance(status, int) else None,
            is_bot_wall=is_wall,
            bot_wall_marker=wall_marker,
            meaningful_chars=0,
            effective_yield=False,
            failure_reason=failure_reason,
            failure_category=failure_category,
            elapsed_s=round(elapsed_s, 3),
            peak_rss_mib=peak_rss_mib,
            tier=payload.get("tier"),
            error_message=f"{kind}: {msg}"[:220],
        )

    content = payload.get("content") or {}
    text = str(content.get("text") or "")
    markdown = str(content.get("markdown") or "")
    http_status = payload.get("status")
    ev = evaluate_effective_yield(
        http_status=int(http_status) if isinstance(http_status, int) else None,
        text=text,
        markdown=markdown,
        target=target,
        min_meaningful_chars=min_meaningful_chars,
    )
    return TrialResult(
        target_id=target.id,
        category=target.category,
        label=target.label,
        url=target.url,
        backend=backend,
        available=True,
        http_status=int(http_status) if isinstance(http_status, int) else None,
        is_bot_wall=ev["is_bot_wall"],
        bot_wall_marker=ev["bot_wall_marker"],
        meaningful_chars=ev["meaningful_chars"],
        effective_yield=ev["effective_yield"],
        failure_reason=ev["failure_reason"],
        failure_category=ev["failure_category"],
        elapsed_s=round(elapsed_s, 3),
        peak_rss_mib=peak_rss_mib,
        tier=str(payload.get("tier") or backend),
    )


def run_mock_trial(
    *,
    backend: str,
    target: ArenaTarget,
    scenario: str,
    min_meaningful_chars: int,
    lightpanda_available: bool = False,
) -> TrialResult:
    """Deterministic offline mock simulator for CI unit tests."""
    # Stable small jitter derived from target id so P50 != P95 deterministically
    seed = sum(ord(ch) for ch in target.id) % 7

    if backend == "http":
        if target.category == "waf_protected":
            status, text = 403, "Just a moment... Verify you are human"
        elif target.category == "social_live" and target.needs_js:
            status, text = 200, "Enable JavaScript and cookies to continue"
        elif target.category == "spa_hydration":
            status, text = 200, f"{target.expected_text} " * 120
        else:
            status, text = 200, f"{target.label} {target.expected_text} primary content. " * 40
        elapsed = round(0.18 + seed * 0.04, 3)
        rss = round(24.0 + seed * 1.2, 2)
    elif backend == "auto":
        if target.category == "waf_protected" and scenario == "baseline":
            status, text = 200, "Just a moment... Verify you are human"
            elapsed = round(3.2 + seed * 0.25, 3)
            rss = round(145.0 + seed * 4.0, 2)
        else:
            status, text = 200, f"{target.label} {target.expected_text} extracted research body. " * 45
            elapsed = round(0.35 + (1.4 if target.needs_js else 0.0) + seed * 0.08, 3)
            rss = round((120.0 if target.needs_js else 28.0) + seed * 2.5, 2)
    elif backend == "browser":
        if scenario == "graduated":
            status, text = 200, f"{target.label} {target.expected_text} native chrome full content. " * 50
            elapsed = round(1.15 + seed * 0.12, 3)
            rss = round(138.0 + seed * 3.0, 2)
        else:
            # baseline: native chrome fails waf-01/waf-02 and is slower/heavier than graduated
            if target.category == "waf_protected" and target.id in ("waf-01", "waf-02"):
                status, text = 200, "Just a moment... Checking your browser"
            else:
                status, text = 200, f"{target.label} {target.expected_text} native chrome content. " * 45
            elapsed = round(2.60 + seed * 0.22, 3)
            rss = round(215.0 + seed * 5.0, 2)
    elif backend == "obscura":
        if target.category == "waf_protected" and target.id == "waf-02" and scenario == "graduated":
            status, text = 200, "Access denied"
        else:
            status, text = 200, f"{target.label} {target.expected_text} obscura stealth content. " * 50
        elapsed = round(2.20 + seed * 0.20, 3)
        rss = round(192.0 + seed * 4.5, 2)
    elif backend == "lightpanda":
        if not lightpanda_available:
            return TrialResult(
                target_id=target.id,
                category=target.category,
                label=target.label,
                url=target.url,
                backend=backend,
                available=False,
                http_status=None,
                is_bot_wall=False,
                bot_wall_marker=None,
                meaningful_chars=0,
                effective_yield=False,
                failure_reason="backend_unavailable",
                failure_category="unavailable",
                elapsed_s=0.0,
                peak_rss_mib=None,
                error_message="Lightpanda binary not found (set --lightpanda-path or RUSTSCRAPLING_LIGHTPANDA_PATH)",
            )
        if target.category == "waf_protected":
            status, text = 200, "Just a moment... Verify you are human"
        else:
            status, text = 200, f"{target.label} {target.expected_text} lightpanda zig dom content. " * 45
        elapsed = round(0.42 + seed * 0.05, 3)
        rss = round(46.0 + seed * 1.5, 2)
    else:
        raise ValueError(f"Unsupported backend: {backend}")

    ev = evaluate_effective_yield(
        http_status=status,
        text=text,
        markdown="",
        target=target,
        min_meaningful_chars=min_meaningful_chars,
    )
    return TrialResult(
        target_id=target.id,
        category=target.category,
        label=target.label,
        url=target.url,
        backend=backend,
        available=True,
        http_status=status,
        is_bot_wall=ev["is_bot_wall"],
        bot_wall_marker=ev["bot_wall_marker"],
        meaningful_chars=ev["meaningful_chars"],
        effective_yield=ev["effective_yield"],
        failure_reason=ev["failure_reason"],
        failure_category=ev["failure_category"],
        elapsed_s=elapsed,
        peak_rss_mib=rss,
        tier=backend,
    )


def count_failure_taxonomy(trials: list[TrialResult]) -> dict[str, int]:
    counts: dict[str, int] = {k: 0 for k in FAILURE_TAXONOMY}
    for t in trials:
        if t.effective_yield:
            continue
        cat = t.failure_category or classify_failure_category(
            effective_yield=t.effective_yield,
            available=t.available,
            is_bot_wall=t.is_bot_wall,
            failure_reason=t.failure_reason,
        )
        if cat in counts:
            counts[cat] += 1
        elif cat is not None:
            counts["http_error"] += 1
    return counts


def _sanitize_md_cell(value: str) -> str:
    return _WS_RE.sub(" ", value.replace("|", "/")).strip()


def collect_failure_diagnostics(
    trials: list[TrialResult],
    *,
    backends: list[str] | None = None,
) -> list[dict[str, Any]]:
    """Collect per-target failure diagnostic rows for all non-yielding trials."""
    backend_order = {b: idx for idx, b in enumerate(backends or list(SUPPORTED_BACKENDS))}
    failed = [t for t in trials if not t.effective_yield]
    failed.sort(
        key=lambda t: (
            backend_order.get(t.backend, len(backend_order)),
            t.backend,
            t.target_id,
        )
    )
    rows: list[dict[str, Any]] = []
    for t in failed:
        bucket = t.failure_category or classify_failure_category(
            effective_yield=t.effective_yield,
            available=t.available,
            is_bot_wall=t.is_bot_wall,
            failure_reason=t.failure_reason,
        ) or "http_error"
        reason = t.failure_reason or t.error_message or "unknown"
        if t.http_status is not None:
            http_status_reason = f"{t.http_status} / {reason}"
        else:
            http_status_reason = f"- / {reason}"
        rows.append(
            {
                "target_id": t.target_id,
                "category": t.category,
                "backend": t.backend,
                "failure_bucket": bucket,
                "http_status": t.http_status,
                "reason": reason,
                "http_status_reason": http_status_reason,
                "elapsed_ms": int(round(t.elapsed_s * 1000.0)),
            }
        )
    return rows


def summarize_backend(trials: list[TrialResult]) -> dict[str, Any]:
    avail = [t for t in trials if t.available]
    yields = [t for t in avail if t.effective_yield]
    latencies = [t.elapsed_s for t in avail if t.elapsed_s > 0]
    rss_vals = [t.peak_rss_mib for t in avail if t.peak_rss_mib is not None]
    char_vals = [t.meaningful_chars for t in yields]
    taxonomy = count_failure_taxonomy(trials)

    n_avail = len(avail)
    n_yield = len(yields)
    yield_rate = round(n_yield / n_avail, 4) if n_avail else 0.0
    p50 = round(statistics.median(latencies), 3) if latencies else None
    p95_raw = nearest_rank_percentile(latencies, 95.0)
    p95 = round(p95_raw, 3) if p95_raw is not None else None

    return {
        "total": len(trials),
        "available_trials": n_avail,
        "effective_yield_count": n_yield,
        "effective_yield_rate": yield_rate,
        "http_200_count": sum(1 for t in avail if t.http_status == 200),
        "bot_wall_count": taxonomy["bot_wall"],
        "soft_404_count": taxonomy["soft_404"],
        "short_content_count": taxonomy["thin_content"],
        "timeout_count": taxonomy["timeout"],
        "error_count": taxonomy["http_error"],
        "unavailable_count": taxonomy["unavailable"],
        "failure_taxonomy": taxonomy,
        "p50_s": p50,
        "p95_s": p95,
        "median_rss_mib": round(statistics.median(rss_vals), 2) if rss_vals else None,
        "peak_rss_mib": round(max(rss_vals), 2) if rss_vals else None,
        "median_chars": int(statistics.median(char_vals)) if char_vals else 0,
    }


def compute_graduation_verdict(
    per_backend: dict[str, dict[str, Any]],
    *,
    native_key: str = "browser",
    obscura_key: str = "obscura",
    obscura_deprecated: bool = False,
) -> dict[str, Any]:
    """Automatic De-Obscura Graduation Verdict.

    GRADUATED_OVER_OBSCURA requires:
      1. Native Effective Primary Source Yield >= Obscura Effective Primary Source Yield
      2. Native P95 latency < Obscura P95 latency
      3. Native Peak RSS < Obscura Peak RSS

    When `obscura_deprecated=True` (e.g. `--without-obscura`), returns
    `OBSCURA_DEPRECATED` as long as `native_key` has available trials.
    """
    native = per_backend.get(native_key)
    if obscura_deprecated:
        if not native or native.get("available_trials", 0) == 0:
            return {
                "verdict": "INSUFFICIENT_DATA",
                "native_backend": native_key,
                "obscura_backend": None,
                "obscura_deprecated": True,
                "gates": {
                    "yield_beats_or_ties": False,
                    "p95_latency_beats": False,
                    "peak_rss_beats": False,
                },
                "failed_gates": ["missing_native_trials"],
                "deltas": {},
            }
        return {
            "verdict": "OBSCURA_DEPRECATED",
            "native_backend": native_key,
            "obscura_backend": None,
            "obscura_deprecated": True,
            "gates": {
                "yield_beats_or_ties": True,
                "p95_latency_beats": True,
                "peak_rss_beats": True,
            },
            "failed_gates": [],
            "deltas": {},
        }

    obscura = per_backend.get(obscura_key)
    if (
        not native
        or not obscura
        or native.get("available_trials", 0) == 0
        or obscura.get("available_trials", 0) == 0
    ):
        return {
            "verdict": "INSUFFICIENT_DATA",
            "native_backend": native_key,
            "obscura_backend": obscura_key,
            "gates": {
                "yield_beats_or_ties": False,
                "p95_latency_beats": False,
                "peak_rss_beats": False,
            },
            "failed_gates": ["missing_backend_trials"],
            "deltas": {},
        }

    yield_ok = native["effective_yield_rate"] >= obscura["effective_yield_rate"]
    n_p95, o_p95 = native.get("p95_s"), obscura.get("p95_s")
    p95_ok = n_p95 is not None and o_p95 is not None and n_p95 < o_p95
    n_rss, o_rss = native.get("peak_rss_mib"), obscura.get("peak_rss_mib")
    rss_ok = n_rss is not None and o_rss is not None and n_rss < o_rss

    failed: list[str] = []
    if not yield_ok:
        failed.append("yield_below_obscura")
    if not p95_ok:
        failed.append("p95_latency_not_faster")
    if not rss_ok:
        failed.append("peak_rss_not_lower")

    verdict = "GRADUATED_OVER_OBSCURA" if not failed else "NOT_YET_GRADUATED"
    deltas = {
        "yield_delta_pp": round(
            (native["effective_yield_rate"] - obscura["effective_yield_rate"]) * 100.0, 2
        ),
        "p95_delta_s": round(n_p95 - o_p95, 3) if (n_p95 is not None and o_p95 is not None) else None,
        "peak_rss_delta_mib": round(n_rss - o_rss, 2) if (n_rss is not None and o_rss is not None) else None,
    }
    return {
        "verdict": verdict,
        "native_backend": native_key,
        "obscura_backend": obscura_key,
        "gates": {
            "yield_beats_or_ties": yield_ok,
            "p95_latency_beats": p95_ok,
            "peak_rss_beats": rss_ok,
        },
        "failed_gates": failed,
        "deltas": deltas,
    }


def summarize_arena(
    trials: list[TrialResult],
    *,
    backends: list[str],
    mode: str,
    binary: str | None = None,
    min_meaningful_chars: int = DEFAULT_MIN_MEANINGFUL_CHARS,
    concurrency: int = 1,
    obscura_deprecated: bool = False,
) -> dict[str, Any]:
    per_backend = {
        b: summarize_backend([t for t in trials if t.backend == b]) for b in backends
    }
    categories = sorted({t.category for t in trials})
    per_category: dict[str, dict[str, dict[str, Any]]] = {}
    per_category_graduation: dict[str, dict[str, Any]] = {}
    for cat in categories:
        per_category[cat] = {}
        cat_full: dict[str, dict[str, Any]] = {}
        for b in backends:
            cat_trials = [t for t in trials if t.category == cat and t.backend == b]
            s = summarize_backend(cat_trials)
            cat_full[b] = s
            per_category[cat][b] = {
                "effective_yield_count": s["effective_yield_count"],
                "available_trials": s["available_trials"],
                "effective_yield_rate": s["effective_yield_rate"],
                "p50_s": s["p50_s"],
                "p95_s": s["p95_s"],
                "peak_rss_mib": s["peak_rss_mib"],
                "bot_wall_count": s["bot_wall_count"],
                "failure_taxonomy": s["failure_taxonomy"],
            }
        per_category_graduation[cat] = compute_graduation_verdict(
            cat_full,
            native_key="browser",
            obscura_key="obscura",
            obscura_deprecated=obscura_deprecated,
        )

    graduation = compute_graduation_verdict(
        per_backend,
        native_key="browser",
        obscura_key="obscura",
        obscura_deprecated=obscura_deprecated,
    )
    auto_vs_obscura = compute_graduation_verdict(
        per_backend,
        native_key="auto",
        obscura_key="obscura",
        obscura_deprecated=obscura_deprecated,
    )
    overall_taxonomy = count_failure_taxonomy(trials)
    failure_diagnostics = collect_failure_diagnostics(trials, backends=backends)

    return {
        "schema": SCHEMA_VERSION,
        "measured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "mode": mode,
        "binary": binary,
        "platform": platform.platform(),
        "min_meaningful_chars": min_meaningful_chars,
        "concurrency": concurrency,
        "obscura_deprecated": obscura_deprecated,
        "backends": backends,
        "targets_count": len({t.target_id for t in trials}),
        "graduation_verdict": graduation,
        "auto_vs_obscura_verdict": auto_vs_obscura,
        "failure_taxonomy": overall_taxonomy,
        "failure_diagnostics": failure_diagnostics,
        "per_backend": per_backend,
        "per_category": per_category,
        "per_category_graduation": per_category_graduation,
        "trials": [asdict(t) for t in trials],
    }


def render_markdown_scorecard(report: dict[str, Any]) -> str:
    gv = report["graduation_verdict"]
    backends: list[str] = report["backends"]
    concurrency = report.get("concurrency", 1)
    obscura_deprecated = bool(report.get("obscura_deprecated", False))
    title = (
        "# Native Chrome & Auto Arena Scorecard (Obscura Deprecated)"
        if obscura_deprecated
        else "# Obscura vs. Native Chrome Head-to-Head Scorecard (L5-01)"
    )
    verdict_line = (
        f"- **Obscura Mode**: `deprecated (--without-obscura)` | "
        f"**Verdict**: **`{gv['verdict']}`**"
        if obscura_deprecated
        else f"- **Graduation Verdict (`browser` vs `obscura`)**: **`{gv['verdict']}`**"
    )
    lines: list[str] = [
        title,
        "",
        (
            f"- **Mode**: `{report['mode']}` | **Measured**: `{report['measured_at']}` | "
            f"**Targets**: {report['targets_count']} | **Concurrency**: {concurrency}"
        ),
        (
            f"- **Yield Definition**: `HTTP 200` AND `non-bot-wall` AND `non-soft-404` AND "
            f"`>= {report['min_meaningful_chars']} meaningful chars`"
        ),
        verdict_line,
    ]
    deltas = gv.get("deltas") or {}
    if deltas:
        yd = deltas.get("yield_delta_pp")
        pd = deltas.get("p95_delta_s")
        rd = deltas.get("peak_rss_delta_mib")
        lines.append(
            f"- **Native vs Obscura Deltas**: Yield `{yd:+.2f} pp` | "
            f"P95 `{pd:+.3f}s` | Peak RSS `{rd:+.2f} MiB`"
            if yd is not None and pd is not None and rd is not None
            else f"- **Failed Gates**: `{', '.join(gv.get('failed_gates') or []) or 'none'}`"
        )
    if gv.get("failed_gates"):
        lines.append(f"- **Blocking Gates**: `{', '.join(gv['failed_gates'])}`")

    lines.extend(
        [
            "",
            "## Backend Summary",
            "",
            "| Backend | Effective Yield | Bot Walls | P50 (s) | P95 (s) | Peak RSS (MiB) | Median Chars |",
            "|---|---:|---:|---:|---:|---:|---:|",
        ]
    )
    for b in backends:
        s = report["per_backend"][b]
        n = s["available_trials"]
        y = s["effective_yield_count"]
        pct = f"{s['effective_yield_rate'] * 100.0:.1f}%" if n else "N/A"
        p50 = f"{s['p50_s']:.3f}" if s["p50_s"] is not None else "-"
        p95 = f"{s['p95_s']:.3f}" if s["p95_s"] is not None else "-"
        rss = f"{s['peak_rss_mib']:.1f}" if s["peak_rss_mib"] is not None else "-"
        lines.append(
            f"| `{b}` | {y}/{n} ({pct}) | {s['bot_wall_count']} | {p50} | {p95} | {rss} | {s['median_chars']:,} |"
        )

    per_cat_grad = report.get("per_category_graduation") or {}
    if obscura_deprecated:
        lines.extend(
            [
                "",
                "## Category Yield & Graduation Breakdown",
                "",
                "| Category | " + " | ".join(f"`{b}`" for b in backends) + " |",
                "|---|" + "|".join(["---:"] * len(backends)) + "|",
            ]
        )
        for cat, bmap in report["per_category"].items():
            cells = []
            for b in backends:
                cs = bmap[b]
                n = cs["available_trials"]
                y = cs["effective_yield_count"]
                cells.append(f"{y}/{n} ({cs['effective_yield_rate'] * 100.0:.0f}%)" if n else "N/A")
            lines.append(f"| `{cat}` | " + " | ".join(cells) + " |")
    else:
        lines.extend(
            [
                "",
                "## Category Yield & Graduation Breakdown",
                "",
                "| Category | "
                + " | ".join(f"`{b}`" for b in backends)
                + " | `browser` vs `obscura` | Deltas (Yield / P95 / RSS) |",
                "|---|" + "|".join(["---:"] * len(backends)) + "|---|---|",
            ]
        )
        for cat, bmap in report["per_category"].items():
            cells = []
            for b in backends:
                cs = bmap[b]
                n = cs["available_trials"]
                y = cs["effective_yield_count"]
                cells.append(f"{y}/{n} ({cs['effective_yield_rate'] * 100.0:.0f}%)" if n else "N/A")
            cg = per_cat_grad.get(cat) or {}
            c_verdict = cg.get("verdict", "INSUFFICIENT_DATA")
            cd = cg.get("deltas") or {}
            if (
                cd.get("yield_delta_pp") is not None
                and cd.get("p95_delta_s") is not None
                and cd.get("peak_rss_delta_mib") is not None
            ):
                delta_str = (
                    f"{cd['yield_delta_pp']:+.1f}pp / {cd['p95_delta_s']:+.2f}s / "
                    f"{cd['peak_rss_delta_mib']:+.1f}MiB"
                )
            else:
                delta_str = "-"
            lines.append(f"| `{cat}` | " + " | ".join(cells) + f" | `{c_verdict}` | {delta_str} |")

    lines.extend(
        [
            "",
            "## Failure Taxonomy",
            "",
            "| Backend | " + " | ".join(f"`{k}`" for k in FAILURE_TAXONOMY) + " | Total Failures |",
            "|---|" + "|".join(["---:"] * (len(FAILURE_TAXONOMY) + 1)) + "|",
        ]
    )
    for b in backends:
        tax = report["per_backend"][b].get("failure_taxonomy") or {k: 0 for k in FAILURE_TAXONOMY}
        total_fail = sum(int(tax.get(k, 0)) for k in FAILURE_TAXONOMY)
        cells = [str(int(tax.get(k, 0))) for k in FAILURE_TAXONOMY]
        lines.append(f"| `{b}` | " + " | ".join(cells) + f" | {total_fail} |")

    diagnostics = report.get("failure_diagnostics")
    if diagnostics is None:
        raw_trials = report.get("trials") or []
        diagnostics = [
            {
                "target_id": t["target_id"],
                "category": t["category"],
                "backend": t["backend"],
                "failure_bucket": t.get("failure_category") or "http_error",
                "http_status_reason": (
                    f"{t['http_status']} / {t.get('failure_reason') or t.get('error_message') or 'unknown'}"
                    if t.get("http_status") is not None
                    else f"- / {t.get('failure_reason') or t.get('error_message') or 'unknown'}"
                ),
                "elapsed_ms": int(round(float(t.get("elapsed_s") or 0.0) * 1000.0)),
            }
            for t in raw_trials
            if not t.get("effective_yield")
        ]

    lines.extend(["", "## Failure Diagnostics", ""])
    if diagnostics:
        lines.extend(
            [
                "| Target ID | Category | Backend | Failure Bucket | HTTP Status / Reason | Elapsed (ms) |",
                "|---|---|---|---|---|---:|",
            ]
        )
        for row in diagnostics:
            tid = _sanitize_md_cell(str(row["target_id"]))
            cat = _sanitize_md_cell(str(row["category"]))
            bname = _sanitize_md_cell(str(row["backend"]))
            bucket = _sanitize_md_cell(str(row["failure_bucket"]))
            status_reason = _sanitize_md_cell(str(row["http_status_reason"]))
            elapsed_ms = int(row["elapsed_ms"])
            lines.append(
                f"| `{tid}` | `{cat}` | `{bname}` | `{bucket}` | `{status_reason}` | {elapsed_ms:,} |"
            )
    else:
        lines.append("_No failing targets._")

    lines.append("")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Loop 5 Obscura vs. Native Chrome Head-to-Head Arena")
    mode = p.add_mutually_exclusive_group()
    mode.add_argument("--offline-mock", action="store_true", help="Run deterministic offline mock simulation")
    mode.add_argument("--live", action="store_true", help="Run live requests against target URLs")
    p.add_argument(
        "--mock-scenario",
        choices=("baseline", "graduated"),
        default="baseline",
        help="Offline mock scenario (default: baseline)",
    )
    p.add_argument("--targets", type=Path, default=DEFAULT_TARGETS_PATH, help="Path to loop4_targets.toml")
    p.add_argument("--bin", dest="binary", default=None, help="Path to rscr / rustscrapling binary")
    p.add_argument("--chrome-path", default=None, help="Explicit Native Chrome/Chromium executable path")
    p.add_argument("--obscura-path", default=None, help="Explicit Obscura executable path")
    p.add_argument("--lightpanda-path", default=None, help="Explicit Lightpanda executable path")
    p.add_argument(
        "--backends",
        default=",".join(ALL_BACKENDS),
        help="Comma-separated backends to run (default: http,auto,browser,obscura; optional: lightpanda)",
    )
    p.add_argument(
        "--without-obscura",
        action="store_true",
        help="Obscura-deprecation mode: evaluate native backends (http,auto,browser) without Obscura",
    )
    p.add_argument(
        "--with-lightpanda",
        action="store_true",
        help="Include optional Lightpanda backend comparison slot (marks unavailable if not installed)",
    )
    p.add_argument(
        "--category",
        action="append",
        default=[],
        help="Filter by category (repeatable or comma-separated)",
    )
    p.add_argument("--categories", default="", help="Optional comma-separated category filter")
    p.add_argument("--ids", default="", help="Optional comma-separated target ID filter")
    p.add_argument("--limit", type=int, default=None, help="Limit number of targets")
    p.add_argument("--timeout", type=int, default=None, help="Override per-target timeout (seconds)")
    p.add_argument(
        "--concurrency",
        type=int,
        default=1,
        help="Concurrent trial workers (default: 1 for accurate RSS; use 2-4 for faster wall-clock runs)",
    )
    p.add_argument(
        "--min-chars",
        type=int,
        default=DEFAULT_MIN_MEANINGFUL_CHARS,
        help="Minimum meaningful characters for Effective Primary Source Yield (default: 500)",
    )
    p.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path")
    p.add_argument("--md-out", type=Path, default=None, help="Optional Markdown scorecard output path")
    return p.parse_args(argv)


def _merge_category_filters(category_flags: list[str], categories_csv: str) -> list[str] | None:
    merged: list[str] = []
    for raw in list(category_flags) + ([categories_csv] if categories_csv else []):
        for part in raw.split(","):
            val = part.strip()
            if val and val not in merged:
                merged.append(val)
    return merged or None


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.concurrency < 1:
        print(f"--concurrency must be >= 1 (got {args.concurrency})", file=sys.stderr)
        return 2
    live_mode = bool(args.live)
    backends = [b.strip() for b in args.backends.split(",") if b.strip()]
    for b in backends:
        if b not in SUPPORTED_BACKENDS:
            print(f"Unsupported backend: {b} (expected one of {SUPPORTED_BACKENDS})", file=sys.stderr)
            return 2
    if args.without_obscura:
        backends = [b for b in backends if b != "obscura"]
        if not backends:
            print("No backends left after applying --without-obscura", file=sys.stderr)
            return 2
    if args.with_lightpanda and "lightpanda" not in backends:
        backends.append("lightpanda")
    obscura_deprecated = bool(args.without_obscura) or ("obscura" not in backends)

    categories = _merge_category_filters(args.category, args.categories)
    ids = [i.strip() for i in args.ids.split(",") if i.strip()] or None
    targets, _ = load_targets(args.targets, categories=categories, ids=ids, limit=args.limit)

    trials: list[TrialResult] = []
    binary_used: str | None = None

    work_items = [(target, backend) for target in targets for backend in backends]

    if live_mode:
        binary_used = discover_binary(args.binary)
        doctor_paths = probe_doctor_browsers(binary_used)
        chrome_path = discover_chrome_path(args.chrome_path, doctor_paths["chrome"])
        obscura_path = (
            None
            if obscura_deprecated
            else discover_obscura_path(args.obscura_path, doctor_paths["obscura"])
        )
        lightpanda_path = (
            discover_lightpanda_path(args.lightpanda_path, doctor_paths.get("lightpanda"))
            if "lightpanda" in backends
            else None
        )

        def _exec_live(item: tuple[ArenaTarget, str]) -> TrialResult:
            target, backend = item
            return run_live_trial(
                binary=binary_used or "rscr",
                backend=backend,
                target=target,
                timeout_override=args.timeout,
                chrome_path=chrome_path,
                obscura_path=obscura_path,
                min_meaningful_chars=args.min_chars,
                lightpanda_path=lightpanda_path,
            )

        if args.concurrency > 1 and len(work_items) > 1:
            with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
                trials = list(pool.map(_exec_live, work_items))
        else:
            trials = [_exec_live(item) for item in work_items]
    else:
        lightpanda_available = bool(args.lightpanda_path) or (
            discover_lightpanda_path(None, None) is not None
        )

        def _exec_mock(item: tuple[ArenaTarget, str]) -> TrialResult:
            target, backend = item
            return run_mock_trial(
                backend=backend,
                target=target,
                scenario=args.mock_scenario,
                min_meaningful_chars=args.min_chars,
                lightpanda_available=lightpanda_available,
            )

        if args.concurrency > 1 and len(work_items) > 1:
            with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
                trials = list(pool.map(_exec_mock, work_items))
        else:
            trials = [_exec_mock(item) for item in work_items]

    report = summarize_arena(
        trials,
        backends=backends,
        mode="live" if live_mode else f"offline-mock:{args.mock_scenario}",
        binary=binary_used,
        min_meaningful_chars=args.min_chars,
        concurrency=args.concurrency,
        obscura_deprecated=obscura_deprecated,
    )
    md = render_markdown_scorecard(report)

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")

    print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
