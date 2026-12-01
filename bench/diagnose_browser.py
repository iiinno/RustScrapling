#!/usr/bin/env python3
"""One-off browser navigation diagnostics for G-04 investigations.

Fetches one or more URLs through the same MCP executor the corpus benchmark
uses and prints the navigation result, Navigation Timing's own view and the
captured network records. No page body or cookie is printed: only status,
resource type and the redacted URL.

  python3 bench/diagnose_browser.py --rust target/release/rustscrapling \\
      --chrome /usr/bin/google-chrome --urls https://github.com/...

`--obscura PATH` (or RUSTSCRAPLING_OBSCURA_PATH) adds an Obscura pass; with
both configured, each URL is examined on Chrome and then on Obscura.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

from compare_corpus import McpProcess, ObscuraServer  # noqa: E402

NAVIGATION_TIMING = (
    "(() => { const entry = performance.getEntriesByType('navigation')[0];"
    " return {status: entry ? entry.responseStatus : null,"
    " url: entry ? entry.name : location.href, type: entry ? entry.type : null,"
    " readyState: document.readyState,"
    " textLength: (document.body && document.body.innerText || '').length,"
    " htmlLength: document.documentElement ? document.documentElement.outerHTML.length : 0,"
    " resources: performance.getEntriesByType('resource').length}; })()"
)

SETTLE_PROBE = (
    "(() => ({title: document.title,"
    " textLength: (document.body && document.body.innerText || '').length,"
    " htmlLength: document.documentElement ? document.documentElement.outerHTML.length : 0,"
    " url: location.href, readyState: document.readyState}))()"
)


def diagnose(binary: str, open_args: dict, url: str, timeout: float,
             trace: bool = False, settle_until: float = 0.0) -> dict:
    result: dict = {"url": url, "backend": "obscura" if "cdp_url" in open_args else "chrome"}
    with McpProcess(binary, timeout + 30) as mcp:
        mcp.initialize()
        opened = mcp.call("browser_open", {"session_id": "diag", **open_args}, timeout=60)
        if (opened.get("result") or {}).get("isError"):
            result["open_error"] = (opened.get("result") or {}).get("content")
            return result
        fetched = mcp.call("browser_fetch", {
            "session_id": "diag", "url": url, "extraction_type": "text",
            "main_content_only": False, "timeout": int(timeout * 1000),
        }, timeout=timeout + 60)
        fetched_result = fetched.get("result") or {}
        structured = fetched_result.get("structuredContent") or {}
        result["is_error"] = bool(fetched_result.get("isError"))
        result["status"] = structured.get("status")
        result["final_url"] = structured.get("url")
        result["text_chars"] = sum(
            len(chunk) for chunk in structured.get("content") or [] if isinstance(chunk, str))
        if result["is_error"]:
            result["error"] = fetched_result.get("content")
        timing = mcp.call("browser_evaluate", {
            "session_id": "diag", "expression": NAVIGATION_TIMING}, timeout=30)
        timing_result = timing.get("result") or {}
        blocks = timing_result.get("content") or []
        timing_text = blocks[0].get("text") if blocks and isinstance(blocks[0], dict) else None
        try:
            result["navigation_timing"] = json.loads(timing_text)
        except (TypeError, ValueError):
            result["navigation_timing"] = timing_text
        network = mcp.call("browser_network_requests", {
            "session_id": "diag", "include_static": True, "limit": 200}, timeout=30)
        requests = ((network.get("result") or {}).get("structuredContent") or {}).get("requests")
        if requests:
            interesting = [
                {"type": item.get("resource_type"), "status": item.get("status"),
                 "url": (item.get("url") or "")[:160]}
                for item in requests
                if item.get("resource_type") in {"document", "fetch", "xhr"}
                or (item.get("status") or 0) >= 400
            ]
            result["requests"] = interesting[:60]
            result["request_count"] = len(requests)
        else:
            result["network_error"] = (network.get("result") or {}).get("content")
        if settle_until > 0:
            # Whether a challenge page replaces itself if we just wait. Polls
            # the already-open page; no new navigation, no body text printed.
            series = []
            started = time.monotonic()
            while True:
                probe = mcp.call("browser_evaluate", {
                    "session_id": "diag", "expression": SETTLE_PROBE}, timeout=30)
                blocks = (probe.get("result") or {}).get("content") or []
                snapshot = {"t": round(time.monotonic() - started, 1)}
                try:
                    snapshot.update(json.loads(blocks[0].get("text")))
                except (TypeError, ValueError, IndexError, AttributeError):
                    snapshot["probe_error"] = blocks[0].get("text") if blocks else None
                series.append(snapshot)
                if time.monotonic() - started >= settle_until:
                    break
                time.sleep(2.0)
            result["settle"] = series
        try:
            mcp.call("close_session", {"session_id": "diag"}, timeout=10)
        except TimeoutError:
            pass
    if trace:
        # CDP method names, ids and elapsed times only; the transport never
        # prints request headers, bodies or cookies.
        result["cdp_trace"] = [line for line in mcp.errors if line.startswith("CDP ")][-400:]
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--rust", required=True)
    parser.add_argument("--urls", required=True, help="comma-separated URLs")
    parser.add_argument("--chrome", default="/usr/bin/google-chrome",
                        help="Chrome/Chromium executable; examined before Obscura when both are "
                             "available (pass --no-chrome to skip it)")
    parser.add_argument("--no-chrome", action="store_true", help="skip the Chrome pass")
    parser.add_argument("--obscura", default=os.environ.get("RUSTSCRAPLING_OBSCURA_PATH"),
                        help="Obscura executable (default: RUSTSCRAPLING_OBSCURA_PATH)")
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--trace", action="store_true",
                        help="also print the CDP command/event timeline (method names and "
                             "timings only) from RUSTSCRAPLING_TRACE_CDP_METHODS")
    parser.add_argument("--settle-until", type=float, default=0.0,
                        help="after the fetch, poll the open page every 2s up to this many "
                             "seconds (title/text length/url), to see if a challenge page "
                             "replaces itself when we just wait")
    args = parser.parse_args()
    urls = [url.strip() for url in args.urls.split(",") if url.strip()]
    if args.trace:
        os.environ["RUSTSCRAPLING_TRACE_CDP_METHODS"] = "1"
    # Examine every configured backend, one JSON line per (backend, URL). The
    # `backend` field names the engine; `RUSTSCRAPLING_OBSCURA_PATH` alone used
    # to make a "Chrome" invocation silently diagnose Obscura instead.
    chrome = None if args.no_chrome else args.chrome
    if chrome and not pathlib.Path(chrome).is_file():
        chrome = None
    if not chrome and not args.obscura:
        print("no browser to examine: pass --chrome or --obscura", file=sys.stderr)
        return 2
    for url in urls:
        if chrome:
            print(json.dumps(diagnose(args.rust, {"executable_path": chrome}, url,
                                      args.timeout, args.trace, args.settle_until),
                             ensure_ascii=False))
        if args.obscura:
            with ObscuraServer(args.obscura) as server:
                print(json.dumps(diagnose(args.rust, {"cdp_url": server.endpoint}, url,
                                          args.timeout, args.trace, args.settle_until),
                                 ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
