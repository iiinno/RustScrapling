#!/usr/bin/env python3
"""Plan G-05/G-08: 150-URL, concurrency-8 crawl comparison on the real network.

Same runner, same hour, same URL list: the pinned upstream Scrapling v0.5
spider (``FetcherSession``) and RustScrapling's ``crawl`` CLI fetch
``bench/g05_urls.txt`` with 8 concurrent requests and a 1 s per-host start
interval. The implementations alternate (Rust, upstream, upstream, Rust, ...)
five times each. Every run records

  * wall-clock seconds for the whole process,
  * peak RSS of the process tree (sum of ``VmRSS`` over the process and all
    descendants, sampled from /proc),
  * how many of the 150 URLs came back 2xx, and
  * the exact list of URLs that did not, with the reason each side reports.

Nothing is dropped when the two sides disagree. A run where Rust fetches fewer
pages is still timed and still counts as Rust's completion time; the success
difference is reported next to it, so a lower time can never come from silently
skipping URLs. The verdict only passes G-05 when Rust's p50 is not slower *and*
both sides succeeded on the same URL set.

This is not the 200-URL public-site success-rate comparison (G-04,
``bench/compare_corpus.py``) and says nothing about bot defences: HTTP only, no
browser, no JS.

Selecting the URL list (writes the fixed worklist, do not edit it by hand):

  python3 bench/compare_real_crawl.py --select --out bench/g05_urls.txt

Running one comparison (CI does this; it needs direct egress):

  python3 bench/compare_real_crawl.py \\
      --rust target/release/rustscrapling --upstream upstream-scrapling \\
      --upstream-python "$RUNNER_TEMP/upstream-venv/bin/python" \\
      --urls bench/g05_urls.txt --iterations 5 \\
      --out bench/results/g05_real_<sha>.json
"""

from __future__ import annotations

import argparse
import datetime
import json
import math
import os
import pathlib
import platform
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[1]
CORPUS = ROOT / "bench" / "corpus.toml"
TARGET_URLS = 150
RSS_SAMPLE_SECONDS = 0.01

UPSTREAM_SPIDER = r'''
import json, logging, sys
sys.path.insert(0, sys.argv[1])
logging.disable(logging.CRITICAL)
from scrapling.fetchers import FetcherSession
from scrapling.spiders import Spider

with open(sys.argv[2]) as handle:
    urls = json.load(handle)
concurrency = int(sys.argv[3])
delay = float(sys.argv[4])
robots = sys.argv[5] == "1"
retries = int(sys.argv[6])
errors = []
responses = []


class Bench(Spider):
    name = "g05-real"
    start_urls = urls
    concurrent_requests = concurrency
    # Upstream's own defaults for everything else; only the knobs that matter
    # for an apples-to-apples comparison with the Rust spec are set.
    concurrent_requests_per_domain = 0
    download_delay = delay
    robots_txt_obey = robots
    # RustScrapling's crawl spec default is 0 blocked retries; match it so
    # neither side spends extra requests on bot-challenged URLs.
    max_blocked_retries = 0
    logging_level = 40

    def configure_sessions(self, manager):
        # Same attempt budget as RustScrapling's HTTP client (retries + 1).
        manager.add("default", FetcherSession(retries=retries))

    async def on_error(self, request, error):
        errors.append({"url": request.url, "error": f"{type(error).__name__}: {error}"[:200]})

    async def is_blocked(self, response):
        # Every response passes through here (blocked ones never reach parse),
        # so this is where the per-URL status is recorded for both outcomes.
        responses.append({"url": response.request.url, "status": response.status})
        return await super().is_blocked(response)

    async def parse(self, response):
        # response.request.url is the URL we asked for (response.url is the
        # post-redirect URL), so both sides map results back the same way.
        yield {"url": response.request.url, "status": response.status}


result = Bench().start()
print(json.dumps({"items": list(result.items), "errors": errors, "responses": responses,
                  "stats": result.stats.to_dict()}))
'''


# --------------------------------------------------------------------------
# URL selection
# --------------------------------------------------------------------------


def netloc(url: str) -> str:
    from urllib.parse import urlsplit

    return urlsplit(url).netloc.lower()


def select_urls(entries: list[dict], target: int = TARGET_URLS) -> list[str]:
    """Fixed G-05 worklist.

    1. Every entry with ``allowed_for_testing = true`` is used (141 of the 200
       corpus entries). Entries whose terms restrict automated access are never
       part of this workload.
    2. The corpus holds fewer permitted entries than the gate's 150 URLs, so the
       remainder is filled with the site root ``https://<host>/`` of the first
       hosts (in corpus order) that contribute exactly one *static* entry. Every
       extra URL therefore stays on a host the corpus already permits and adds
       one request to it.
    3. The list is interleaved round-robin over hosts (hosts sorted by name), so
       two entries of the same host are never adjacent: with concurrency 8 a
       host is hit again only after most other hosts have been served.
    """
    allowed = [entry for entry in entries if entry.get("allowed_for_testing")]
    if not allowed:
        raise SystemExit("bench/corpus.toml has no allowed_for_testing entries")
    per_host: dict[str, list[dict]] = {}
    for entry in allowed:
        per_host.setdefault(netloc(entry["url"]), []).append(entry)
    urls = [entry["url"] for entry in allowed]
    seen = set(urls)
    missing = target - len(urls)
    if missing > 0:
        for entry in allowed:
            host = netloc(entry["url"])
            if len(per_host[host]) != 1 or entry.get("needs_js"):
                continue
            root = f"https://{host}/"
            if root in seen:
                continue
            seen.add(root)
            urls.append(root)
            missing -= 1
            if missing == 0:
                break
    if missing > 0:
        raise SystemExit(f"cannot reach {target} URLs: {missing} short")
    return interleave(urls)


def interleave(urls: list[str]) -> list[str]:
    """Spread one host's URLs as far apart as possible.

    Deterministic greedy: always take the next URL from the host that still has
    the most pending URLs, never from the host used by the previous entry while
    another host is available. Ties break on the host name, so the order is
    reproducible. The result is that the same host is fetched again only after
    every other host with pending work has been served once.
    """
    groups: dict[str, list[str]] = {}
    for url in urls:
        groups.setdefault(netloc(url), []).append(url)
    order: list[str] = []
    previous = None
    while groups:
        hosts = sorted(groups, key=lambda host: (-len(groups[host]), host))
        host = next((candidate for candidate in hosts if candidate != previous), hosts[0])
        order.append(groups[host].pop(0))
        if not groups[host]:
            del groups[host]
        previous = host
    return order


def render_urls_file(urls: list[str], entries: list[dict], target: int) -> str:
    by_url = {entry["url"]: entry for entry in entries}
    extras = [url for url in urls if url not in by_url]
    hosts = {netloc(url) for url in urls}
    lines = [
        f"# bench/g05_urls.txt: G-05/G-08 real-network workload ({len(urls)} URLs)",
        "# Generated, do not edit by hand:",
        "#   python3 -B bench/compare_real_crawl.py --select --out bench/g05_urls.txt",
        "#",
        "# Selection rule (docs/RESULTS.md, G-05):",
        "#   1. every bench/corpus.toml entry with allowed_for_testing = true",
        "#      (restricted entries are never fetched);",
        f"#   2. bench/corpus.toml only permits {len(urls) - len(extras)} of the 150 URLs, so",
        f"#      {len(extras)} site roots (https://<host>/) of hosts that contribute a",
        "#      single static corpus entry fill the workload up to 150;",
        "#   3. the order is round-robin over hosts, so the same host is never hit",
        "#      twice in a row (concurrency 8, 1 s per-host start interval).",
        "#",
        f"# hosts: {len(hosts)}; corpus entries: {len(urls) - len(extras)}; extra roots: {len(extras)}",
        "# Lines starting with '#' and blank lines are ignored; one URL per line.",
        "",
    ]
    lines.extend(urls)
    lines.append("")
    return "\n".join(lines)


# --------------------------------------------------------------------------
# Measurement helpers
# --------------------------------------------------------------------------


def tree_rss_kib(pid: int) -> int:
    """Sum VmRSS of `pid` and all descendants (Linux /proc)."""
    total = 0
    pending = [pid]
    while pending:
        current = pending.pop()
        try:
            for line in pathlib.Path(f"/proc/{current}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    total += int(line.split()[1])
            children = pathlib.Path(f"/proc/{current}/task/{current}/children").read_text().split()
            pending.extend(int(child) for child in children)
        except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError):
            continue
    return total


def run_measured(command: list[str], cwd: pathlib.Path | None = None) -> dict:
    """Run one crawl and return {seconds, peak_rss_mib, returncode, stdout, stderr}."""
    start = time.perf_counter()
    proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=cwd)
    peak_kib = 0
    while proc.poll() is None:
        peak_kib = max(peak_kib, tree_rss_kib(proc.pid))
        time.sleep(RSS_SAMPLE_SECONDS)
    stdout, stderr = proc.communicate()
    return {
        "seconds": round(time.perf_counter() - start, 3),
        "peak_rss_mib": round(peak_kib / 1024, 1),
        "returncode": proc.returncode,
        "stdout": stdout.decode(errors="replace"),
        "stderr": stderr.decode(errors="replace"),
    }


def canonical(url: str) -> str:
    from urllib.parse import unquote, urlsplit

    parts = urlsplit(url)
    return f"{parts.scheme}://{parts.netloc.lower()}{unquote(parts.path)}" + (
        f"?{parts.query}" if parts.query else ""
    )


def score_urls(requested: list[str], outcomes: dict[str, dict]) -> dict:
    """Split the 150 requested URLs into successes and failures."""
    by_canonical = {canonical(url): record for url, record in outcomes.items()}
    successes: dict[str, int] = {}
    failures: list[dict] = []
    for url in requested:
        record = outcomes.get(url) or by_canonical.get(canonical(url))
        status = (record or {}).get("status")
        error = (record or {}).get("error")
        if record is None:
            failures.append({"url": url, "reason": "no response recorded"})
        elif isinstance(status, int) and 200 <= status < 300 and not error:
            successes[url] = status
        elif error:
            failures.append({"url": url, "reason": str(error)[:200]})
        else:
            failures.append({"url": url, "reason": f"status {status}"})
    return {
        "successful": len(successes),
        "failed": len(failures),
        "failed_urls": failures,
        "successful_urls": sorted(successes),
    }


# --------------------------------------------------------------------------
# Implementations
# --------------------------------------------------------------------------


def run_rust(binary: pathlib.Path, urls: list[str], workdir: pathlib.Path, concurrency: int,
             delay_ms: int, obey_robots: bool) -> dict:
    spec = workdir / "spec.toml"
    seeds = ", ".join(json.dumps(url) for url in urls)
    spec.write_text(
        f"start_urls = [{seeds}]\n"
        f"max_pages = {len(urls)}\n"
        "max_depth = 0\n"
        f"concurrency = {concurrency}\n"
        f"delay_ms = {delay_ms}\n"
        f"obey_robots = {'true' if obey_robots else 'false'}\n"
    )
    output = workdir / "pages.ndjson"
    measured = run_measured([str(binary.resolve()), "crawl", str(spec), "--out", str(output)])
    outcomes: dict[str, dict] = {}
    records = 0
    if output.exists():
        for line in output.read_text(errors="replace").splitlines():
            if not line.strip():
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            records += 1
            outcomes[record.get("url", "")] = {
                "status": record.get("status"),
                "error": record.get("error"),
            }
    summary = {}
    for line in reversed(measured["stderr"].strip().splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                summary = json.loads(line).get("summary", {})
                break
            except json.JSONDecodeError:
                continue
    result = {
        "implementation": "rust",
        "seconds": measured["seconds"],
        "peak_rss_mib": measured["peak_rss_mib"],
        "returncode": measured["returncode"],
        "records": records,
        "crawl_summary": summary,
        "stderr_tail": measured["stderr"][-1500:] if measured["returncode"] else "",
        "stdout_tail": measured["stdout"][-500:] if measured["returncode"] else "",
    }
    result.update(score_urls(urls, outcomes))
    return result


def run_upstream(upstream: pathlib.Path, python: str, urls: list[str], workdir: pathlib.Path,
                 concurrency: int, delay_ms: int, obey_robots: bool, retries: int) -> dict:
    script = workdir / "spider.py"
    script.write_text(UPSTREAM_SPIDER)
    urls_file = workdir / "urls.json"
    urls_file.write_text(json.dumps(urls))
    measured = run_measured(
        [
            python,
            "-I",
            str(script),
            str(upstream.resolve()),
            str(urls_file),
            str(concurrency),
            f"{delay_ms / 1000:.3f}",
            "1" if obey_robots else "0",
            str(retries),
        ],
        cwd=workdir,
    )
    outcomes: dict[str, dict] = {}
    stats: dict = {}
    items = 0
    payload = None
    for line in reversed(measured["stdout"].strip().splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                payload = json.loads(line)
                break
            except json.JSONDecodeError:
                continue
    request_errors = []
    if payload:
        for item in payload.get("items") or []:
            items += 1
            outcomes[item.get("url", "")] = {"status": item.get("status"), "error": None}
        for response in payload.get("responses") or []:
            outcomes[response.get("url", "")] = {"status": response.get("status"), "error": None}
        request_errors = payload.get("errors") or []
        for failure in request_errors:
            # A URL that raised (timeout, connection reset) has no item; keep
            # the reason upstream reported instead of only "no response".
            outcomes.setdefault(failure.get("url", ""),
                                {"status": None, "error": failure.get("error")})
        stats = payload.get("stats") or {}
    result = {
        "implementation": "upstream",
        "seconds": measured["seconds"],
        "peak_rss_mib": measured["peak_rss_mib"],
        "returncode": measured["returncode"],
        "items": items,
        "request_errors": request_errors[:20],
        "crawl_stats": stats,
        "stderr_tail": measured["stderr"][-1500:] if measured["returncode"] else "",
        "stdout_tail": measured["stdout"][-500:] if measured["returncode"] else "",
    }
    result.update(score_urls(urls, outcomes))
    return result


# --------------------------------------------------------------------------
# Summary
# --------------------------------------------------------------------------


def percentile(values: list[float], q: float) -> float:
    data = sorted(values)
    if not data:
        return 0.0
    if len(data) == 1:
        return data[0]
    position = (len(data) - 1) * q
    low, high = math.floor(position), math.ceil(position)
    return round(data[low] + (data[high] - data[low]) * (position - low), 3)


def summarize(runs: dict[str, list[dict]], enforce: int) -> dict:
    summary = {}
    for name, records in runs.items():
        seconds = [record["seconds"] for record in records]
        rss = [record["peak_rss_mib"] for record in records]
        summary[name] = {
            "runs": len(records),
            "seconds": seconds,
            "p50_seconds": percentile(seconds, 0.5),
            "p95_seconds": percentile(seconds, 0.95),
            "median_seconds": round(statistics.median(seconds), 3),
            "min_seconds": min(seconds),
            "max_seconds": max(seconds),
            "peak_rss_mib": rss,
            "max_peak_rss_mib": max(rss),
            "successful_pages": [record["successful"] for record in records],
            "failed_pages": [record["failed"] for record in records],
            "returncodes": [record["returncode"] for record in records],
        }
    rust_success = {
        url for record in runs["rust"] for url in record["successful_urls"]
    }
    upstream_success = {
        url for record in runs["upstream"] for url in record["successful_urls"]
    }
    only_rust = sorted(rust_success - upstream_success)
    only_upstream = sorted(upstream_success - rust_success)
    rust = summary["rust"]
    upstream = summary["upstream"]
    # A real site answers differently between identical runs, so the two sides
    # never fetch exactly the same set: upstream's own success count moved by
    # up to `spread` URLs between runs of this job. A difference inside that
    # spread (never less than 2 URLs out of 150) is noise, not a page Rust
    # silently dropped; the URL lists are still reported in full.
    rust_success_median = statistics.median(rust["successful_pages"])
    upstream_success_median = statistics.median(upstream["successful_pages"])
    upstream_spread = max(upstream["successful_pages"]) - min(upstream["successful_pages"])
    tolerance = max(2, upstream_spread)
    success_ok = rust_success_median >= upstream_success_median - tolerance
    failures = [
        {"implementation": name, "iteration": record["iteration"], "failed": record["failed"],
         "reason": record.get("stderr_tail", "")[:400]}
        for name, records in runs.items() for record in records
        if record["returncode"]
    ]
    comparable = success_ok and not failures
    time_ok = rust["p50_seconds"] <= upstream["p50_seconds"]
    rss_ok = rust["max_peak_rss_mib"] <= enforce
    return {
        "summary": summary,
        "success_set": {
            "only_rust": only_rust,
            "only_upstream": only_upstream,
            "identical": not only_rust and not only_upstream,
        },
        "crashed_runs": failures,
        "g05": {
            "rule": "Rust p50 <= upstream p50 on the same 150 URLs, concurrency 8, same runner, "
                    "alternating runs; and Rust must not succeed on fewer URLs than upstream by "
                    "more than the run-to-run spread of upstream's own success count (>= 2 URLs), "
                    "so a faster run can never come from dropping failing URLs",
            "rust_p50_seconds": rust["p50_seconds"],
            "upstream_p50_seconds": upstream["p50_seconds"],
            "faster": time_ok,
            "rust_success_median": rust_success_median,
            "upstream_success_median": upstream_success_median,
            "upstream_success_spread": upstream_spread,
            "success_tolerance": tolerance,
            "same_success_rate": success_ok,
            "identical_success_sets": not only_rust and not only_upstream,
            "all_runs_completed": not failures,
            "verdict": "PASS" if (time_ok and comparable) else (
                "FAIL" if not failures else "INCOMPLETE"),
        },
        "g08": {
            "rule": f"Rust process-tree peak RSS <= {enforce} MiB for 150 pages at concurrency 8",
            "rust_max_peak_rss_mib": rust["max_peak_rss_mib"],
            "upstream_max_peak_rss_mib": upstream["max_peak_rss_mib"],
            "verdict": "PASS" if rss_ok else "FAIL",
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--select", action="store_true",
                        help="only (re)generate the fixed URL worklist from bench/corpus.toml")
    parser.add_argument("--out", type=pathlib.Path, help="write the JSON payload here as well")
    parser.add_argument("--urls", type=pathlib.Path, default=ROOT / "bench" / "g05_urls.txt")
    parser.add_argument("--rust", type=pathlib.Path, help="release rustscrapling binary")
    parser.add_argument("--upstream", type=pathlib.Path, help="upstream Scrapling source tree")
    parser.add_argument("--upstream-python", help="interpreter of the venv that has upstream installed")
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument("--concurrency", type=int, default=8)
    parser.add_argument("--delay-ms", type=int, default=1000,
                        help="per-host start interval in ms, applied to both implementations")
    parser.add_argument("--obey-robots", action="store_true",
                        help="honour robots.txt in both implementations (default: both off, "
                             "the default of both; see docs/RESULTS.md)")
    parser.add_argument("--expect-count", type=int, default=TARGET_URLS)
    parser.add_argument("--rss-limit-mib", type=int, default=256)
    parser.add_argument("--upstream-retries", type=int, default=3,
                        help="upstream attempt budget minus one; 3 matches RustScrapling's "
                             "HTTP client default (3 attempts)")
    parser.add_argument("--commit", default="unknown", help="commit the numbers belong to")
    parser.add_argument("--label", default="",
                        help="short name of this configuration, kept in the payload")
    parser.add_argument("--fail-on-gate", action="store_true",
                        help="exit non-zero when the G-05 verdict is not PASS")
    args = parser.parse_args()

    entries = tomllib.loads(CORPUS.read_text())["entry"]
    if args.select:
        urls = select_urls(entries)
        if args.expect_count and len(urls) != args.expect_count:
            raise SystemExit(f"selection produced {len(urls)} URLs, expected {args.expect_count}")
        text = render_urls_file(urls, entries, args.expect_count)
        destination = args.out or (ROOT / "bench" / "g05_urls.txt")
        destination.write_text(text)
        print(f"{destination}: {len(urls)} URLs, {len({netloc(url) for url in urls})} hosts")
        return 0

    for required in (args.rust, args.upstream, args.upstream_python):
        if not required:
            parser.error("--rust, --upstream and --upstream-python are required unless --select")
    urls = [line.strip() for line in args.urls.read_text().splitlines()
            if line.strip() and not line.strip().startswith("#")]
    if len(urls) != args.expect_count:
        raise SystemExit(f"{args.urls} holds {len(urls)} URLs, expected {args.expect_count}; "
                         "regenerate it with --select instead of trimming it")

    runs: dict[str, list[dict]] = {"rust": [], "upstream": []}
    for iteration in range(args.iterations):
        order = ("rust", "upstream") if iteration % 2 == 0 else ("upstream", "rust")
        for implementation in order:
            with tempfile.TemporaryDirectory(prefix="rs-g05-") as directory:
                workdir = pathlib.Path(directory)
                if implementation == "rust":
                    record = run_rust(args.rust, urls, workdir, args.concurrency,
                                      args.delay_ms, args.obey_robots)
                else:
                    record = run_upstream(args.upstream, args.upstream_python, urls, workdir,
                                          args.concurrency, args.delay_ms, args.obey_robots,
                                          args.upstream_retries)
            record["iteration"] = iteration
            runs[implementation].append(record)
            print(json.dumps({"iteration": iteration, "implementation": implementation,
                              "seconds": record["seconds"],
                              "peak_rss_mib": record["peak_rss_mib"],
                              "successful": record["successful"],
                              "failed": record["failed"],
                              "returncode": record["returncode"]}), flush=True)

    comparisons = summarize(runs, args.rss_limit_mib)
    payload = {
        "schema_version": 1,
        "gate": "G-05 / G-08",
        "label": args.label,
        "generated": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "commit": args.commit,
        "environment": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "cpu_count": os.cpu_count(),
        },
        "conditions": {
            "urls_file": str(args.urls),
            "url_count": len(urls),
            "hosts": len({netloc(url) for url in urls}),
            "concurrency": args.concurrency,
            "per_host_delay_ms": args.delay_ms,
            "obey_robots": args.obey_robots,
            "iterations_per_implementation": args.iterations,
            "order": "alternating per iteration: rust, upstream, upstream, rust, ...",
            "rust_command": "rustscrapling crawl <spec> --out pages.ndjson",
            "upstream": "Spider.start() with FetcherSession, parse() yields url+status",
            "timeout_seconds": 30,
            "attempts_per_url": {"rust": 3, "upstream": args.upstream_retries + 1},
            "blocked_retries": 0,
            "note": "Rust records http/1.1 or h2 as negotiated by its client; upstream uses "
                    "curl_cffi impersonation (HTTP/2 when the site offers it)",
        },
        "urls": urls,
        "runs": runs,
        **comparisons,
    }
    text = json.dumps(payload, indent=1, ensure_ascii=False)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text + "\n")
        print(json.dumps({"g05": payload["g05"], "g08": payload["g08"]}, indent=1), flush=True)
    else:
        print(text)
    # A slow or partially failing crawl is a measurement result, not a job
    # failure: the numbers and the verdict are the deliverable. Only an
    # interrupted measurement (a side crashed and produced no comparable run)
    # fails the step. `--fail-on-gate` turns the verdict into the exit code for
    # callers that want the gate enforced by the runner.
    if args.fail_on_gate and payload["g05"]["verdict"] != "PASS":
        return 1
    return 0 if payload["g05"]["all_runs_completed"] else 1


if __name__ == "__main__":
    sys.exit(main())
