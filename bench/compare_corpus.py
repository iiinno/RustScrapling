#!/usr/bin/env python3
"""Plan G-04: same-day, same-machine success-rate comparison on bench/corpus.toml.

For every entry (skipping `allowed_for_testing = false` unless
--include-restricted) both implementations fetch the URL in the selected mode
and the SAME mechanical success check is applied to both results:

  success = status in allowed_status
            and expected_text (case-insensitive) occurs in the page text
            and len(page text) >= min_text_chars

Page text is the whole-page Convertor text (`main_content_only=False`) in both
implementations: upstream `Convertor._extract_content(page, "text", ...)` and
RustScrapling's port (`extract ... out.txt`), so extraction differences
cannot bias the comparison.

Modes:
  static          - upstream `Fetcher.get`            vs `rustscrapling extract get`
  browser         - upstream `StealthyFetcher.fetch`  vs `rustscrapling extract fetch`
  browser-obscura - upstream `StealthyFetcher.fetch`  vs the same MCP executor attached
                    to a fresh `obscura serve` (the default Rust browser). The
                    Obscura executable comes from --obscura or
                    RUSTSCRAPLING_OBSCURA_PATH. A refused, timed-out or
                    thinly-rendered Obscura attempt is repeated on --chrome,
                    mirroring `rustscrapling-fetch::BrowserLadder`; the switch
                    is written to the raw outcome and to the summary counts
                    (`fallback`, `obscura_only_success`), so the Obscura-only
                    rate stays visible and a fallback is never counted as an
                    Obscura success.

The order of implementations alternates per entry. Every attempt is written to
--out (JSONL raw outcomes) and a per-category summary is printed. Exclusions
are reported, never silently dropped. Results obtained behind a TLS-terminating
proxy are not valid G-04 evidence (fingerprints are the proxy's): run on a
host with direct egress, e.g. the workflow_dispatch CI job.

  python3 bench/compare_corpus.py --mode static --rust target/release/rustscrapling \\
      --upstream ../scrapling-v05-reference --upstream-python venv/bin/python --out raw.jsonl
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import pathlib
import platform
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[1]

UPSTREAM = r'''
import json, sys, logging
sys.path.insert(0, sys.argv[1])
logging.disable(logging.CRITICAL)
from scrapling.core.shell import Convertor
mode, url, timeout = sys.argv[2], sys.argv[3], float(sys.argv[4])
try:
    if mode == "static":
        from scrapling.fetchers import Fetcher
        page = Fetcher.get(url, timeout=timeout)
    else:
        from scrapling.fetchers import StealthyFetcher
        page = StealthyFetcher.fetch(url, headless=True, timeout=timeout * 1000)
    text = "\n".join(Convertor._extract_content(page, "text", main_content_only=False))
    print(json.dumps({"status": page.status, "final_url": page.url, "text": text}))
except Exception as error:
    print(json.dumps({"error": type(error).__name__, "message": str(error)[:300]}))
'''


def rust_attempt(binary: str, entry: dict, mode: str, timeout: float, chrome: str | None,
                 obscura: str | None) -> dict:
    """`rustscrapling extract get|fetch URL out.txt`: the upstream-equivalent
    path (MCP make_request / browser_fetch); out.txt is the whole-page
    Convertor text, like upstream's write_content_to_file(..., '.txt').

    browser-obscura runs the same MCP executor against a fresh `obscura serve`
    attached with cdp_url, so only the browser process differs from the Chrome
    mode (the conversion stays byte-compatible). A refused, timed-out or
    thinly-rendered Obscura attempt is repeated on Chrome, mirroring the
    `BrowserLadder` policy in `rustscrapling-fetch`; the switch is recorded in
    the outcome and never counted as an Obscura success."""
    url = entry["url"]
    if mode == "browser-obscura":
        return obscura_attempt(binary, obscura, chrome, entry, timeout)
    with tempfile.TemporaryDirectory(prefix="rs-corpus-") as directory:
        out = pathlib.Path(directory) / "page.txt"
        if mode == "static":
            argv = [binary, "extract", "get", url, str(out), "--timeout", str(int(timeout))]
        else:
            argv = [binary, "extract", "fetch", url, str(out), "--timeout", str(int(timeout * 1000))]
            if chrome:
                argv += ["--executable-path", chrome]
        result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout + 60)
        if result.returncode:
            line = result.stderr.strip().splitlines()[-1] if result.stderr.strip() else "no output"
            try:
                parsed = json.loads(line)["error"]
                return {"error": parsed.get("kind"), "message": str(parsed.get("message", ""))[:300]}
            except (ValueError, KeyError, TypeError):
                return {"error": "process", "message": line[:300]}
        receipt = json.loads(result.stdout.strip().splitlines()[-1])
        return {"status": receipt.get("status"), "final_url": receipt.get("url"),
                "text": out.read_text(encoding="utf-8") if out.exists() else ""}


class ObscuraServer:
    """`obscura serve` on a loopback port, mirroring BrowserClient::launch_obscura
    (private storage directory, kernel-assigned port, ready file)."""

    def __init__(self, executable: str):
        self.executable = executable
        self.directory = tempfile.mkdtemp(prefix="rs-obscura-")
        self.process: subprocess.Popen | None = None
        self.endpoint: str | None = None
        self.version = ""

    def __enter__(self) -> "ObscuraServer":
        storage = pathlib.Path(self.directory) / "storage"
        storage.mkdir()
        ready = pathlib.Path(self.directory) / "ready.json"
        argv = [self.executable, "--stealth", "--allow-private-network", "serve",
                "--host", "127.0.0.1", "--port", "0", "--quiet",
                "--storage-dir", str(storage), "--ready-file", str(ready)]
        try:
            described = subprocess.run([self.executable, "--version"], capture_output=True,
                                       text=True, timeout=30)
            self.version = (described.stdout or described.stderr).strip()[:120]
        except (OSError, subprocess.SubprocessError):
            self.version = ""
        self.process = subprocess.Popen(argv, stdin=subprocess.DEVNULL,
                                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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


class McpProcess:
    """A newline-delimited stdio MCP client. Requests are sent one at a time and
    each response is awaited, because rmcp dispatches buffered requests
    concurrently: piping browser_open/browser_fetch/close_session at once can
    run the fetch before the open has registered its session."""

    def __init__(self, binary: str, timeout: float):
        self.timeout = timeout
        self.process = subprocess.Popen(
            [binary, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, bufsize=1)
        self.messages: queue.Queue[dict] = queue.Queue()
        self.errors: list[str] = []
        self.next_id = 1
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        for line in self.process.stdout:
            try:
                self.messages.put(json.loads(line))
            except ValueError:
                continue

    def _read_stderr(self) -> None:
        for line in self.process.stderr:
            self.errors.append(line.rstrip())
            if len(self.errors) > 2000:
                self.errors.pop(0)

    def _send(self, message: dict) -> None:
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def _await(self, request_id: int, timeout: float | None = None) -> dict:
        deadline = time.monotonic() + (self.timeout if timeout is None else timeout)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"MCP request {request_id} timed out")
            try:
                message = self.messages.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError(f"MCP request {request_id} timed out") from None
            if message.get("id") == request_id:
                return message

    def initialize(self) -> dict:
        request_id = self.next_id
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": request_id, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "g04-corpus", "version": "1"}}})
        reply = self._await(request_id)
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
        return reply

    def call(self, name: str, arguments: dict, timeout: float | None = None) -> dict:
        request_id = self.next_id
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": {
            "name": name, "arguments": arguments}})
        return self._await(request_id, timeout)

    def close(self) -> None:
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=5)

    def __enter__(self) -> "McpProcess":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


def _mcp_error(reply: dict) -> dict | None:
    """Translate an rmcp tools/call error result into the attempt error form."""
    if reply.get("error") is not None:
        return {"error": "mcp", "message": str(reply["error"])[:300]}
    result = reply.get("result") or {}
    if not result.get("isError"):
        return None
    text = ""
    for block in result.get("content") or []:
        if block.get("type") == "text":
            text = block.get("text") or ""
    try:
        parsed = json.loads(text)["error"]
        return {"error": parsed.get("kind"), "message": str(parsed.get("message", ""))[:300]}
    except (ValueError, KeyError, TypeError):
        return {"error": "mcp", "message": text[:300]}


def obscura_attempt(binary: str, obscura: str | None, chrome: str | None, entry: dict,
                    timeout: float) -> dict:
    """One fetch through `rustscrapling mcp` attached to a fresh Obscura, with
    the same browser_open/browser_fetch/close_session sequence as `extract
    fetch` (and therefore the same Convertor preview text). When Obscura is
    refused, times out or renders too little, Chrome is asked once through the
    same executor and the result is kept only when it is a usable page."""
    url = entry["url"]
    if not obscura or not pathlib.Path(obscura).is_file():
        return {"error": "obscura_unavailable",
                "message": "set RUSTSCRAPLING_OBSCURA_PATH or --obscura to the Obscura executable"}
    with ObscuraServer(obscura) as server:
        primary = mcp_fetch(binary, url, timeout, {"cdp_url": server.endpoint, "headless": True})
        primary_ok, _ = judge(entry, primary)
        reason = fallback_reason(entry, primary)
        if reason is None or not chrome or not pathlib.Path(chrome).is_file():
            primary["primary_success"] = primary_ok
            return primary
        secondary = mcp_fetch(binary, url, timeout, {"executable_path": chrome, "headless": True})
        secondary_ok, _ = judge(entry, secondary)
        improved = secondary_ok or ("error" in primary and "error" not in secondary)
        chosen = secondary if improved else primary
        chosen["fallback"] = {
            "browser": "chrome", "reason": reason, "improved": improved,
            "primary_error": primary.get("error"), "primary_status": primary.get("status"),
            "primary_text_chars": len(primary.get("text") or ""),
            "fallback_status": secondary.get("status"),
            "fallback_text_chars": len(secondary.get("text") or ""),
            "fallback_error": secondary.get("error"),
        }
        chosen["primary_success"] = primary_ok
        return chosen


# Error kinds from the CDP path that a second engine can plausibly fix. Both
# the legacy names and the canonical kind names the U3 acceptance layer emits
# are listed, so a rename in the Rust side never silently drops a recovery.
FALLBACK_ERROR_KINDS = {
    "blocked", "source_refused",
    "timeout", "stage_timeout",
    "browser", "transport", "browser_unavailable", "unavailable",
    "empty", "needs_rendering", "decode_failed",
}


def mcp_fetch(binary: str, url: str, timeout: float, open_args: dict) -> dict:
    """`browser_open` + `browser_fetch` + `close_session` in one MCP process."""
    try:
        with McpProcess(binary, timeout + 15) as mcp:
            mcp.initialize()
            opened = mcp.call("browser_open", {"session_id": "g04", **open_args}, timeout=60)
            failure = _mcp_error(opened)
            if failure:
                return failure
            reply = mcp.call("browser_fetch", {
                "session_id": "g04",
                "url": url,
                "extraction_type": "text",
                "main_content_only": False,
                "timeout": int(timeout * 1000),
            }, timeout=timeout + 60)
            failure = _mcp_error(reply)
            if failure:
                return failure
            structured = (reply.get("result") or {}).get("structuredContent") or {}
            chunks = structured.get("content") or []
            text = "".join(chunk for chunk in chunks if isinstance(chunk, str))
            try:
                mcp.call("close_session", {"session_id": "g04"}, timeout=10)
            except TimeoutError:
                pass
            return {"status": structured.get("status"), "final_url": structured.get("url"),
                    "text": text}
    except TimeoutError:
        return {"error": "timeout", "message": "harness timeout"}
    except subprocess.TimeoutExpired:
        return {"error": "timeout", "message": "harness timeout"}
    except (OSError, RuntimeError) as error:
        return {"error": "obscura", "message": str(error)[:300]}


def fallback_reason(entry: dict, outcome: dict) -> str | None:
    """Why the Obscura result should be retried on Chrome, or None.

    This is the bench-side mirror of the `BrowserLadder` decision in
    `crates/rustscrapling-fetch`: a refused page, a retryable failure, or a
    document thinner than a usable article. A page that already satisfies the
    mechanical success check is never retried."""
    if "error" in outcome:
        kind = str(outcome.get("error") or "")
        if kind not in FALLBACK_ERROR_KINDS:
            return None
        return {
            "blocked": "blocked", "source_refused": "blocked",
            "timeout": "timeout", "stage_timeout": "timeout",
            "empty": "thin_content", "needs_rendering": "thin_content",
        }.get(kind, "error")
    if outcome.get("status") in (403, 429):
        return "blocked"
    if judge(entry, outcome)[0]:
        return None
    text = outcome.get("text") or ""
    if len(text) < max(entry.get("min_text_chars", 0), 200):
        return "thin_content"
    return None


def upstream_attempt(python: str, upstream: str, mode: str, url: str, timeout: float) -> dict:
    result = subprocess.run([python, "-I", "-c", UPSTREAM, upstream, mode, url, str(timeout)],
                            capture_output=True, text=True, timeout=timeout + 90)
    try:
        return json.loads(result.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        return {"error": "process", "message": (result.stderr or "no output")[-300:]}


def judge(entry: dict, outcome: dict) -> tuple[bool, str]:
    if "error" in outcome:
        return False, f"error:{outcome['error']}"
    if outcome.get("status") not in entry.get("allowed_status", [200]):
        return False, f"status:{outcome.get('status')}"
    text = outcome.get("text") or ""
    if entry["expected_text"].lower() not in text.lower():
        return False, "expected_text_missing"
    if len(text) < entry.get("min_text_chars", 0):
        return False, "too_short"
    return True, "ok"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--corpus", type=pathlib.Path, default=ROOT / "bench/corpus.toml")
    parser.add_argument("--mode", choices=["static", "browser", "browser-obscura"], required=True)
    parser.add_argument("--obscura", default=os.environ.get("RUSTSCRAPLING_OBSCURA_PATH"),
                        help="Obscura executable for --mode browser-obscura "
                             "(default: RUSTSCRAPLING_OBSCURA_PATH)")
    parser.add_argument("--rust", required=True)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--upstream-python", required=True)
    parser.add_argument("--chrome",
                        help="Chrome/Chromium executable; for --mode browser-obscura it is "
                             "the fallback engine after a refused, timed-out or thin Obscura page")
    parser.add_argument("--out", type=pathlib.Path, required=True)
    parser.add_argument("--include-restricted", action="store_true")
    parser.add_argument("--category", action="append", help="limit to these categories")
    parser.add_argument("--delay", type=float, default=1.0, help="seconds between requests")
    args = parser.parse_args()
    corpus = tomllib.loads(args.corpus.read_text(encoding="utf-8"))
    entries = corpus["entry"]
    rust = str(pathlib.Path(args.rust).resolve())
    upstream = str(pathlib.Path(args.upstream).resolve())
    meta = {
        "kind": "meta", "datetime_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "git_sha": subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        "upstream_sha": subprocess.run(["git", "rev-parse", "HEAD"], cwd=upstream, capture_output=True, text=True).stdout.strip(),
        "platform": platform.platform(), "mode": args.mode, "corpus": str(args.corpus),
        "corpus_entries": len(entries),
        "browser": {"static": None, "browser": "chrome",
                    "browser-obscura": "obscura"}[args.mode],
        "fallback": "chrome" if args.mode == "browser-obscura" else None,
        "proxy_env": any(os.environ.get(k) for k in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy")),
    }
    if args.mode == "browser-obscura" and not (args.chrome and pathlib.Path(args.chrome).is_file()):
        # The ladder is part of the measured configuration; without a Chrome
        # the Obscura result is reported alone, so say so in the meta.
        meta["fallback"] = None
    if args.mode == "browser-obscura":
        executable = str(args.obscura or "obscura")
        try:
            version = subprocess.run([executable, "--version"], capture_output=True,
                                     text=True, timeout=30)
            meta["obscura_version"] = (version.stdout or version.stderr).strip()[:120]
        except (OSError, subprocess.SubprocessError):
            meta["obscura_version"] = "unavailable"
    out = args.out.open("w")
    out.write(json.dumps(meta) + "\n")
    stats: dict[str, dict[str, dict[str, int]]] = {}
    skipped = []
    for index, entry in enumerate(entries):
        if args.category and entry["category"] not in args.category:
            continue
        if not entry.get("allowed_for_testing", True) and not args.include_restricted:
            skipped.append(entry["id"])
            out.write(json.dumps({"kind": "skipped", "id": entry["id"], "reason": "allowed_for_testing=false"}) + "\n")
            continue
        timeout = float(entry.get("timeout_s", 30))
        order = ("rust", "upstream") if index % 2 == 0 else ("upstream", "rust")
        for implementation in order:
            started = time.perf_counter()
            try:
                if implementation == "rust":
                    outcome = rust_attempt(rust, entry, args.mode, timeout,
                                           args.chrome, args.obscura)
                else:
                    outcome = upstream_attempt(args.upstream_python, upstream, args.mode, entry["url"], timeout)
            except subprocess.TimeoutExpired:
                outcome = {"error": "timeout", "message": "harness timeout"}
            ok, reason = judge(entry, outcome)
            seconds = round(time.perf_counter() - started, 2)
            row = stats.setdefault(entry["category"], {}).setdefault(
                implementation, {"attempted": 0, "success": 0, "timeout": 0})
            row["attempted"] += 1
            row["success"] += ok
            row["timeout"] += outcome.get("error") == "timeout"
            if args.mode == "browser-obscura" and implementation == "rust":
                # A ladder fallback is counted separately so the Obscura-only
                # rate stays visible next to the Chrome-assisted one.
                row["obscura_only_success"] = row.get("obscura_only_success", 0) + int(
                    outcome.get("primary_success", ok))
                row["fallback"] = row.get("fallback", 0) + int(bool(outcome.get("fallback")))
            out.write(json.dumps({
                "kind": "attempt", "id": entry["id"], "category": entry["category"], "url": entry["url"],
                "implementation": implementation, "success": ok, "reason": reason, "seconds": seconds,
                "status": outcome.get("status"), "final_url": outcome.get("final_url"),
                "text_chars": len(outcome.get("text") or ""), "error": outcome.get("error"),
                "message": outcome.get("message"), "fallback": outcome.get("fallback"),
            }, ensure_ascii=False) + "\n")
            out.flush()
            time.sleep(args.delay)
    out.close()
    attempts: dict[str, dict[str, dict]] = {}
    for line in args.out.read_text(encoding="utf-8").splitlines():
        row = json.loads(line)
        if row.get("kind") == "attempt":
            attempts.setdefault(row["id"], {})[row["implementation"]] = row
    disagreements = [
        {"id": key, "url": pair["rust"]["url"],
         "rust": {k: pair["rust"].get(k) for k in ("success", "reason", "status", "text_chars",
                                                    "message", "fallback")},
         "upstream": {k: pair["upstream"].get(k) for k in ("success", "reason", "status", "text_chars", "message")}}
        for key, pair in attempts.items()
        if len(pair) == 2 and pair["rust"]["success"] != pair["upstream"]["success"]
    ]
    total = {impl: {"attempted": sum(c[impl]["attempted"] for c in stats.values() if impl in c),
                    "success": sum(c[impl]["success"] for c in stats.values() if impl in c)}
             for impl in ("rust", "upstream")}
    for extra in ("obscura_only_success", "fallback"):
        values = [c["rust"].get(extra, 0) for c in stats.values() if "rust" in c]
        if any(values):
            total["rust"][extra] = sum(values)
    summary = {"meta": meta, "skipped_by_policy": skipped, "by_category": stats, "total": total,
               "disagreements": disagreements,
               "success_rate": {impl: round(v["success"] / v["attempted"], 4) if v["attempted"] else None
                                for impl, v in total.items()}}
    print(json.dumps(summary, indent=1, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
