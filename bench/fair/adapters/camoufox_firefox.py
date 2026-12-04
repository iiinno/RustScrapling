"""Camoufox (指紋を差し替えた Firefox)。毎回ブラウザを起動する。バイナリは XDG_CACHE_HOME 以下 (bench-venv/cache)。"""
from importlib.metadata import version

from _common import emit, emit_exception, parse_args, strip_query

args = parse_args()
ver = "camoufox " + version("camoufox")
try:
    from camoufox.sync_api import Camoufox

    ms = args.timeout * 1000
    with Camoufox(headless=True) as browser:
        page = browser.new_page()
        page.set_default_timeout(ms)
        resp = page.goto(args.url, wait_until="load", timeout=ms)
        try:
            page.wait_for_load_state("networkidle", timeout=min(ms, 5000))
        except Exception:  # noqa: BLE001
            pass
        text = page.evaluate("() => document.body ? document.body.innerText : ''")
        emit(status=resp.status if resp else None, final_url=strip_query(page.url), text=text,
             tier="browser", tool_version=ver)
except Exception as e:  # noqa: BLE001
    emit_exception(e, ver)
