#!/usr/bin/env python3
"""Scoped SessionHandoff JSON loader plugin (contract_version: 1).

Reads only regular SessionHandoff JSON files located inside this plugin's
`sessions/` directory (no browser profile claims, no arbitrary path reads,
symlinks and directory traversal are rejected).
"""
import json
import os
import pathlib
import sys
import time

SESSIONS_DIR = pathlib.Path(__file__).resolve().parent
REQUIRED_HANDOFF_KEYS = {"origin_domain", "cookies", "user_agent", "extra_headers"}


def resolve_scoped_source(raw_source: str) -> pathlib.Path:
    if not raw_source or "\x00" in raw_source:
        raise ValueError("invalid source path")
    candidate = pathlib.Path(raw_source)
    if candidate.is_absolute():
        raise ValueError("source must be a relative filename inside sessions/")
    # Accept either "session_handoff_example.json" or "sessions/session_handoff_example.json".
    parts = candidate.parts
    if parts and parts[0] == "sessions":
        candidate = pathlib.Path(*parts[1:]) if len(parts) > 1 else pathlib.Path("")
    if not candidate.parts or any(part in ("..", ".", "") for part in candidate.parts):
        raise ValueError("source path escapes sessions/")
    full = SESSIONS_DIR / candidate
    if full.is_symlink():
        raise ValueError("refusing symlink source file")
    resolved = full.resolve(strict=True)
    if SESSIONS_DIR not in resolved.parents:
        raise ValueError("source path escapes sessions/")
    if not resolved.is_file():
        raise ValueError("source must be a regular file")
    return resolved


def load_handoff(path: pathlib.Path) -> dict:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    with os.fdopen(fd, "r", encoding="utf-8") as handle:
        data = json.load(handle)
    if not isinstance(data, dict) or not REQUIRED_HANDOFF_KEYS.issubset(data.keys()):
        raise ValueError("file is not a valid SessionHandoff JSON object")
    if not isinstance(data.get("cookies"), list) or not isinstance(data.get("extra_headers"), dict):
        raise ValueError("invalid SessionHandoff field types")
    return data


def main() -> None:
    try:
        req = json.loads(sys.stdin.read())
        action = req.get("action", "")
        payload = req.get("payload", {})
        if action == "health":
            print(json.dumps({"contract_version": 1, "ok": True, "data": {"ready": True, "scope": "sessions/"}}))
            return
        if action == "export_handoff":
            domain = str(payload.get("domain", "")).strip()
            if not domain:
                print(json.dumps({"contract_version": 1, "ok": False, "error": "domain is required"}))
                return
            source = str(payload.get("source", "session_handoff_example.json"))
            path = resolve_scoped_source(source)
            data = load_handoff(path)
            data["origin_domain"] = domain
            data["captured_at_unix_ms"] = int(time.time() * 1000)
            print(json.dumps({"contract_version": 1, "ok": True, "data": data}))
            return
        print(json.dumps({"contract_version": 1, "ok": False, "error": f"unknown action: {action}"}))
    except Exception as exc:
        print(json.dumps({"contract_version": 1, "ok": False, "error": str(exc)}))


if __name__ == "__main__":
    main()
