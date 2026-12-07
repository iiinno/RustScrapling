"""RustScrapling の CLI を呼ぶ共通部。cold / warm の違いは daemon を使うかだけ。"""
from __future__ import annotations

import json
import os
import subprocess

from _common import classify_error_text, emit, parse_args, strip_query

DEFAULT_BIN = "/home/inouemasaki/services/research-stack/bin/rustscrapling"


def main(warm: bool) -> None:
    args = parse_args()
    binary = os.environ.get("RUSTSCRAPLING_BIN", DEFAULT_BIN)
    env = dict(os.environ)
    if warm:
        if not env.get("RUSTSCRAPLING_DAEMON_STATE_FILE"):
            emit(error={"kind": "other",
                        "message": "RUSTSCRAPLING_DAEMON_STATE_FILE が未設定 (run.py が daemon を起動して渡す)"})
            return
        # --direct や既定外の timeout/retries を付けると CLI は daemon を使わない (daemon_compatible)。
        cmd = [binary, "auto", args.url]
    else:
        env.pop("RUSTSCRAPLING_DAEMON_STATE_FILE", None)
        cmd = [binary, "auto", args.url, "--direct"]
    try:
        p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=args.timeout + 5)
    except subprocess.TimeoutExpired:
        emit(error={"kind": "timeout", "message": "rustscrapling CLI が時間内に終わらなかった"})
        return
    raw_json = p.stdout.strip() or p.stderr.strip()
    try:
        d = json.loads(raw_json)
    except json.JSONDecodeError:
        emit(error={"kind": "other", "message": f"JSON でない出力 rc={p.returncode}: {p.stderr[-200:]}"})
        return
    if "error" in d:
        e = d["error"]
        msg = f'{e.get("kind")}: {e.get("message")}'
        kind = "timeout" if "timeout" in str(e.get("kind")) else classify_error_text(msg)
        emit(error={"kind": kind, "message": msg[:400]})
        return
    emit(status=d.get("status"), final_url=strip_query(d.get("url")),
         text=(d.get("content") or {}).get("text") or "", tier=d.get("tier"))
