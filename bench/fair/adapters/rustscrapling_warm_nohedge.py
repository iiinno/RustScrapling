"""RustScrapling、温まった状態 (投機的並走なし): run.py が起動した専用 daemon (RUSTSCRAPLING_MAX_SPECULATIVE_HEDGES=0) を使う。"""
from _rustscrapling import main

main(warm=True)
