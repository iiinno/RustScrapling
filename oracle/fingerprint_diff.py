#!/usr/bin/env python3
"""Obscura vs Chrome fingerprint comparison harness and regression diff engine.

Supports three modes:
1. Live collection via `rustscrapling mcp` against a localhost probe page:
     python3 oracle/fingerprint_diff.py \\
       --rust target/debug/rustscrapling \\
       --chrome /path/to/chrome \\
       --obscura /path/to/obscura \\
       --out report.json [--baseline baseline.json] [--fail-on-regression]

2. Offline diff from two collected JSON snapshots:
     python3 oracle/fingerprint_diff.py \\
       --chrome-json chrome.json --obscura-json obscura.json \\
       --out report.json [--baseline baseline.json] [--fail-on-regression]

3. Regression check of an existing diff report against a baseline report:
     python3 oracle/fingerprint_diff.py \\
       --report report.json --baseline baseline.json --fail-on-regression
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import pathlib
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

SCHEMA_VERSION = 1
STATUS_MATCH = "match"
STATUS_MISMATCH = "mismatch"
STATUS_OBSCURA_MISSING = "obscura_missing"

_STATUS_SEVERITY = {
    STATUS_MATCH: 0,
    STATUS_MISMATCH: 1,
    STATUS_OBSCURA_MISSING: 2,
}

_MISSING = object()
PROBE_HTML_PATH = pathlib.Path(__file__).resolve().with_name("fingerprint_probe.html")


def _strict_equal(left: Any, right: Any) -> bool:
    """Compare JSON-like values without treating bools as ints (True != 1)."""
    if isinstance(left, bool) or isinstance(right, bool):
        return type(left) is type(right) and left == right
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(
            _strict_equal(a, b) for a, b in zip(left, right)
        )
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(
            _strict_equal(left[k], right[k]) for k in left
        )
    return left == right


def flatten_surfaces(snapshot: dict[str, Any]) -> dict[str, Any]:
    """Flatten a probe snapshot into dotted surface keys.

    Accepts either a full probe payload (`{"surfaces": {...}}`) or a raw mapping
    of categories to surface values. Lists and scalar values stay as leaves.
    """
    root = snapshot.get("surfaces") if isinstance(snapshot.get("surfaces"), dict) else snapshot
    if not isinstance(root, dict):
        raise ValueError("Snapshot must be a JSON object")

    flat: dict[str, Any] = {}

    def walk(prefix: str, value: Any) -> None:
        if isinstance(value, dict):
            if not value:
                flat[prefix] = {}
                return
            for key in sorted(value.keys()):
                child = f"{prefix}.{key}" if prefix else str(key)
                walk(child, value[key])
        else:
            flat[prefix] = value

    walk("", root)
    return flat


def classify_surface(chrome_value: Any, obscura_value: Any) -> str:
    """Classify a single surface comparison into match, mismatch, or obscura_missing."""
    if obscura_value is _MISSING:
        return STATUS_OBSCURA_MISSING
    if chrome_value is _MISSING:
        return STATUS_MISMATCH
    if chrome_value is not None and obscura_value is None:
        return STATUS_OBSCURA_MISSING
    if _strict_equal(chrome_value, obscura_value):
        return STATUS_MATCH
    return STATUS_MISMATCH


def diff_fingerprints(
    chrome_snapshot: dict[str, Any],
    obscura_snapshot: dict[str, Any],
    *,
    metadata: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Compare Chrome and Obscura fingerprint snapshots into a structured diff report."""
    chrome_flat = flatten_surfaces(chrome_snapshot)
    obscura_flat = flatten_surfaces(obscura_snapshot)

    all_keys = sorted(set(chrome_flat.keys()) | set(obscura_flat.keys()))
    surfaces: dict[str, dict[str, Any]] = {}
    counts = {STATUS_MATCH: 0, STATUS_MISMATCH: 0, STATUS_OBSCURA_MISSING: 0}
    by_category: dict[str, dict[str, int]] = {}

    for key in all_keys:
        chrome_val = chrome_flat.get(key, _MISSING)
        obscura_val = obscura_flat.get(key, _MISSING)
        status = classify_surface(chrome_val, obscura_val)
        category = key.split(".", 1)[0] if "." in key else "general"

        counts[status] += 1
        cat_counts = by_category.setdefault(
            category,
            {
                "total": 0,
                STATUS_MATCH: 0,
                STATUS_MISMATCH: 0,
                STATUS_OBSCURA_MISSING: 0,
            },
        )
        cat_counts["total"] += 1
        cat_counts[status] += 1

        surfaces[key] = {
            "category": category,
            "status": status,
            "chrome": None if chrome_val is _MISSING else chrome_val,
            "obscura": None if obscura_val is _MISSING else obscura_val,
            "chrome_present": chrome_val is not _MISSING,
            "obscura_present": obscura_val is not _MISSING,
        }

    total = len(all_keys)
    match_rate = round(counts[STATUS_MATCH] / total, 4) if total else 1.0

    return {
        "schema_version": SCHEMA_VERSION,
        "metadata": dict(metadata) if metadata else {},
        "summary": {
            "total": total,
            STATUS_MATCH: counts[STATUS_MATCH],
            STATUS_MISMATCH: counts[STATUS_MISMATCH],
            STATUS_OBSCURA_MISSING: counts[STATUS_OBSCURA_MISSING],
            "match_rate": match_rate,
        },
        "by_category": dict(sorted(by_category.items())),
        "surfaces": surfaces,
    }


def detect_regressions(
    current_report: dict[str, Any],
    baseline_report: dict[str, Any],
) -> dict[str, Any]:
    """Compare a current diff report against a baseline diff report for regressions."""
    curr_surfaces = current_report.get("surfaces") or {}
    base_surfaces = baseline_report.get("surfaces") or {}

    regressions: list[dict[str, Any]] = []
    improvements: list[dict[str, Any]] = []
    removed_surfaces: list[str] = []

    for key in sorted(curr_surfaces.keys()):
        curr_entry = curr_surfaces[key]
        curr_status = curr_entry["status"]
        category = curr_entry.get("category") or (key.split(".", 1)[0] if "." in key else "general")

        if key not in base_surfaces:
            if curr_status != STATUS_MATCH:
                regressions.append(
                    {
                        "surface": key,
                        "category": category,
                        "reason": "new_diff",
                        "baseline_status": None,
                        "current_status": curr_status,
                        "chrome": curr_entry.get("chrome"),
                        "obscura": curr_entry.get("obscura"),
                    }
                )
            continue

        base_status = base_surfaces[key]["status"]
        curr_sev = _STATUS_SEVERITY.get(curr_status, 2)
        base_sev = _STATUS_SEVERITY.get(base_status, 2)

        if curr_sev > base_sev:
            regressions.append(
                {
                    "surface": key,
                    "category": category,
                    "reason": "degraded",
                    "baseline_status": base_status,
                    "current_status": curr_status,
                    "chrome": curr_entry.get("chrome"),
                    "obscura": curr_entry.get("obscura"),
                }
            )
        elif curr_sev < base_sev:
            improvements.append(
                {
                    "surface": key,
                    "category": category,
                    "baseline_status": base_status,
                    "current_status": curr_status,
                    "chrome": curr_entry.get("chrome"),
                    "obscura": curr_entry.get("obscura"),
                }
            )

    for key in sorted(base_surfaces.keys()):
        if key not in curr_surfaces:
            removed_surfaces.append(key)

    curr_summary = current_report.get("summary") or {}
    base_summary = baseline_report.get("summary") or {}

    return {
        "has_regression": len(regressions) > 0,
        "summary": {
            "regression_count": len(regressions),
            "improvement_count": len(improvements),
            "removed_count": len(removed_surfaces),
            "delta_match": int(curr_summary.get(STATUS_MATCH, 0))
            - int(base_summary.get(STATUS_MATCH, 0)),
            "delta_mismatch": int(curr_summary.get(STATUS_MISMATCH, 0))
            - int(base_summary.get(STATUS_MISMATCH, 0)),
            "delta_obscura_missing": int(curr_summary.get(STATUS_OBSCURA_MISSING, 0))
            - int(base_summary.get(STATUS_OBSCURA_MISSING, 0)),
        },
        "regressions": regressions,
        "improvements": improvements,
        "removed_surfaces": removed_surfaces,
    }


def render_markdown(report: dict[str, Any]) -> str:
    """Render a concise Markdown summary suitable for CI step summaries or issues."""
    summary = report.get("summary") or {}
    lines = [
        "## Obscura vs Chrome Fingerprint Diff",
        "",
        f"- Total surfaces: **{summary.get('total', 0)}**",
        f"- Match: **{summary.get(STATUS_MATCH, 0)}** ({summary.get('match_rate', 0.0) * 100:.1f}%)",
        f"- Mismatch: **{summary.get(STATUS_MISMATCH, 0)}**",
        f"- Obscura missing: **{summary.get(STATUS_OBSCURA_MISSING, 0)}**",
        "",
        "| Category | Total | Match | Mismatch | Obscura Missing |",
        "| --- | ---: | ---: | ---: | ---: |",
    ]
    for category, counts in sorted((report.get("by_category") or {}).items()):
        lines.append(
            f"| `{category}` | {counts['total']} | {counts[STATUS_MATCH]} "
            f"| {counts[STATUS_MISMATCH]} | {counts[STATUS_OBSCURA_MISSING]} |"
        )

    non_matching = [
        (key, item)
        for key, item in sorted((report.get("surfaces") or {}).items())
        if item.get("status") != STATUS_MATCH
    ]
    if non_matching:
        lines.extend(
            [
                "",
                "### Differences",
                "",
                "| Surface | Status | Chrome | Obscura |",
                "| --- | --- | --- | --- |",
            ]
        )
        for key, item in non_matching:
            chrome_repr = json.dumps(item.get("chrome"), ensure_ascii=False)[:80]
            obscura_repr = json.dumps(item.get("obscura"), ensure_ascii=False)[:80]
            lines.append(
                f"| `{key}` | `{item['status']}` | `{chrome_repr}` | `{obscura_repr}` |"
            )

    regression = report.get("regression")
    if isinstance(regression, dict):
        reg_summary = regression.get("summary") or {}
        lines.extend(
            [
                "",
                "### Baseline Regression Check",
                "",
                f"- Has regression: **{regression.get('has_regression', False)}**",
                f"- Regressions: **{reg_summary.get('regression_count', 0)}**",
                f"- Improvements: **{reg_summary.get('improvement_count', 0)}**",
            ]
        )
        for item in regression.get("regressions") or []:
            lines.append(
                f"- `{item['surface']}`: `{item.get('baseline_status')}` -> `{item['current_status']}` ({item['reason']})"
            )

    return "\n".join(lines) + "\n"


class _QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


class ProbeServer:
    """Serve `oracle/fingerprint_probe.html` on loopback 127.0.0.1:0."""

    def __init__(self, directory: pathlib.Path):
        self.directory = directory
        self.server: http.server.ThreadingHTTPServer | None = None
        self.thread: threading.Thread | None = None
        self.url: str = ""

    def __enter__(self) -> "ProbeServer":
        handler = functools.partial(_QuietHandler, directory=str(self.directory))
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = self.server.server_address[1]
        self.url = f"http://127.0.0.1:{port}/{PROBE_HTML_PATH.name}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        return self

    def __exit__(self, *_: object) -> None:
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None
        if self.thread is not None:
            self.thread.join(timeout=5)
            self.thread = None


class ObscuraServer:
    """Run `obscura serve` on a loopback port and read its ready file."""

    def __init__(self, executable: str):
        self.executable = executable
        self.directory = tempfile.mkdtemp(prefix="rs-fp-obscura-")
        self.process: subprocess.Popen[str] | None = None
        self.endpoint: str | None = None
        self.version = ""

    def __enter__(self) -> "ObscuraServer":
        storage = pathlib.Path(self.directory) / "storage"
        storage.mkdir()
        ready = pathlib.Path(self.directory) / "ready.json"
        argv = [
            self.executable,
            "--stealth",
            "--allow-private-network",
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--quiet",
            "--storage-dir",
            str(storage),
            "--ready-file",
            str(ready),
        ]
        try:
            described = subprocess.run(
                [self.executable, "--version"],
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.version = (described.stdout or described.stderr).strip()[:120]
        except (OSError, subprocess.SubprocessError):
            self.version = ""

        self.process = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                payload = json.loads(ready.read_text(encoding="utf-8"))
                port = int(payload["port"])
                path = payload.get("websocket_path", "/devtools/browser")
                if port and path.startswith("/devtools/browser"):
                    self.endpoint = f"ws://127.0.0.1:{port}{path}"
                    return self
            except (OSError, ValueError, KeyError, TypeError):
                pass
            if self.process.poll() is not None:
                break
            time.sleep(0.1)
        self.__exit__(None, None, None)
        raise RuntimeError(f"Obscura did not publish a ready file (version {self.version!r})")

    def __exit__(self, *_: object) -> None:
        if self.process is not None and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        self.process = None
        shutil.rmtree(self.directory, ignore_errors=True)


class McpClient:
    """Minimal newline-delimited stdio MCP client for `rustscrapling mcp`."""

    def __init__(self, binary: str, timeout: float):
        self.timeout = timeout
        self.process = subprocess.Popen(
            [binary, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.messages: queue.Queue[dict[str, Any]] = queue.Queue()
        self.errors: list[str] = []
        self.next_id = 1
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        assert self.process.stdout is not None
        for line in self.process.stdout:
            try:
                self.messages.put(json.loads(line))
            except ValueError:
                continue

    def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        for line in self.process.stderr:
            self.errors.append(line.rstrip())
            if len(self.errors) > 500:
                self.errors.pop(0)

    def _send(self, message: dict[str, Any]) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def _await(self, request_id: int, timeout: float | None = None) -> dict[str, Any]:
        deadline = time.monotonic() + (self.timeout if timeout is None else timeout)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"MCP request {request_id} timed out")
            try:
                msg = self.messages.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError(f"MCP request {request_id} timed out") from None
            if msg.get("id") == request_id:
                return msg

    def initialize(self) -> None:
        req_id = self.next_id
        self.next_id += 1
        self._send(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "fingerprint-diff", "version": "1"},
                },
            }
        )
        self._await(req_id, timeout=30)
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def call(
        self,
        name: str,
        arguments: dict[str, Any],
        timeout: float | None = None,
    ) -> dict[str, Any]:
        req_id = self.next_id
        self.next_id += 1
        self._send(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
        )
        return self._await(req_id, timeout=timeout)

    def __enter__(self) -> "McpClient":
        return self

    def __exit__(self, *_: object) -> None:
        if self.process.stdin is not None:
            try:
                self.process.stdin.close()
            except OSError:
                pass
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)


def _extract_eval_json(response: dict[str, Any]) -> Any:
    result = response.get("result") or {}
    if result.get("isError"):
        raise RuntimeError(f"browser_evaluate failed: {result.get('content')}")
    blocks = result.get("content") or []
    text = blocks[0].get("text") if blocks and isinstance(blocks[0], dict) else None
    if not isinstance(text, str):
        return None
    return json.loads(text)


def collect_via_mcp(
    rust_binary: str,
    probe_url: str,
    open_args: dict[str, Any],
    timeout: float = 45.0,
) -> dict[str, Any]:
    """Open a browser through `rustscrapling mcp`, load the probe URL, and return its report."""
    session_id = "fp-probe"
    with McpClient(rust_binary, timeout + 30) as mcp:
        mcp.initialize()
        opened = mcp.call("browser_open", {"session_id": session_id, **open_args}, timeout=60)
        if (opened.get("result") or {}).get("isError"):
            raise RuntimeError(f"browser_open failed: {(opened.get('result') or {}).get('content')}")
        try:
            fetched = mcp.call(
                "browser_fetch",
                {
                    "session_id": session_id,
                    "url": probe_url,
                    "extraction_type": "text",
                    "main_content_only": False,
                    "timeout": int(timeout * 1000),
                },
                timeout=timeout + 30,
            )
            if (fetched.get("result") or {}).get("isError"):
                raise RuntimeError(
                    f"browser_fetch failed: {(fetched.get('result') or {}).get('content')}"
                )
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                ready = _extract_eval_json(
                    mcp.call(
                        "browser_evaluate",
                        {
                            "session_id": session_id,
                            "expression": "Boolean(window.__FINGERPRINT_READY__)",
                        },
                        timeout=20,
                    )
                )
                if ready is True:
                    payload = _extract_eval_json(
                        mcp.call(
                            "browser_evaluate",
                            {
                                "session_id": session_id,
                                "expression": "window.__FINGERPRINT_REPORT__",
                            },
                            timeout=20,
                        )
                    )
                    if isinstance(payload, dict):
                        return payload
                time.sleep(0.25)
            raise TimeoutError("Fingerprint probe did not finish before timeout")
        finally:
            try:
                mcp.call("close_session", {"session_id": session_id}, timeout=10)
            except (TimeoutError, OSError):
                pass


def _binary_version(executable: str) -> str:
    try:
        proc = subprocess.run([executable, "--version"], capture_output=True, text=True, timeout=20)
        return (proc.stdout or proc.stderr).strip()[:120]
    except (OSError, subprocess.SubprocessError):
        return ""


def collect_live_snapshots(
    rust_binary: str,
    chrome_binary: str,
    obscura_binary: str,
    *,
    timeout: float = 45.0,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    """Collect Chrome and Obscura snapshots from the local probe page."""
    with ProbeServer(PROBE_HTML_PATH.parent) as server:
        chrome_snapshot = collect_via_mcp(
            rust_binary,
            server.url,
            {"executable_path": chrome_binary, "headless": True},
            timeout=timeout,
        )
        with ObscuraServer(obscura_binary) as obscura:
            assert obscura.endpoint is not None
            obscura_snapshot = collect_via_mcp(
                rust_binary,
                server.url,
                {"cdp_url": obscura.endpoint},
                timeout=timeout,
            )
            metadata = {
                "chrome_version": _binary_version(chrome_binary),
                "obscura_version": obscura.version or _binary_version(obscura_binary),
                "probe_html": PROBE_HTML_PATH.name,
            }
    return chrome_snapshot, obscura_snapshot, metadata


def _load_json(path: str) -> dict[str, Any]:
    return json.loads(pathlib.Path(path).read_text(encoding="utf-8"))


def _write_text(path: str, content: str) -> None:
    target = pathlib.Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Compare Obscura and Chrome browser fingerprints and detect regressions."
    )
    parser.add_argument("--rust", help="Path to rustscrapling binary (for live collection)")
    parser.add_argument("--chrome", help="Path to Chrome / Chrome for Testing binary")
    parser.add_argument("--obscura", help="Path to Obscura binary")
    parser.add_argument("--chrome-json", help="Path to pre-collected Chrome snapshot JSON")
    parser.add_argument("--obscura-json", help="Path to pre-collected Obscura snapshot JSON")
    parser.add_argument("--report", help="Existing diff report JSON to check against --baseline")
    parser.add_argument("--baseline", help="Optional baseline diff report JSON for regression detection")
    parser.add_argument("--out", help="Write structured JSON diff report to this path")
    parser.add_argument("--markdown-out", help="Write Markdown summary to this path")
    parser.add_argument("--save-chrome-json", help="Save raw Chrome snapshot JSON (live mode)")
    parser.add_argument("--save-obscura-json", help="Save raw Obscura snapshot JSON (live mode)")
    parser.add_argument("--timeout", type=float, default=45.0, help="Per-browser probe timeout in seconds")
    parser.add_argument(
        "--fail-on-regression",
        action="store_true",
        help="Exit with code 2 if regressions are detected against --baseline",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    if args.report:
        report = _load_json(args.report)
    elif args.chrome_json and args.obscura_json:
        chrome_snapshot = _load_json(args.chrome_json)
        obscura_snapshot = _load_json(args.obscura_json)
        report = diff_fingerprints(
            chrome_snapshot,
            obscura_snapshot,
            metadata={"mode": "offline_json"},
        )
    elif args.rust and args.chrome and args.obscura:
        chrome_snapshot, obscura_snapshot, metadata = collect_live_snapshots(
            args.rust,
            args.chrome,
            args.obscura,
            timeout=args.timeout,
        )
        if args.save_chrome_json:
            _write_text(args.save_chrome_json, json.dumps(chrome_snapshot, indent=2) + "\n")
        if args.save_obscura_json:
            _write_text(args.save_obscura_json, json.dumps(obscura_snapshot, indent=2) + "\n")
        metadata["mode"] = "live"
        report = diff_fingerprints(chrome_snapshot, obscura_snapshot, metadata=metadata)
    else:
        print(
            "Provide either (--rust, --chrome, --obscura), (--chrome-json, --obscura-json), or --report.",
            file=sys.stderr,
        )
        return 1

    if args.baseline:
        baseline = _load_json(args.baseline)
        report["regression"] = detect_regressions(report, baseline)

    serialized = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.out:
        _write_text(args.out, serialized)
    else:
        sys.stdout.write(serialized)

    if args.markdown_out:
        _write_text(args.markdown_out, render_markdown(report))

    if args.fail_on_regression and (report.get("regression") or {}).get("has_regression"):
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
