#!/usr/bin/env python3
"""Opt-in BYO API-key external challenge-solver hook template (contract_version: 1)."""
import json
import os
import sys


def main() -> None:
    req = json.loads(sys.stdin.read())
    action = req.get("action", "")
    if action == "health":
        configured = bool(os.environ.get("LIMITBREAK_SOLVER_API_KEY"))
        print(json.dumps({"contract_version": 1, "ok": True, "data": {"configured": configured}}))
        return
    if action == "solve":
        if not os.environ.get("LIMITBREAK_SOLVER_API_KEY"):
            print(json.dumps({"contract_version": 1, "ok": False, "error": "LIMITBREAK_SOLVER_API_KEY is not set"}))
            return
        print(json.dumps({"contract_version": 1, "ok": False, "error": "configure your external solver endpoint in challenge_hook.py"}))
        return
    print(json.dumps({"contract_version": 1, "ok": False, "error": f"unknown action: {action}"}))


if __name__ == "__main__":
    main()
