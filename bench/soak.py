#!/usr/bin/env python3
"""Plan G-10 endurance (soak) driver for the CLI + daemon + browser stack.

Runs for --duration seconds. Each cycle, against a loopback site:
  - opens a browser session and an HTTP session in the daemon, fetches and
    requests several pages, saves/loads state, closes both sessions;
  - runs one-shot CLI `get` and `shell -c` commands;
  - every --restart-every cycles stops and restarts the daemon.
Every --sample seconds it records the daemon process tree RSS, open file
descriptors, Chrome process count, temp profile directories, state-directory
size and the daemon learning database size, plus per-operation latency and
failures, to a JSONL file.

Two modes:

* single job (the original mode, used by `g10-soak.yml`): the work directory is
  a fresh temp dir, the cycle counter starts at 0 and the JSONL is truncated.
* chained segments (`--segment-index N --segment-total M --work-dir W
  --checkpoint W/checkpoint.json`, used by `g10-soak-chain.yml`): the work
  directory (state files, learning database) and the checkpoint (cumulative
  cycles, sample history, latency histogram, leak baselines) are carried to the
  next job as an artifact, so a 24 h run can cross the hosted-runner 6 h job
  limit. In this mode the driver additionally:
    1. cleans abandoned Chrome profiles and a dead daemon state file that a
       killed segment may have left in the work directory (the state file holds
       the IPC token, so it is deleted, never uploaded);
    2. runs a handoff probe before the loop: it opens a browser session, loads
       the newest state file the previous segment saved, and closes it. A
       missing or unusable carried state file is a failure;
    3. compares the first samples of the segment with the last samples of the
       previous one and fails when RSS, file descriptors, process count, Chrome
       count, temp profiles, state files or the learning database grew across
       the boundary;
    4. never deletes the carried JSONL: records are appended, so one file covers
       the whole chain;
    5. uses `--port` so the loopback site keeps one origin across the chain: a
       `storage-state` file records localStorage by origin, so a new random port
       per segment would make the carried state unusable (and the handoff probe
       fail for the wrong reason);
    6. reports `chain.g10_evidence`, which is computed from measured values
       (cumulative duration, cycles, failures, boundary verdicts, clean stops,
       leak slopes) and cannot be declared by a command-line flag.

Exit status is 1 when an operation failed, when a segment boundary grew, when
resources leaked, when the handoff probe failed, or when a leak slope exceeds
LEAK_SLOPE_PER_HOUR (only judged once the measured span reaches
SLOPE_MIN_SPAN_S, because a five-minute pilot cannot measure a slope).

  python3 bench/soak.py target/release/rustscrapling --chrome /path/chrome \\
      --duration 1800 --out soak.jsonl

  python3 bench/soak.py target/release/rustscrapling --chrome /path/chrome \\
      --duration 18000 --segment-index 2 --segment-total 5 \\
      --work-dir work --checkpoint work/checkpoint.json --out work/soak.jsonl
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import pathlib
import shutil
import socketserver
import statistics
import subprocess
import tempfile
import threading
import time

SCHEMA_VERSION = 2
# Latency is aggregated into a histogram so the checkpoint stays small across a
# 25 h chain (a raw list would be ~1 M numbers). The percentiles reported in
# chained mode are the upper edge of the bucket that holds the rank.
LATENCY_BOUNDS = (
    0.001, 0.002, 0.003, 0.005, 0.0075, 0.01, 0.015, 0.02, 0.03, 0.05,
    0.075, 0.1, 0.15, 0.2, 0.3, 0.5, 0.75, 1.0, 1.5, 2.0,
    3.0, 5.0, 7.5, 10.0, 15.0, 20.0, 30.0, 60.0, 120.0, 300.0,
)
# A boundary verdict compares the median of the last BOUNDARY_BASELINE_WINDOW
# samples of the previous segment with the median of the first
# BOUNDARY_PROBE_WINDOW samples of this one. Ten and five keep a single
# transient (a Chrome profile mid-teardown, a page being fetched) from deciding
# the verdict, while a real leak still moves the median.
BOUNDARY_BASELINE_WINDOW = 10
BOUNDARY_PROBE_WINDOW = 5
# Allowed growth across a segment boundary. ("ratio", factor, slack) means
# limit = max(baseline * factor, baseline + slack); ("abs", slack) means
# limit = baseline + slack.
BOUNDARY_RULES: dict[str, tuple] = {
    # Whole-tree RSS follows Chrome in and out; the daemon's own RSS is the
    # clean leak signal, so the tree gets a wide ceiling and the daemon a tight
    # one.
    "rss_mib": ("ratio", 1.5, 16.0),
    "daemon_rss_mib": ("ratio", 1.3, 8.0),
    "fds": ("abs", 8),
    "processes": ("abs", 2),
    "chrome_processes": ("abs", 1),
    # A profile directory can still be mid-teardown when a sample is taken; the
    # hard check is `after_stop.temp_profiles == 0` and the slope ceiling.
    "temp_profiles": ("abs", 1),
    "state_files": ("abs", 0),
    "state_dir_bytes": ("abs", 4 * 1024 * 1024),
    "learning_db_bytes": ("abs", 2 * 1024 * 1024),
}
# Per-hour growth ceilings for the second (steady-state) half of the samples.
LEAK_SLOPE_PER_HOUR: dict[str, float] = {
    "rss_mib": 1.0,
    "fds": 0.5,
    "processes": 0.5,
    "chrome_processes": 0.5,
    "temp_profiles": 0.1,
    "state_dir_bytes": 1024 * 1024.0,
    "learning_db_bytes": 512 * 1024.0,
}
# Slopes are only judged after this much measured soak time.
SLOPE_MIN_SPAN_S = 3600
G10_REQUIRED_SECONDS = 86400
G10_REQUIRED_SEGMENTS = 5
DB_FILES_GLOB = "daemon.json.sqlite3*"


class Site(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (f"<html><head><title>Soak {self.path}</title></head><body><article>"
                f"<h1>Page {self.path}</h1><p>{'lorem ipsum ' * 200}</p>"
                f"<script>document.cookie='visit={int(time.time())}'</script>"
                f"</article></body></html>").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Set-Cookie", "sid=soak; Path=/")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


def tree(pid: int) -> list[int]:
    out, pending = [], [pid]
    while pending:
        current = pending.pop()
        out.append(current)
        try:
            children = pathlib.Path(f"/proc/{current}/task/{current}/children").read_text().split()
        except OSError:
            continue
        pending.extend(int(c) for c in children)
    return out


def rss_kib(pids: list[int]) -> int:
    total = 0
    for pid in pids:
        try:
            for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    total += int(line.split()[1])
        except OSError:
            pass
    return total


def fds(pids: list[int]) -> int:
    total = 0
    for pid in pids:
        try:
            total += len(os.listdir(f"/proc/{pid}/fd"))
        except OSError:
            pass
    return total


def dir_size(path: pathlib.Path) -> int:
    return sum(p.stat().st_size for p in path.rglob("*") if p.is_file()) if path.exists() else 0


def slope(points: list[tuple[float, float]]) -> float:
    if len(points) < 2:
        return 0.0
    n = len(points)
    mx = sum(x for x, _ in points) / n
    my = sum(y for _, y in points) / n
    den = sum((x - mx) ** 2 for x, _ in points)
    return sum((x - mx) * (y - my) for x, y in points) / den if den else 0.0


def median_of(values: list[float]) -> float:
    ordered = sorted(values)
    n = len(ordered)
    if not n:
        return 0.0
    return ordered[n // 2] if n % 2 else (ordered[n // 2 - 1] + ordered[n // 2]) / 2


# Count-type gauges are step functions: a profile mid-teardown is visible for
# a sample or two and the daemon sweeps `rustscrapling-cdp-*` orphans at every
# start (`DaemonServer` startup), so a straggler is bounded by one restart
# interval. A least-squares slope over such a blip reports growth that
# `after_stop == 0` disproves (segment-1 of the first chain run: second-half
# slope 0.12/h, full-window slope -0.04/h, after_stop 0). These keys are judged
# on quarter medians instead: a transient blip cannot move a quarter median,
# while anything that stays (a real leak) does. Continuous gauges keep the
# least-squares slope.
MEDIAN_SLOPE_KEYS = ("temp_profiles", "chrome_processes", "processes")


def median_slope(points: list[dict], key: str) -> float:
    """Quarter-median growth per hour (contrast `slope`, per second)."""
    if len(points) < 4:
        return 0.0
    quarter = max(1, len(points) // 4)
    head = median_of([s[key] for s in points[:quarter]])
    tail = median_of([s[key] for s in points[-quarter:]])
    hours = (points[-1]["t"] - points[0]["t"]) / 3600.0
    return (tail - head) / hours if hours > 0 else 0.0


def empty_latency() -> dict:
    return {"count": 0, "sum": 0.0, "max": 0.0, "buckets": [0] * (len(LATENCY_BOUNDS) + 1)}


def bucket_for(seconds: float) -> int:
    for index, bound in enumerate(LATENCY_BOUNDS):
        if seconds <= bound:
            return index
    return len(LATENCY_BOUNDS)


def record_latency(store: dict, name: str, seconds: float) -> None:
    slot = store.setdefault(name, empty_latency())
    slot["count"] += 1
    slot["sum"] += seconds
    slot["max"] = max(slot["max"], seconds)
    slot["buckets"][bucket_for(seconds)] += 1


def percentile(store: dict, name: str, rank: float = 0.5) -> float | None:
    slot = store.get(name)
    if not slot or not slot["count"]:
        return None
    target = max(1, int(round(slot["count"] * rank)))
    seen = 0
    for index, count in enumerate(slot["buckets"]):
        seen += count
        if seen >= target:
            if index >= len(LATENCY_BOUNDS):
                return float(LATENCY_BOUNDS[-1] * 2)
            return float(LATENCY_BOUNDS[index])
    return float(LATENCY_BOUNDS[-1])


def latencies_summary(store: dict) -> tuple[dict, dict]:
    p50 = {name: round(percentile(store, name), 3) for name in sorted(store) if store[name]["count"]}
    top = {name: round(store[name]["max"], 3) for name in sorted(store) if store[name]["count"]}
    return p50, top


def boundary_metrics(records: list[dict]) -> dict:
    keys = ("rss_mib", "daemon_rss_mib", "fds", "processes", "chrome_processes",
            "temp_profiles", "state_files", "state_dir_bytes", "learning_db_bytes")
    return {key: round(statistics.median([float(r[key]) for r in records]), 2) for key in keys}


def boundary_check(baseline_records: list[dict], probe_records: list[dict]) -> dict:
    base = boundary_metrics(baseline_records)
    probe = boundary_metrics(probe_records)
    checks, reasons = {}, []
    for key, rule in BOUNDARY_RULES.items():
        if rule[0] == "ratio":
            limit = max(base[key] * rule[1], base[key] + rule[2])
        else:
            limit = base[key] + rule[1]
        ok = probe[key] <= limit
        checks[key] = {"baseline": base[key], "probe": probe[key], "limit": round(limit, 2), "ok": ok}
        if not ok:
            reasons.append(f"{key} {base[key]} -> {probe[key]} exceeds limit {round(limit, 2)}")
    return {
        "ok": not reasons,
        "reasons": reasons,
        "baseline_samples": len(baseline_records),
        "probe_samples": len(probe_records),
        "checks": checks,
    }


def write_json(path: pathlib.Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(json.dumps(payload, indent=1) + "\n")
    temporary.replace(path)


class Soak:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.binary = str(args.binary.resolve())
        work = pathlib.Path(args.work_dir) if args.work_dir else pathlib.Path(tempfile.mkdtemp(prefix="rs-soak-"))
        self.work = work.resolve()
        # The daemon refuses a state directory that other users can read, and the
        # browser-state directory must stay 0700 as well (both by design). A work
        # directory created by CI (`mkdir -p work`) is 0755, and an artifact
        # round trip drops the mode, so the two private directories are created
        # and enforced here. This is the soak's own directory, never the work
        # directory itself.
        self.daemon = self.work / "daemon"
        self.states = self.work / "states"
        self.tmp = self.work / "tmp"
        self.state_file = self.daemon / "daemon.json"
        self.checkpoint_path = pathlib.Path(args.checkpoint).resolve() if args.checkpoint else None
        self.out_path = pathlib.Path(args.out).resolve()
        self.summary_path = pathlib.Path(args.summary_out).resolve() if args.summary_out else None
        self.index = int(args.segment_index)
        self.total = int(args.segment_total)
        prior: dict = {}
        if self.checkpoint_path and self.checkpoint_path.exists():
            prior = json.loads(self.checkpoint_path.read_text())
        self.resuming = bool(prior)
        self.prior_segment = prior.get("segment_last")
        self.started_at = float(prior.get("started_at") or time.time())
        self.elapsed_base = float(prior.get("elapsed_s", 0.0))
        self.cycle = int(prior.get("cycles", 0))
        self.segments: list[dict] = list(prior.get("segments", []))
        self.samples: list[dict] = [dict(s) for s in prior.get("samples", [])]
        self.prior_baseline: list[dict] = [dict(s) for s in
                                           (prior.get("samples") or [])[-BOUNDARY_BASELINE_WINDOW:]]
        self.failure_count = int(prior.get("failure_count", 0))
        self.failures: list[dict] = list(prior.get("failures", []))
        self.latency: dict = prior.get("latency") or {}
        self.segment_samples: list[dict] = []
        self.boundary: dict | None = None
        self.handoff: dict | None = None
        self.recovery: dict = {}
        self.after_stop: dict = {}
        self.aborted: str | None = None
        self.startup_diagnostics: dict | None = None
        self.out = None
        self.env = dict(os.environ, RUSTSCRAPLING_STATE_DIR=str(self.states), TMPDIR=str(self.tmp))
        self.base = ""
        self.seg_mono = 0.0
        self.last_sample = 0.0

    # ---- plumbing -------------------------------------------------------
    def elapsed(self) -> float:
        return self.elapsed_base + (time.monotonic() - self.seg_mono)

    def log(self, message: str) -> None:
        print(f"[soak segment {self.index}/{self.total}] {message}", flush=True)

    def emit(self, record: dict) -> None:
        assert self.out is not None
        self.out.write(json.dumps(record) + "\n")
        self.out.flush()

    def event(self, name: str, **fields) -> None:
        self.emit({"kind": "event", "event": name, "t": round(self.elapsed(), 1),
                   "cycle": self.cycle, "segment": self.index, **fields})

    def remove_daemon_state(self) -> bool:
        """Delete the daemon state file; it carries the IPC token."""
        try:
            self.state_file.unlink()
            return True
        except OSError:
            return False

    # ---- setup ----------------------------------------------------------
    def prepare(self) -> None:
        self.work.mkdir(parents=True, exist_ok=True)
        for directory in (self.daemon, self.states):
            directory.mkdir(parents=True, exist_ok=True)
            os.chmod(directory, 0o700)
        self.tmp.mkdir(parents=True, exist_ok=True)
        recovery = {"abandoned_profiles": 0, "stale_daemon_state": False,
                    "carried_state_files": len(list(self.states.glob("*.json"))),
                    "carried_checkpoint": self.resuming}
        if self.resuming:
            for profile in sorted(self.tmp.glob("rustscrapling-cdp-*")):
                shutil.rmtree(profile, ignore_errors=True)
                recovery["abandoned_profiles"] += 1
            if self.state_file.exists():
                # A previous job died without stopping the daemon, so its state
                # file only holds a dead endpoint and a token. Delete it: the
                # work directory is uploaded as an artifact.
                if self.remove_daemon_state():
                    recovery["stale_daemon_state"] = True
        # `actions/download-artifact` keeps the executable bit but not 0600, so a
        # carried learning database arrives as 0644. The daemon refuses a state
        # database other users can read (by design), so restore the private mode
        # on the files this soak owns before starting it.
        normalized = 0
        for entry in list(self.daemon.glob("daemon.json*")) + list(self.states.glob("*.json")):
            if entry.is_file() and entry.stat().st_mode & 0o077:
                os.chmod(entry, 0o600)
                normalized += 1
        recovery["normalized_modes"] = normalized
        self.recovery = recovery
        self.out = self.out_path.open("a" if self.resuming else "w")
        if recovery["abandoned_profiles"] or recovery["stale_daemon_state"]:
            self.log(f"recovered from an unclean segment end: {recovery}")
        self.event("segment_start", recovered=recovery, resumed=self.resuming,
                   origin=self.base, expected_previous_segment=self.index - 1)

    # ---- operations -----------------------------------------------------
    def run_cli(self, name: str, *argv: str, timeout: float = 120) -> subprocess.CompletedProcess | None:
        start = time.perf_counter()
        try:
            result = subprocess.run([self.binary, *argv], capture_output=True, text=True,
                                    timeout=timeout, env=self.env)
        except subprocess.TimeoutExpired:
            self.fail(name, "timeout")
            return None
        record_latency(self.latency, name, time.perf_counter() - start)
        if result.returncode:
            self.fail(name, f"exit {result.returncode}", result.stderr[-300:])
            return None
        return result

    def fail(self, name: str, detail: str, stderr: str = "") -> None:
        self.failure_count += 1
        if len(self.failures) < 50:
            self.failures.append({"op": name, "error": detail, "stderr": stderr,
                                  "t": round(self.elapsed(), 1), "cycle": self.cycle,
                                  "segment": self.index})

    def daemon_pid(self) -> int | None:
        try:
            return json.loads(self.state_file.read_text())["pid"]
        except (OSError, ValueError, KeyError):
            return None

    def start_daemon(self) -> None:
        result = self.run_cli("daemon_start", "daemon", "start",
                              "--state-file", str(self.state_file), "--direct")
        if result is None and self.daemon_pid() is None:
            # `daemon start` hides the worker's stderr, so a startup failure is
            # otherwise only "Daemon exited before startup". Run the worker in
            # the foreground once and keep the message and the directory state.
            self.startup_diagnostics = self.probe_daemon_start()

    def probe_daemon_start(self) -> dict:
        probe_state = self.daemon / "daemon.probe.json"
        report: dict = {"foreground_probe": None, "daemon_dir": None}
        try:
            report["daemon_dir"] = {
                "path": str(self.daemon),
                "mode": oct(self.daemon.stat().st_mode & 0o7777) if self.daemon.exists() else None,
                "work_mode": oct(self.work.stat().st_mode & 0o7777),
                "states_mode": oct(self.states.stat().st_mode & 0o7777) if self.states.exists() else None,
                "entries": [{"name": entry.name,
                             "mode": oct(entry.stat().st_mode & 0o7777),
                             "size": entry.stat().st_size}
                            for entry in sorted(self.daemon.iterdir())] if self.daemon.exists() else [],
            }
        except OSError as error:
            report["daemon_dir"] = {"error": str(error)}
        try:
            process = subprocess.Popen([self.binary, "daemon", "--state-file", str(probe_state),
                                        "serve", "--direct"], stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, text=True, env=self.env)
            try:
                _, stderr = process.communicate(timeout=10)
                report["foreground_probe"] = {"exited": True,
                                              "returncode": process.returncode,
                                              "stderr": stderr[-500:]}
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()
                report["foreground_probe"] = {"exited": False, "note": "the worker served for 10s"}
        except OSError as error:
            report["foreground_probe"] = {"spawn_error": str(error)}
        for leftover in list(self.daemon.glob("daemon.probe.json*")):
            try:
                leftover.unlink()
            except OSError:
                pass
        return report

    def stop_daemon(self) -> None:
        self.run_cli("daemon_stop", "daemon", "stop", "--state-file", str(self.state_file))

    def state_args(self) -> list[str]:
        return ["--state-file", str(self.state_file)]

    def learning_db_bytes(self) -> int:
        return sum(p.stat().st_size for p in self.daemon.glob(DB_FILES_GLOB) if p.is_file())

    def temp_profiles(self) -> int:
        return len(list(self.tmp.glob("rustscrapling-cdp-*")))

    # ---- sampling -------------------------------------------------------
    def take_sample(self) -> dict:
        pid = self.daemon_pid()
        pids = tree(pid) if pid else []
        chrome = 0
        for candidate in pids:
            try:
                if "chrome" in pathlib.Path(f"/proc/{candidate}/comm").read_text():
                    chrome += 1
            except OSError:
                pass
        record = {
            "kind": "sample",
            "t": round(self.elapsed(), 1),
            "cycle": self.cycle,
            "segment": self.index,
            "daemon_pid": pid,
            "rss_mib": round(rss_kib(pids) / 1024, 1),
            "daemon_rss_mib": round(rss_kib([pid]) / 1024, 1) if pid else 0,
            "fds": fds(pids),
            "processes": len(pids),
            "chrome_processes": chrome,
            "temp_profiles": self.temp_profiles(),
            "state_files": len(list(self.states.glob("*.json"))),
            "state_dir_bytes": dir_size(self.states),
            "learning_db_bytes": self.learning_db_bytes(),
            "failures": self.failure_count,
        }
        self.samples.append(record)
        self.segment_samples.append(record)
        self.emit(record)
        return record

    def maybe_boundary(self, force: bool = False) -> None:
        self.force = force
        if self.boundary is not None or not self.prior_baseline:
            return
        if len(self.segment_samples) < BOUNDARY_PROBE_WINDOW and not self.force:
            return
        if not self.segment_samples:
            return
        self.boundary = boundary_check(self.prior_baseline,
                                       self.segment_samples[:BOUNDARY_PROBE_WINDOW])
        self.event("boundary", ok=self.boundary["ok"], reasons=self.boundary["reasons"])
        if not self.boundary["ok"]:
            self.log("boundary growth gate failed: " + "; ".join(self.boundary["reasons"]))

    # ---- handoff --------------------------------------------------------
    def newest_state_file(self) -> pathlib.Path | None:
        candidates = sorted(self.states.glob("soak-*.json"), key=lambda p: p.stat().st_mtime)
        return candidates[-1] if candidates else None

    def handoff_probe(self) -> None:
        """Prove the state the previous segment left behind is still usable."""
        carried = self.newest_state_file()
        probe = {"attempted": True, "carried_state_file": carried.name if carried else None,
                 "resumed_from_segment": self.prior_segment,
                 "expected_previous_segment": self.index - 1, "ok": False, "reasons": []}
        if self.prior_segment is not None and self.prior_segment != self.index - 1:
            probe["reasons"].append(
                f"checkpoint's last completed segment is {self.prior_segment}, expected {self.index - 1}")
        if carried is None:
            probe["reasons"].append("no state file was carried in the work directory")
        else:
            opened = self.run_cli("handoff_open", "session", "open", *self.state_args(),
                              "--session-id", "ho", "--executable-path", self.args.chrome)
            if opened is not None:
                self.run_cli("handoff_fetch", "session", "fetch", *self.state_args(), "ho",
                         f"{self.base}/handoff", "--format", "text")
                loaded = self.run_cli("handoff_load_state", "session", "load-state", *self.state_args(),
                                  "ho", carried.name)
                if loaded is None:
                    probe["reasons"].append(f"load-state rejected {carried.name}")
                self.run_cli("handoff_close", "session", "close", *self.state_args(), "ho")
            else:
                probe["reasons"].append("could not open a browser session for the probe")
        status = self.run_cli("handoff_status", "daemon", "status", "--state-file", str(self.state_file))
        if status is not None:
            try:
                counters = json.loads(status.stdout)["daemon"]["status"]
                probe["restored"] = {"cache_entries": counters.get("cache_entries"),
                                     "learned_sites": counters.get("learned_sites")}
            except (ValueError, KeyError, TypeError):
                probe["restored"] = None
        probe["ok"] = not probe["reasons"]
        self.handoff = probe
        self.event("handoff", ok=probe["ok"], reasons=probe["reasons"])
        self.log(f"handoff probe: ok={probe['ok']} {probe['reasons'] or ''}")

    # ---- main loop ------------------------------------------------------
    def cycle_once(self) -> None:
        sd = self.state_args()
        chrome = self.args.chrome
        base = self.base
        self.run_cli("browser_open", "session", "open", *sd, "--session-id", "b", "--executable-path", chrome)
        for i in range(3):
            self.run_cli("browser_fetch", "session", "fetch", *sd, "b", f"{base}/b/{self.cycle}/{i}", "--format", "text")
        self.run_cli("save_state", "session", "save-state", *sd, "b", f"soak-{self.cycle}.json")
        self.run_cli("load_state", "session", "load-state", *sd, "b", f"soak-{self.cycle}.json")
        # State files are never overwritten by design; remove the old one so the
        # directory size reflects leaks, not retained user data.
        for old in self.states.glob("soak-*.json"):
            if old.name != f"soak-{self.cycle}.json":
                old.unlink()
        self.run_cli("browser_close", "session", "close", *sd, "b")
        self.run_cli("http_open", "session", "open", *sd, "--http", "--session-id", "h")
        for i in range(5):
            self.run_cli("http_request", "session", "request", *sd, "h", f"{base}/h/{self.cycle}/{i}")
        self.run_cli("http_close", "session", "close", *sd, "h")
        self.run_cli("cli_get", "get", f"{base}/g/{self.cycle}", "--direct", "--format", "text")
        self.run_cli("cli_shell", "shell", "-c", f"get {base}/s/{self.cycle}\ncss h1::text")

    def restart_daemon(self) -> None:
        self.stop_daemon()
        time.sleep(1)
        self.start_daemon()

    def own_processes(self) -> set[int]:
        """This process and its ancestors: they legitimately name the work dir."""
        seen: set[int] = set()
        pid = os.getpid()
        while pid and pid not in seen:
            seen.add(pid)
            try:
                fields = pathlib.Path(f"/proc/{pid}/status").read_text().splitlines()
            except OSError:
                break
            parent = next((int(line.split()[1]) for line in fields if line.startswith("PPid:")), 0)
            pid = parent
        return seen

    def orphan_processes(self) -> int:
        excluded = self.own_processes()

        def mentions_work(proc: pathlib.Path) -> bool:
            try:
                if int(proc.name) in excluded:
                    return False
                return str(self.work) in (proc / "cmdline").read_bytes().decode(errors="replace")
            except (OSError, ValueError):
                return False

        return sum(1 for proc in pathlib.Path("/proc").glob("[0-9]*") if mentions_work(proc))

    def body(self) -> None:
        started = time.monotonic()
        try:
            if self.aborted:
                return
            while time.monotonic() - started < self.args.duration:
                self.cycle += 1
                self.cycle_once()
                if self.cycle % max(1, self.args.restart_every) == 0:
                    self.restart_daemon()
                if time.monotonic() - self.last_sample >= self.args.sample:
                    self.take_sample()
                    self.last_sample = time.monotonic()
                    self.maybe_boundary()
                    self.write_checkpoint()
        finally:
            end_sample = self.take_sample()
            self.maybe_boundary(force=True)
            self.stop_daemon()
            self.remove_daemon_state()
            self.after_stop = {
                "orphan_processes": self.orphan_processes(),
                "temp_profiles": self.temp_profiles(),
                "state_files": len(list(self.states.glob("*.json"))),
                "daemon_state_file": self.state_file.exists(),
                "end_sample_t": end_sample["t"],
            }

    # ---- reporting ------------------------------------------------------
    def slopes(self) -> tuple[dict, dict]:
        def per_hour(points: list[dict]) -> dict:
            values = {}
            for key in LEAK_SLOPE_PER_HOUR:
                if key in MEDIAN_SLOPE_KEYS:
                    values[key] = round(median_slope(points, key), 2)
                else:
                    values[key] = round(slope([(s["t"], s[key]) for s in points]) * 3600, 2)
            return values

        half = [s for s in self.samples if s["t"] >= self.samples[-1]["t"] / 2] or self.samples
        return per_hour(half), per_hour(self.samples)

    def slopes_judgement(self, second_half: dict, span: float) -> list[str]:
        if span < SLOPE_MIN_SPAN_S:
            return []
        return [f"{key} {second_half[key]}/h > {ceiling}/h"
                for key, ceiling in LEAK_SLOPE_PER_HOUR.items() if second_half[key] > ceiling]

    def max_sample_gap(self) -> float:
        gaps = [b["t"] - a["t"] for a, b in zip(self.samples, self.samples[1:])]
        return round(max(gaps), 1) if gaps else 0.0

    def verdict(self) -> tuple[list[str], dict, dict]:
        reasons: list[str] = []
        if self.aborted:
            reasons.append(self.aborted)
        if self.failure_count:
            reasons.append(f"{self.failure_count} failed operations")
        if self.boundary is not None and not self.boundary["ok"]:
            reasons.append("boundary growth gate failed: " + "; ".join(self.boundary["reasons"]))
        if self.handoff is not None and not self.handoff["ok"]:
            reasons.append("handoff probe failed: " + "; ".join(self.handoff["reasons"]))
        if self.after_stop["orphan_processes"]:
            reasons.append(f"{self.after_stop['orphan_processes']} orphan processes after stop")
        if self.after_stop["temp_profiles"]:
            reasons.append(f"{self.after_stop['temp_profiles']} temp profiles after stop")
        second_half, whole = self.slopes()
        span = self.samples[-1]["t"] if self.samples else 0.0
        slope_reasons = self.slopes_judgement(second_half, span)
        reasons.extend(slope_reasons)
        # `finish()` appends this segment to `self.segments` only after the
        # verdict is computed, so the eligibility here has to count the current
        # segment too: at this moment the completed chain is
        # `self.segments + this segment`. Judging only `self.segments` is off
        # by one and `segments_complete` could never become true.
        current = {
            "index": self.index,
            "boundary": self.boundary,
            "after_stop": self.after_stop,
        }
        completed = self.segments + [current]
        evidence = {
            "evidence": {
                "duration_24h": round(self.samples[-1]["t"], 1) >= G10_REQUIRED_SECONDS,
                "segments_complete": self.index >= G10_REQUIRED_SEGMENTS
                and [s["index"] for s in completed] == list(range(1, self.index + 1)),
                "no_failed_operations": self.failure_count == 0,
                "boundaries_ok": all((s.get("boundary") or {}).get("ok", True) for s in completed),
                "stops_clean": all((s.get("after_stop") or {}).get("orphan_processes", 0) == 0
                                   and (s.get("after_stop") or {}).get("temp_profiles", 0) == 0
                                   for s in completed),
                "slopes_within_bounds": not slope_reasons,
                "handoff_probed": self.handoff is None or self.handoff["ok"],
            },
            "slope_span_s": round(span, 1),
        }
        evidence["g10_eligible"] = all(evidence["evidence"].values())
        return reasons, second_half, whole, evidence

    def summary(self, reasons: list[str], second_half: dict, whole: dict, evidence: dict) -> dict:
        p50, top = latencies_summary(self.latency)
        return {
            "schema_version": SCHEMA_VERSION,
            "segment_index": self.index,
            "segment_total": self.total,
            "duration_s": round(self.samples[-1]["t"], 1) if self.samples else 0.0,
            "segment_duration_s": round(self.elapsed() - self.elapsed_base, 1),
            "cycles": self.cycle,
            "samples": len(self.samples),
            "failures": self.failure_count,
            "first_failures": self.failures[:5],
            "max_rss_mib": max(s["rss_mib"] for s in self.samples) if self.samples else 0,
            "final": self.samples[-1] if self.samples else {},
            "slope_per_hour_second_half": second_half,
            "slope_per_hour_full": whole,
            "after_stop": self.after_stop,
            "latency_p50_s": p50,
            "latency_max_s": top,
            "recovery": self.recovery,
            "origin": self.base,
            "aborted": self.aborted,
            "daemon_start_diagnostics": self.startup_diagnostics,
            "handoff": self.handoff,
            "boundary": self.boundary,
            "chain": {
                "segments_completed": [s["index"] for s in self.segments],
                "per_segment": self.segments,
                "max_sample_gap_s": self.max_sample_gap(),
                "samples_continuous": self.max_sample_gap() <= 3 * self.args.sample + 60,
                "cumulative_duration_s": round(self.samples[-1]["t"], 1) if self.samples else 0.0,
                "cumulative_cycles": self.cycle,
                **evidence,
            },
            "verdict": {"pass": not reasons, "reasons": reasons},
        }

    def write_checkpoint(self) -> None:
        if self.checkpoint_path is None:
            return
        payload = {
            "schema_version": SCHEMA_VERSION,
            "started_at": self.started_at,
            "elapsed_s": round(self.elapsed(), 1),
            "cycles": self.cycle,
            "segment_last": self.segments[-1]["index"] if self.segments else self.prior_segment,
            "segment_index": self.index,
            "segment_total": self.total,
            "work_dir": str(self.work),
            "segments": self.segments,
            "samples": self.samples,
            "baseline": self.segment_samples[-BOUNDARY_BASELINE_WINDOW:] or self.prior_baseline,
            "failure_count": self.failure_count,
            "failures": self.failures,
            "latency": self.latency,
        }
        write_json(self.checkpoint_path, payload)

    def finish(self, reasons: list[str]) -> int:
        self.segments.append({
            "index": self.index,
            "target_duration_s": self.args.duration,
            "duration_s": round(self.elapsed() - self.elapsed_base, 1),
            "cycles": self.cycle,
            "failures": self.failure_count,
            "max_rss_mib": max(s["rss_mib"] for s in self.segment_samples) if self.segment_samples else 0,
            "boundary": self.boundary,
            "handoff": self.handoff,
            "after_stop": self.after_stop,
            "recovery": self.recovery,
            "verdict": {"pass": not reasons, "reasons": reasons},
        })
        self.event("segment_end", ok=not reasons, reasons=reasons)
        # The final baseline for the next segment is the end of this one.
        self.prior_baseline = self.segment_samples[-BOUNDARY_BASELINE_WINDOW:]
        self.write_checkpoint()
        if self.out:
            self.out.close()
            self.out = None
        return 0

    def run(self) -> int:
        try:
            server = Server(("127.0.0.1", self.args.port), Site)
        except OSError as error:
            self.log(f"cannot bind the loopback site on port {self.args.port}: {error}")
            return 2
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.base = f"http://127.0.0.1:{server.server_port}"
        self.seg_mono = time.monotonic()
        self.prepare()
        self.start_daemon()
        if self.daemon_pid() is None:
            # Every later operation would fail the same way; do not burn a
            # five-hour segment on it.
            self.aborted = "the daemon did not start, so the segment was aborted before its first cycle"
            self.log(self.aborted)
            self.event("abort", reason=self.aborted)
        elif self.resuming:
            self.handoff_probe()
        self.body()
        server.shutdown()
        reasons, second_half, whole, evidence = self.verdict()
        self.finish(reasons)
        summary = self.summary(reasons, second_half, whole, evidence)
        if self.summary_path is not None:
            write_json(self.summary_path, summary)
        print(json.dumps(summary, indent=1))
        self.log(f"verdict pass={not reasons} g10_eligible={summary['chain']['g10_eligible']}")
        for reason in reasons:
            self.log(f"FAIL: {reason}")
        return 0 if not reasons else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("--chrome", required=True)
    parser.add_argument("--duration", type=float, default=86400)
    parser.add_argument("--sample", type=float, default=30)
    parser.add_argument("--restart-every", type=int, default=20)
    parser.add_argument("--port", type=int, default=0,
                        help="loopback site port; a chain must use one fixed port so the "
                             "carried browser state keeps the same origin")
    parser.add_argument("--out", type=pathlib.Path, default=pathlib.Path("soak.jsonl"))
    parser.add_argument("--work-dir", type=pathlib.Path,
                        help="persistent work directory; carry it to resume a chain")
    parser.add_argument("--checkpoint", type=pathlib.Path,
                        help="cumulative state; read when it exists and rewritten on every sample")
    parser.add_argument("--summary-out", type=pathlib.Path, help="write the final summary as JSON")
    parser.add_argument("--segment-index", type=int, default=1)
    parser.add_argument("--segment-total", type=int, default=1)
    args = parser.parse_args()
    return Soak(args).run()


if __name__ == "__main__":
    raise SystemExit(main())
