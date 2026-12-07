#!/usr/bin/env python3
"""公平なベンチマークのハーネス (issue #94)。

ツールごとの adapter を子プロセスで実行し、1 試行 = 1 行の JSON Lines に記録する。
- 1 試行 30 秒 (超えたらプロセスグループごと KILL して timeout)。
- 1 URL につき既定 5 回。ツールの順番は URL と試行ごとに回転させる (時間窓の交絡を均す)。
- 判定は verdict.py の 8 値 (ok/captcha/consent/block/throttle/empty/error/timeout)。経路の失敗は error_route 列。
- ピーク RSS (プロセスツリーの RSS 合計の最大値) と CPU 時間 (wait4 の rusage) を測る。
- 本文は記録しない。失敗した試行の本文の先頭 400 文字だけ、コミットしない failures ファイルに残す。

使い方は bench/fair/README.md。venv の python (psutil 入り) で実行する。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from datetime import datetime, timezone
from importlib.metadata import PackageNotFoundError, version as pkg_version
from pathlib import Path
from urllib.parse import urlsplit

import psutil

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
ADAPTERS = HERE / "adapters"
sys.path.insert(0, str(HERE))
from verdict import decide  # noqa: E402



def _find_venv() -> Path:
    """リポジトリ (worktree でも可) から親をたどって _workspace/bench-venv を探す。"""
    for base in [REPO, *REPO.parents]:
        if (base / "_workspace" / "bench-venv").is_dir():
            return base / "_workspace" / "bench-venv"
    return REPO / "_workspace" / "bench-venv"


DEFAULT_VENV = _find_venv()
RS_BIN = os.environ.get("RUSTSCRAPLING_BIN", "/home/inouemasaki/services/research-stack/bin/rustscrapling")
RS_OBSCURA = os.environ.get("RUSTSCRAPLING_OBSCURA_PATH", "/home/inouemasaki/services/research-stack/bin/obscura")
RS_CHROME = os.environ.get(
    "RUSTSCRAPLING_CHROME_PATH",
    "/home/inouemasaki/services/research-stack/chrome/chrome-156.0.8078.80-linux64/chrome-linux64/chrome")

# name -> adapter とその条件。needs: venv のブラウザ置き場が要るか。
TOOLS = {
    "rustscrapling_cold": {"script": "rustscrapling_cold.py", "rs": True, "state": "cold",
                           "desc": "RustScrapling CLI `auto --direct`。毎回起動、daemon なし"},
    "rustscrapling_warm": {"script": "rustscrapling_warm.py", "rs": True, "state": "warm", "daemon": True,
                           "desc": "RustScrapling CLI `auto` + 専用 daemon (run.py が起動・停止)"},
    "rustscrapling_warm_nohedge": {
        "script": "rustscrapling_warm_nohedge.py", "rs": True, "state": "warm", "daemon": True,
        "daemon_env": {"RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES": "0"},
        "desc": "RustScrapling CLI `auto` + 専用 daemon (投機的並走なし: RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES=0)",
    },
    "scrapling_fetcher": {"script": "scrapling_fetcher.py", "state": "cold",
                          "desc": "本家 Scrapling v0.5 Fetcher"},
    "scrapling_stealthy": {"script": "scrapling_stealthy.py", "state": "cold", "browser": True,
                           "desc": "本家 Scrapling v0.5 StealthyFetcher"},
    "curl_cffi": {"script": "curl_cffi_get.py", "state": "cold", "desc": "curl_cffi (impersonate=chrome)"},
    "playwright": {"script": "playwright_chromium.py", "state": "cold", "browser": True,
                   "desc": "素の Playwright Chromium"},
    "camoufox": {"script": "camoufox_firefox.py", "state": "cold", "browser": True, "desc": "Camoufox"},
    "crawl4ai": {"script": "crawl4ai_crawl.py", "state": "cold", "browser": True, "crawl4ai": True,
                 "desc": "Crawl4AI (enable_stealth)"},
}


# ---------------------------------------------------------------- 計測

def _tree_rss(root: psutil.Process | None) -> int:
    if root is None:
        return 0
    total = 0
    try:
        procs = [root] + root.children(recursive=True)
    except psutil.Error:
        return 0
    for p in procs:
        try:
            total += p.memory_info().rss
        except psutil.Error:
            pass
    return total


def _tree_cpu(root: psutil.Process | None) -> float:
    if root is None:
        return 0.0
    total = 0.0
    try:
        procs = [root] + root.children(recursive=True)
    except psutil.Error:
        return 0.0
    for p in procs:
        try:
            t = p.cpu_times()
            total += t.user + t.system + getattr(t, "children_user", 0) + getattr(t, "children_system", 0)
        except psutil.Error:
            pass
    return total


def run_trial(argv: list[str], env: dict, timeout: float, cwd: str, daemon_pid: int | None = None) -> dict:
    """adapter を 1 回走らせる。戻り値: result(JSON|None)、elapsed_s、cpu_s、peak_rss_mb、timed_out、stderr_tail。"""
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        daemon = psutil.Process(daemon_pid) if daemon_pid else None
        cpu0 = _tree_cpu(daemon)
        t0 = time.perf_counter()
        proc = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f,
                                start_new_session=True)
        pgid = proc.pid  # start_new_session で自分がグループの先頭になる
        root = psutil.Process(proc.pid)
        stop = threading.Event()
        peak = [0]

        def sample():
            while not stop.is_set():
                peak[0] = max(peak[0], _tree_rss(root) + _tree_rss(daemon))
                stop.wait(0.02)

        th = threading.Thread(target=sample, daemon=True)
        th.start()
        timed_out = False
        ru = None
        while True:
            pid, _st, ru = os.wait4(proc.pid, os.WNOHANG)
            if pid:
                break
            if time.perf_counter() - t0 >= timeout:
                timed_out = True
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _pid, _st, ru = os.wait4(proc.pid, 0)
                break
            time.sleep(0.005)
        elapsed = time.perf_counter() - t0
        stop.set()
        th.join(timeout=1)
        proc.returncode = 0  # Popen の後始末が wait しないように
        try:  # adapter が残したブラウザなど、同じプロセスグループだけを掃除する
            os.killpg(pgid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        cpu = ru.ru_utime + ru.ru_stime + max(0.0, _tree_cpu(daemon) - cpu0)
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode("utf-8", "replace")
        stderr_tail = err_f.read().decode("utf-8", "replace")[-300:]
    result = None
    for line in reversed(stdout.strip().splitlines()):
        try:
            result = json.loads(line)
            break
        except json.JSONDecodeError:
            continue
    return {"result": result, "elapsed_s": round(elapsed, 3), "cpu_s": round(cpu, 3),
            "peak_rss_mb": round(peak[0] / 1048576, 1), "timed_out": timed_out, "stderr_tail": stderr_tail}


# ---------------------------------------------------------------- 環境と daemon

def base_env(venv: Path, tool: dict, tmp: str) -> dict:
    """子プロセスに渡す環境。env -i 相当で HOME / PATH / LANG だけ (LD_PRELOAD を持ち込まない)。"""
    env = {"HOME": os.environ["HOME"], "PATH": os.environ["PATH"], "LANG": "C.UTF-8", "TMPDIR": tmp}
    env["PLAYWRIGHT_BROWSERS_PATH"] = str(venv / "browsers")
    env["XDG_CACHE_HOME"] = str(venv / "cache")
    if tool.get("rs"):
        env["RUSTSCRAPLING_BIN"] = RS_BIN
        env["RUSTSCRAPLING_OBSCURA_PATH"] = RS_OBSCURA
        env["RUSTSCRAPLING_CHROME_PATH"] = RS_CHROME
    if tool.get("crawl4ai"):
        env["CRAWL4_AI_BASE_DIRECTORY"] = tmp
    return env


class Daemon:
    """自分専用の state ファイル (mode 700 のディレクトリ) で別の daemon を起動し、自分の PID だけを止める。"""

    def __init__(self, venv: Path, extra_env: dict[str, str] | None = None):
        self.dir = tempfile.mkdtemp(prefix="bench-fair-daemon-")  # mkdtemp は 0700
        self.state = os.path.join(self.dir, "state.json")
        self.pid: int | None = None
        self.extra_env = dict(extra_env or {})
        self.env = {"HOME": os.environ["HOME"], "PATH": os.environ["PATH"], "LANG": "C.UTF-8",
                    "RUSTSCRAPLING_OBSCURA_PATH": RS_OBSCURA, "RUSTSCRAPLING_CHROME_PATH": RS_CHROME}
        self.env.update(self.extra_env)

    def start(self):
        p = subprocess.run([RS_BIN, "daemon", "--state-file", self.state, "start", "--direct"], env=self.env,
                           capture_output=True, text=True, timeout=60)
        d = json.loads(p.stdout)
        self.pid = d["daemon"]["status"]["pid"]
        return d

    def stop(self):
        if self.pid is None:
            shutil.rmtree(self.dir, ignore_errors=True)
            return
        try:
            subprocess.run([RS_BIN, "daemon", "--state-file", self.state, "stop"], env=self.env,
                           capture_output=True, text=True, timeout=30)
        except Exception as e:  # noqa: BLE001
            print(f"daemon stop 失敗: {e}", file=sys.stderr)
        for _ in range(50):
            if not psutil.pid_exists(self.pid):
                break
            time.sleep(0.1)
        else:  # 自分が起動した PID だけを止める。pkill -f は使わない
            try:
                os.kill(self.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


# ---------------------------------------------------------------- メタデータ

def sha256_file(path: str) -> str | None:
    try:
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


def git(*args) -> str | None:
    try:
        return subprocess.run(["git", "-C", str(REPO), *args], capture_output=True, text=True, timeout=20).stdout.strip()
    except Exception:  # noqa: BLE001
        return None


def pkg(name: str) -> str | None:
    try:
        return pkg_version(name)
    except PackageNotFoundError:
        return None


def collect_meta(venv: Path, tools: list[str], args, urls_version) -> dict:
    env = {"HOME": os.environ["HOME"], "PATH": os.environ["PATH"], "LANG": "C.UTF-8"}

    def cmd_out(argv):
        try:
            return subprocess.run(argv, env=env, capture_output=True, text=True, timeout=20).stdout.strip()[:200]
        except Exception:  # noqa: BLE001
            return None

    cpu = None
    try:
        for line in open("/proc/cpuinfo"):
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    mem_kb = None
    try:
        mem_kb = int(open("/proc/meminfo").readline().split()[1])
    except (OSError, ValueError):
        pass
    camou = sorted(str(p.relative_to(venv / "cache")) for p in (venv / "cache" / "camoufox" / "browsers").glob("*/*")) \
        if (venv / "cache" / "camoufox" / "browsers").exists() else []
    status = git("status", "--porcelain")
    return {
        "schema": "rustscrapling-bench-fair/1",
        "started_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "git_commit": git("rev-parse", "HEAD"),
        "git_dirty": bool(status),
        "git_branch": git("rev-parse", "--abbrev-ref", "HEAD"),
        "urls_version": urls_version,
        "tools": tools,
        "iterations": args.iterations,
        "trial_timeout_s": args.timeout,
        "inter_trial_delay_s": args.delay,
        "concurrency": 1,
        "order": "URL ごとにシャッフル (seed 固定)、試行ごとにツール順を回転",
        "proxy": "なし",
        "network_note": args.network_note,
        "rustscrapling": {"bin": RS_BIN, "sha256": sha256_file(RS_BIN), "version": cmd_out([RS_BIN, "--version"]),
                          "chrome": cmd_out([RS_CHROME, "--version"]), "chrome_path": RS_CHROME,
                          "obscura_sha256": sha256_file(RS_OBSCURA)},
        "python": platform.python_version(),
        "packages": {n: pkg(n) for n in ("scrapling", "patchright", "playwright", "curl_cffi", "camoufox",
                                         "crawl4ai", "psutil")},
        "camoufox_browser": camou,
        "playwright_browsers": sorted(p.name for p in (venv / "browsers").glob("chromium*")) if (venv / "browsers").exists() else [],
        "os": platform.platform(),
        "kernel": platform.release(),
        "cpu_model": cpu,
        "cpu_count": os.cpu_count(),
        "mem_total_mb": mem_kb // 1024 if mem_kb else None,
        "resource_scope": "ピーク RSS = adapter 子プロセスのツリー (warm は daemon のツリーを加える) の RSS 合計の最大値 (20 ms 間隔)。"
                          "CPU 時間 = wait4 の rusage (待たれた子孫を含む) + warm は daemon ツリーの増分。親が別になったプロセスは含まない。",
    }


# ---------------------------------------------------------------- 本体

def load_urls(path: Path, only_ids, only_cats):
    d = tomllib.load(open(path, "rb"))
    entries = []
    skipped = 0
    for e in d["url"]:
        if e.get("allowed_for_testing", True) is False:
            skipped += 1
            continue
        if only_ids and e["id"] not in only_ids:
            continue
        if only_cats and e["category"] not in only_cats:
            continue
        entries.append(e)
    return d.get("version"), entries, skipped


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--urls", default=str(HERE / "urls.toml"))
    ap.add_argument("--tools", default=",".join(TOOLS), help="カンマ区切り。既定は全部")
    ap.add_argument("--ids", default="", help="URL の id (A01,B02 など) で絞る")
    ap.add_argument("--categories", default="", help="分類 (A,B,C,D) で絞る")
    ap.add_argument("--iterations", type=int, default=5, help="1 URL あたりの試行数")
    ap.add_argument("--timeout", type=float, default=30.0, help="1 試行の時間制限 (秒)")
    ap.add_argument("--delay", type=float, default=1.0, help="試行どうしの間隔 (秒)")
    ap.add_argument("--seed", type=int, default=94)
    ap.add_argument("--venv", default=os.environ.get("BENCH_VENV", str(DEFAULT_VENV)))
    ap.add_argument("--out", default=None, help="JSON Lines の出力先 (既定: bench/results/public/)")
    ap.add_argument("--failures-dir", default=str(REPO / "bench" / "results" / "failures"))
    ap.add_argument("--network-note", default="", help="回線の種類などを手で書く (IP アドレスは書かない)")
    ap.add_argument("--list", action="store_true", help="実行計画だけ表示して終わる")
    args = ap.parse_args(argv)

    venv = Path(args.venv)
    tools = [t for t in args.tools.split(",") if t]
    for t in tools:
        if t not in TOOLS:
            ap.error(f"未知のツール: {t} (候補: {', '.join(TOOLS)})")
    ver, entries, skipped = load_urls(Path(args.urls), set(filter(None, args.ids.split(","))),
                                      set(filter(None, args.categories.split(","))))
    rnd = random.Random(args.seed)
    rnd.shuffle(entries)
    if args.list:
        print(f"URL {len(entries)} 件 (規約制限で除外 {skipped} 件) × ツール {len(tools)} × {args.iterations} 回 "
              f"= {len(entries) * len(tools) * args.iterations} 試行")
        for e in entries:
            print(e["id"], e["url"])
        return 0

    stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    sha = (git("rev-parse", "--short", "HEAD") or "nogit")
    out = Path(args.out) if args.out else REPO / "bench" / "results" / "public" / f"fair-{stamp}-{sha}.jsonl"
    out.parent.mkdir(parents=True, exist_ok=True)
    fail_dir = Path(args.failures_dir)
    fail_dir.mkdir(parents=True, exist_ok=True)
    meta = collect_meta(venv, tools, args, ver)
    meta["urls_excluded_by_terms"] = skipped
    meta["urls_count"] = len(entries)
    meta["venv"] = "bench-venv"
    meta_path = out.with_suffix(".meta.json")
    py = str(venv / "bin" / "python")

    daemons: dict[str, Daemon] = {}
    warm_daemons_meta: dict[str, dict] = {}
    seq = 0
    warm_count = {t: 0 for t in tools}
    n = len(tools)
    try:
        for t in tools:
            if not TOOLS[t].get("daemon"):
                continue
            extra_env = TOOLS[t].get("daemon_env")
            d_proc = Daemon(venv, extra_env=extra_env)
            daemons[t] = d_proc
            started = d_proc.start()
            warm_daemons_meta[t] = {**started, "env": dict(extra_env)} if extra_env else started
            env_note = f", env={extra_env}" if extra_env else ""
            print(f"daemon 起動 [{t}] pid={d_proc.pid} (専用 state: {d_proc.state}{env_note})", file=sys.stderr)
        if warm_daemons_meta:
            meta["warm_daemons"] = warm_daemons_meta
            if "rustscrapling_warm" in warm_daemons_meta:
                meta["warm_daemon"] = warm_daemons_meta["rustscrapling_warm"]
            elif len(warm_daemons_meta) == 1:
                meta["warm_daemon"] = next(iter(warm_daemons_meta.values()))

        with open(out, "w", encoding="utf-8") as fo, open(fail_dir / (out.stem + ".failures.jsonl"), "w",
                                                          encoding="utf-8") as ff:
            for ui, e in enumerate(entries):
                host = urlsplit(e["url"]).hostname
                try:
                    socket.getaddrinfo(host, 443)
                    dns_ok = True
                except OSError:
                    dns_ok = False
                for trial in range(1, args.iterations + 1):
                    for k in range(n):
                        name = tools[(k + ui + trial) % n]
                        tool = TOOLS[name]
                        tool_daemon = daemons.get(name)
                        tmp = tempfile.mkdtemp(prefix="bench-fair-")
                        env = base_env(venv, tool, tmp)
                        if tool_daemon:
                            env["RUSTSCRAPLING_DAEMON_STATE_FILE"] = tool_daemon.state
                        argv_ = [py, str(ADAPTERS / tool["script"]), "--url", e["url"],
                                 "--timeout", str(max(1.0, args.timeout - 2))]
                        if tool.get("rs"):  # RustScrapling は自分の既定 timeout=30 で動かす (daemon 利用の条件)
                            argv_ = [py, str(ADAPTERS / tool["script"]), "--url", e["url"],
                                     "--timeout", str(args.timeout)]
                        try:
                            m = run_trial(argv_, env, args.timeout, tmp, tool_daemon.pid if tool_daemon else None)
                        finally:
                            shutil.rmtree(tmp, ignore_errors=True)
                        res = m["result"]
                        d = decide(e, res, harness_timeout=m["timed_out"],
                                   harness_error=None if res else "adapter_no_json")
                        if d["verdict"] in ("error", "timeout") and not dns_ok:
                            d["error_route"], d["error_kind"] = True, "dns"
                        seq += 1
                        warm_count[name] += 1
                        err = (res or {}).get("error") or {}
                        row = {
                            "seq": seq, "ts": datetime.now(timezone.utc).isoformat(timespec="seconds"),
                            "tool": name, "state": tool["state"],
                            "warm_index": warm_count[name] - 1 if tool["state"] == "warm" else None,
                            "url_id": e["id"], "category": e["category"], "url": e["url"], "trial": trial,
                            "verdict": d["verdict"], "error_route": d["error_route"], "error_kind": d["error_kind"],
                            "http_status": (res or {}).get("status"), "final_url": (res or {}).get("final_url"),
                            "tier": (res or {}).get("tier"), "text_chars": d["text_chars"],
                            "expected_found": d["expected_found"],
                            "expected_text_unverified": e.get("expected_text_unverified", False),
                            "elapsed_s": m["elapsed_s"], "cpu_s": m["cpu_s"], "peak_rss_mb": m["peak_rss_mb"],
                            "preflight_dns_ok": dns_ok,
                            "error_message": (err.get("message") or "")[:200] or None,
                            "tool_version": (res or {}).get("tool_version"),
                        }
                        fo.write(json.dumps(row, ensure_ascii=False) + "\n")
                        fo.flush()
                        if d["verdict"] != "ok":
                            ff.write(json.dumps({"seq": seq, "tool": name, "url_id": e["id"], "verdict": d["verdict"],
                                                 "text_head": ((res or {}).get("text") or "")[:400],
                                                 "stderr_tail": m["stderr_tail"]}, ensure_ascii=False) + "\n")
                            ff.flush()
                        print(f'[{seq}] {name:26} {e["id"]} #{trial} {d["verdict"]:8} {m["elapsed_s"]:6.2f}s '
                              f'rss={m["peak_rss_mb"]:.0f}MB', file=sys.stderr)
                        time.sleep(args.delay)
        meta["finished_at"] = datetime.now(timezone.utc).isoformat(timespec="seconds")
        meta["trials"] = seq
    finally:
        for d_proc in daemons.values():
            d_proc.stop()
        meta_path.write_text(json.dumps(meta, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"記録: {out}\n条件: {meta_path}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
