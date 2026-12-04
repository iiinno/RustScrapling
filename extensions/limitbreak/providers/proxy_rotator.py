#!/usr/bin/env python3
"""Success-rate weighted proxy rotator with EWMA scoring (contract_version: 1).

Note: The Rust acquisition hot path uses `rustscrapling_fetch::limitbreak::WeightedProxyRotator`
directly to avoid per-request subprocess overhead (#48). This script remains available for
`rustscrapling plugin run` and follows the same private state file rules (0600, O_NOFOLLOW,
XDG state home, never /tmp).
"""
import json
import os
import pathlib
import sys
import time
import urllib.parse


def default_state_path() -> pathlib.Path:
    override = os.environ.get("LIMITBREAK_PROXY_STATE", "").strip()
    if override:
        return pathlib.Path(override)
    xdg = os.environ.get("XDG_STATE_HOME", "").strip()
    if xdg:
        return pathlib.Path(xdg) / "limitbreak" / "proxy_state.json"
    home = os.environ.get("HOME", "").strip()
    if home:
        return pathlib.Path(home) / ".local" / "state" / "limitbreak" / "proxy_state.json"
    raise RuntimeError("cannot resolve proxy state path: set LIMITBREAK_PROXY_STATE, XDG_STATE_HOME, or HOME")


def redact_proxy_key(proxy: str) -> str:
    parsed = urllib.parse.urlsplit(proxy)
    if not parsed.scheme or not parsed.hostname:
        return proxy
    host = parsed.hostname
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    netloc = f"{host}:{parsed.port}" if parsed.port is not None else host
    return urllib.parse.urlunsplit((parsed.scheme, netloc, parsed.path, "", ""))


def load_state(path: pathlib.Path) -> dict:
    if path.is_symlink():
        raise RuntimeError(f"refusing symlink proxy state path: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except FileNotFoundError:
        return {}
    with os.fdopen(fd, "r", encoding="utf-8") as handle:
        return json.load(handle)


def save_state(path: pathlib.Path, state: dict) -> None:
    if path.is_symlink():
        raise RuntimeError(f"refusing symlink proxy state path: {path}")
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    tmp = path.with_name(f"{path.name}.tmp-{os.getpid()}-{time.time_ns()}")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp, flags, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(state, handle, indent=2, sort_keys=True)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, path)
    except Exception:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def score_proxy(entry: dict, now: float) -> float:
    if entry.get("cooldown_until", 0) > now:
        return -1.0
    ok = entry.get("ok", 1)
    fail = entry.get("fail", 0)
    ewma_ms = entry.get("ewma_ms", 100.0)
    return (ok / max(1, ok + fail)) - (ewma_ms / 10000.0)


def main() -> None:
    try:
        req = json.loads(sys.stdin.read())
        action = req.get("action", "")
        payload = req.get("payload", {})
        state_path = default_state_path()
        state = load_state(state_path)
        now = time.time()

        if action == "health":
            print(json.dumps({"contract_version": 1, "ok": True, "data": {"tracked": len(state)}}))
            return
        if action == "select":
            proxies = payload.get("proxies", [])
            if not proxies:
                print(json.dumps({"contract_version": 1, "ok": False, "error": "no proxies provided"}))
                return
            ranked = sorted(
                proxies,
                key=lambda p: score_proxy(state.get(redact_proxy_key(p), {}), now),
                reverse=True,
            )
            print(json.dumps({"contract_version": 1, "ok": True, "data": {"selected": ranked[0], "ranked": ranked}}))
            return
        if action == "report":
            proxy = payload.get("proxy", "")
            if not proxy:
                print(json.dumps({"contract_version": 1, "ok": False, "error": "proxy is required"}))
                return
            key = redact_proxy_key(proxy)
            success = bool(payload.get("success", False))
            elapsed_ms = float(payload.get("elapsed_ms", 100.0))
            entry = state.get(key, {"ok": 0, "fail": 0, "ewma_ms": elapsed_ms, "cooldown_until": 0})
            if success:
                entry["ok"] += 1
                entry["cooldown_until"] = 0
            else:
                entry["fail"] += 1
                if entry["fail"] >= 3:
                    entry["cooldown_until"] = now + 60.0
            entry["ewma_ms"] = 0.3 * elapsed_ms + 0.7 * entry["ewma_ms"]
            state[key] = entry
            save_state(state_path, state)
            print(json.dumps({"contract_version": 1, "ok": True, "data": {"proxy": key, "stats": entry}}))
            return
        print(json.dumps({"contract_version": 1, "ok": False, "error": f"unknown action: {action}"}))
    except Exception as exc:
        print(json.dumps({"contract_version": 1, "ok": False, "error": str(exc)}))


if __name__ == "__main__":
    main()
