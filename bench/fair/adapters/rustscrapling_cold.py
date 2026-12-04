"""RustScrapling、冷えた状態: 毎回 CLI を新しく起動し、daemon を使わない。"""
from _rustscrapling import main

main(warm=False)
