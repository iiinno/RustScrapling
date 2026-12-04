#!/usr/bin/env python3
"""Schema AND functional round-trip verifier for bundled LimitBreak extensions."""
import json
import os
import pathlib
import stat
import subprocess
import sys
import tempfile
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[1]
REQUIRED_PLUGIN_KEYS = {"contract_version", "id", "kind", "version", "entry"}
VALID_KINDS = {"provider", "session", "playbook", "transform"}
REQUIRED_PLAYBOOK_KEYS = {"contract_version", "id", "domain_pattern"}
EXAMPLE_DOMAINS = ("example.org", "example.jp", "example.com")


def run_plugin(entry: str, req: dict, extra_env: dict | None = None) -> dict:
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    proc = subprocess.run(
        entry.split(),
        cwd=ROOT,
        env=env,
        input=json.dumps(req),
        text=True,
        capture_output=True,
        timeout=10,
        check=True,
    )
    return json.loads(proc.stdout)


def main() -> int:
    errors = []
    with tempfile.TemporaryDirectory(prefix="limitbreak-verify-") as tmpdir:
        state_file = pathlib.Path(tmpdir) / "proxy_state.json"
        env = {"LIMITBREAK_PROXY_STATE": str(state_file)}

        for p in sorted((ROOT / "providers").glob("*.plugin.json")) + sorted((ROOT / "sessions").glob("*.plugin.json")):
            try:
                data = json.loads(p.read_text(encoding="utf-8"))
                missing = REQUIRED_PLUGIN_KEYS - set(data.keys())
                if missing:
                    errors.append(f"{p.relative_to(ROOT)}: missing keys {sorted(missing)}")
                if data.get("contract_version") != 1:
                    errors.append(f"{p.relative_to(ROOT)}: contract_version must be 1")
                if data.get("kind") not in VALID_KINDS:
                    errors.append(f"{p.relative_to(ROOT)}: invalid kind {data.get('kind')}")
                resp = run_plugin(data["entry"], {"contract_version": 1, "action": "health", "payload": {}}, env)
                if not resp.get("ok"):
                    errors.append(f"{p.relative_to(ROOT)}: health check returned ok=false: {resp}")
            except Exception as e:
                errors.append(f"{p.relative_to(ROOT)}: {e}")

        # Functional round-trip checks
        try:
            r = run_plugin(
                "python3 providers/proxy_rotator.py",
                {"contract_version": 1, "action": "select", "payload": {"proxies": ["http://a:8080", "http://b:8080"]}},
                env,
            )
            assert r["ok"] and r["data"]["selected"] in ("http://a:8080", "http://b:8080")
            r_rep = run_plugin(
                "python3 providers/proxy_rotator.py",
                {"contract_version": 1, "action": "report", "payload": {"proxy": "http://u:secret@a:8080", "success": True, "elapsed_ms": 42.0}},
                env,
            )
            assert r_rep["ok"] and "secret" not in json.dumps(r_rep)
            assert state_file.exists()
            assert "secret" not in state_file.read_text(encoding="utf-8")
            if os.name == "posix":
                mode = stat.S_IMODE(state_file.stat().st_mode)
                assert mode == 0o600, f"expected 0600, got {oct(mode)}"

            r2 = run_plugin(
                "python3 providers/rustxng_search.py",
                {"contract_version": 1, "action": "search", "payload": {"query": "rust", "dry_run": True}},
                env,
            )
            assert r2["ok"] and r2["data"]["query"] == "rust"

            r3 = run_plugin(
                "python3 sessions/session_handoff_loader.py",
                {"contract_version": 1, "action": "export_handoff", "payload": {"domain": "docs.rs"}},
                env,
            )
            assert r3["ok"] and r3["data"]["origin_domain"] == "docs.rs"

            # Path traversal outside sessions/ must be refused
            r4 = run_plugin(
                "python3 sessions/session_handoff_loader.py",
                {"contract_version": 1, "action": "export_handoff", "payload": {"domain": "docs.rs", "source": "../README.md"}},
                env,
            )
            assert not r4["ok"], f"path traversal was not refused: {r4}"
        except Exception as e:
            errors.append(f"functional round-trip failed: {e}")

        # Real-site playbooks must not target example domains
        for p in sorted((ROOT / "playbooks").glob("*.playbook.json")):
            try:
                data = json.loads(p.read_text(encoding="utf-8"))
                missing = REQUIRED_PLAYBOOK_KEYS - set(data.keys())
                if missing:
                    errors.append(f"{p.relative_to(ROOT)}: missing keys {sorted(missing)}")
                if data.get("contract_version") != 1:
                    errors.append(f"{p.relative_to(ROOT)}: contract_version must be 1")
                pat = str(data.get("domain_pattern", "")).lower()
                if any(ex in pat for ex in EXAMPLE_DOMAINS):
                    errors.append(f"{p.relative_to(ROOT)}: example domain belongs under examples/playbooks/")
            except Exception as e:
                errors.append(f"{p.relative_to(ROOT)}: {e}")

        # Example playbooks still validated for schema
        for p in sorted((ROOT / "examples" / "playbooks").glob("*.playbook.example.json")):
            try:
                data = json.loads(p.read_text(encoding="utf-8"))
                missing = REQUIRED_PLAYBOOK_KEYS - set(data.keys())
                if missing:
                    errors.append(f"{p.relative_to(ROOT)}: missing keys {sorted(missing)}")
                if data.get("contract_version") != 1:
                    errors.append(f"{p.relative_to(ROOT)}: contract_version must be 1")
            except Exception as e:
                errors.append(f"{p.relative_to(ROOT)}: {e}")

        for p in sorted((ROOT / "profiles").glob("*.toml")):
            try:
                tomllib.loads(p.read_text(encoding="utf-8"))
            except Exception as e:
                errors.append(f"{p.relative_to(ROOT)}: {e}")

    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print("All LimitBreak schemas and functional plugin round-trip checks PASSED.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
