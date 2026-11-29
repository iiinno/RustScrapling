#!/usr/bin/env python3
"""Diagnose the static-mode 429 that only the Rust client sees.

Second run: keep the full TLS cipher/extension lists so the dependency-side
difference can be named instead of guessed.

The G-04 corpus records `https://flask.palletsprojects.com/...` as 429 for
RustScrapling and 200 for upstream Scrapling in one run out of two. The body is
16 characters (`error code: 1015`, Cloudflare's rate-limit page), so something
about the client, not the URL, trips the rule.

This probe separates the two candidate causes on one runner:

* exact sent headers, by pointing each client at a local echo server;
* the TLS/HTTP2 fingerprint, from `tls.peet.ws`;
* the live status of variants that keep one dimension fixed:
  Rust with and without browser headers (same TLS),
  curl_cffi with Chrome TLS and either its default headers or the header set
  the Rust client sends.

Nothing is published; the JSON goes to stdout and a CI artifact.
"""

from __future__ import annotations

import argparse
import http.server
import json
import pathlib
import subprocess
import tempfile
import threading
import time

from curl_cffi import requests as curl_requests

TARGET = "https://flask.palletsprojects.com/en/stable/quickstart/"

# The header set wreq-util's Chrome149 profile builds, in its insertion order,
# plus the referer the upstream `_headers_job` adds. Rendered on Linux the
# profile may pick another platform, so the echo step below is the authority.
WREQ_HEADERS = [
    ("sec-ch-ua", '"Chromium";v="149", "Not?A_Brand";v="24", "Google Chrome";v="149"'),
    ("sec-ch-ua-mobile", "?0"),
    ("sec-ch-ua-platform", '"macOS"'),
    ("upgrade-insecure-requests", "1"),
    (
        "user-agent",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 "
        "(KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
    ),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,"
        "image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    ),
    ("sec-fetch-site", "none"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-user", "?1"),
    ("sec-fetch-dest", "document"),
    ("accept-encoding", "gzip, deflate, br, zstd"),
    ("referer", "https://www.google.com/"),
    ("priority", "u=0, i"),
]

INTERESTING = ("server", "cf-ray", "retry-after", "cf-mitigated", "content-type")


class Recorder(http.server.BaseHTTPRequestHandler):
    records: list[dict] = []

    def do_GET(self) -> None:  # noqa: N802 - http.server API
        self.records.append(
            {
                "request_line": self.requestline,
                "headers": [[name, value] for name, value in self.headers.items()],
            }
        )
        body = b"ok"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: object) -> None:
        pass


def echo_server() -> tuple[http.server.ThreadingHTTPServer, str]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Recorder)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_address[1]}/echo"


def curl_session(default_headers: bool):
    return curl_requests.Session(
        impersonate="chrome", default_headers=default_headers, timeout=30
    )


def curl_attempt(url: str, headers: list[tuple[str, str]] | None, default_headers: bool) -> dict:
    started = time.monotonic()
    try:
        session = curl_session(default_headers)
        response = session.get(url, headers=dict(headers or []))
        return {
            "status": response.status_code,
            "seconds": round(time.monotonic() - started, 3),
            "body_prefix": response.text[:200],
            "headers": {
                name: response.headers.get(name) for name in INTERESTING if response.headers.get(name)
            },
        }
    except Exception as error:  # noqa: BLE001 - diagnostic output only
        return {"error": type(error).__name__, "message": str(error)[:300]}


def rust_attempt(binary: str, url: str, extra: list[str]) -> dict:
    with tempfile.TemporaryDirectory(prefix="rs-probe-") as directory:
        out = pathlib.Path(directory) / "page.txt"
        started = time.monotonic()
        result = subprocess.run(
            [binary, "extract", "get", url, str(out), "--timeout", "30", *extra],
            capture_output=True,
            text=True,
            timeout=120,
        )
        seconds = round(time.monotonic() - started, 3)
        lines = [line for line in result.stdout.splitlines() if line.strip()]
        try:
            receipt = json.loads(lines[-1])
        except (IndexError, ValueError):
            receipt = {"raw_stdout": result.stdout[-400:], "raw_stderr": result.stderr[-400:]}
        if "error" in receipt:
            return {"seconds": seconds, "returncode": result.returncode, "error": receipt["error"]}
        body = out.read_text(encoding="utf-8", errors="replace") if out.exists() else ""
        return {
            "status": receipt.get("status"),
            "seconds": seconds,
            "returncode": result.returncode,
            "body_prefix": body[:200],
            "headers": {
                name: dict(receipt.get("headers") or []).get(name)
                for name in INTERESTING
                if dict(receipt.get("headers") or []).get(name)
            },
        }


def upstream_attempt(python: str, source: str, url: str) -> dict:
    script = """
import json, sys
sys.path.insert(0, sys.argv[1])
from scrapling.fetchers import Fetcher
try:
    page = Fetcher.get(sys.argv[2], timeout=30)
    body = page.body[:200].decode("utf-8", "replace")
    wanted = ("server", "cf-ray", "retry-after", "cf-mitigated", "content-type")
    headers = {name: page.headers.get(name) for name in wanted if page.headers.get(name)}
    print(json.dumps({"status": page.status, "body_prefix": body, "headers": headers}))
except Exception as error:
    print(json.dumps({"error": type(error).__name__, "message": str(error)[:300]}))
"""
    started = time.monotonic()
    result = subprocess.run(
        [python, "-c", script, source, url],
        capture_output=True,
        text=True,
        timeout=120,
    )
    try:
        parsed = json.loads(result.stdout.strip().splitlines()[-1])
    except (IndexError, ValueError):
        parsed = {"error": "process", "message": result.stderr[-300:]}
    parsed["seconds"] = round(time.monotonic() - started, 3)
    return parsed


def peet_fingerprint(binary: str, python: str, source: str) -> dict:
    def summarize(data: dict) -> dict:
        tls = data.get("tls") or {}
        http2 = data.get("http2") or {}
        headers = []
        for frame in http2.get("sent_frames") or []:
            if frame.get("frame_type") == "HEADERS":
                headers = [line.split(":")[0] for line in frame.get("headers") or []]
        return {
            "ja3": tls.get("ja3_hash"),
            "ja4": tls.get("ja4"),
            "peetprint": tls.get("peetprint_hash"),
            "akamai_h2": http2.get("akamai_fingerprint_hash"),
            "cipher_count": len(tls.get("ciphers") or []),
            "ciphers": tls.get("ciphers"),
            "extension_count": len(tls.get("extensions") or []),
            "extensions": [entry.get("name") for entry in tls.get("extensions") or []],
            "header_order": headers,
            "sent_frames": http2.get("sent_frames"),
        }

    rust = subprocess.run(
        [
            binary,
            "get",
            "https://tls.peet.ws/api/all",
            "--impersonate",
            "chrome_149",
            "--format",
            "json",
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    try:
        document = json.loads(rust.stdout.strip().splitlines()[-1])
        rust_summary = summarize(json.loads(document["content"]["text"]))
    except Exception as error:  # noqa: BLE001
        rust_summary = {"error": str(error)[:300], "stdout": rust.stdout[-300:]}
    try:
        response = curl_requests.get(
            "https://tls.peet.ws/api/all", impersonate="chrome", timeout=30
        )
        upstream_summary = summarize(response.json())
    except Exception as error:  # noqa: BLE001
        upstream_summary = {"error": str(error)[:300]}
    return {"rust_chrome_149": rust_summary, "upstream_curl_cffi_chrome": upstream_summary}


def echo_headers(binary: str, python: str, source: str, echo_url: str) -> dict:
    with tempfile.TemporaryDirectory(prefix="rs-echo-") as directory:
        out = pathlib.Path(directory) / "page.txt"
        subprocess.run(
            [binary, "extract", "get", echo_url, str(out), "--timeout", "30"],
            capture_output=True,
            text=True,
            timeout=60,
        )
    rust_record = Recorder.records[-1] if Recorder.records else {}
    before_upstream = len(Recorder.records)

    upstream = subprocess.run(
        [
            python,
            "-c",
            "import sys; sys.path.insert(0, sys.argv[1]);"
            "from scrapling.fetchers import Fetcher; Fetcher.get(sys.argv[2], timeout=30)",
            source,
            echo_url,
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    upstream_record = Recorder.records[-1] if len(Recorder.records) > before_upstream else {}

    curl = curl_session(True)
    curl.get(echo_url)
    curl_record = Recorder.records[-1]
    return {
        "rust": rust_record,
        "upstream": upstream_record,
        "upstream_stderr": upstream.stderr[-200:],
        "curl_cffi_chrome": curl_record,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rust", required=True)
    parser.add_argument("--upstream-python", required=True)
    parser.add_argument("--upstream", default="upstream-scrapling")
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--pace", type=float, default=1.5)
    args = parser.parse_args()

    binary = str(pathlib.Path(args.rust).resolve())
    source = str(pathlib.Path(args.upstream).resolve())
    server, echo_url = echo_server()
    report: dict = {
        "target": TARGET,
        "echo_headers": echo_headers(binary, args.upstream_python, source, echo_url),
        "fingerprints": peet_fingerprint(binary, args.upstream_python, source),
        "trials": [],
    }
    server.shutdown()

    variants = [
        ("rust_default", lambda: rust_attempt(binary, TARGET, [])),
        ("rust_no_stealthy_headers", lambda: rust_attempt(binary, TARGET, ["--no-stealthy-headers"])),
        ("upstream", lambda: upstream_attempt(args.upstream_python, source, TARGET)),
        ("curl_chrome_default_headers", lambda: curl_attempt(TARGET, None, True)),
        ("curl_chrome_wreq_headers", lambda: curl_attempt(TARGET, WREQ_HEADERS, False)),
        (
            "curl_chrome_wreq_plus_accept_language",
            lambda: curl_attempt(
                TARGET,
                [*WREQ_HEADERS, ("accept-language", "en-US,en;q=0.9")],
                False,
            ),
        ),
        (
            "curl_chrome_wreq_plus_accept_language_cache_control",
            lambda: curl_attempt(
                TARGET,
                [
                    *WREQ_HEADERS,
                    ("accept-language", "en-US,en;q=0.9"),
                    ("cache-control", "max-age=0"),
                ],
                False,
            ),
        ),
    ]

    for trial in range(args.trials):
        offset = trial % len(variants)
        ordered = variants[offset:] + variants[:offset]
        for name, run in ordered:
            outcome = run()
            outcome["variant"] = name
            outcome["trial"] = trial + 1
            report["trials"].append(outcome)
            print(json.dumps(outcome, ensure_ascii=False), flush=True)
            time.sleep(args.pace)

    print("===REPORT===")
    print(json.dumps(report, ensure_ascii=False, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
