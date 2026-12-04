"""RustScrapling、温まった状態: run.py が起動した専用 daemon (RUSTSCRAPLING_DAEMON_STATE_FILE) を使う。"""
from _rustscrapling import main

main(warm=True)
