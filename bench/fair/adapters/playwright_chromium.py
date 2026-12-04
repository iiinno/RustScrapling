"""素の Playwright + 同梱 Chromium (stealth 無し)。毎回ブラウザを起動する。
ブラウザの場所は PLAYWRIGHT_BROWSERS_PATH (run.py が bench-venv/browsers を渡す)。"""
from importlib.metadata import version

from _common import emit, emit_exception, parse_args, strip_query

args = parse_args()
ver = "playwright " + version("playwright")
try:
    from playwright.sync_api import sync_playwright

    ms = args.timeout * 1000
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True)
        try:
            page = browser.new_page()
            page.set_default_timeout(ms)
            resp = page.goto(args.url, wait_until="load", timeout=ms)
            try:
                page.wait_for_load_state("networkidle", timeout=min(ms, 5000))
            except Exception:  # noqa: BLE001  networkidle に届かなくても、そこまでの本文を採る
                pass
            text = page.evaluate("() => document.body ? document.body.innerText : ''")
            emit(status=resp.status if resp else None, final_url=strip_query(page.url), text=text,
                 tier="browser", tool_version=ver)
        finally:
            browser.close()
except Exception as e:  # noqa: BLE001
    emit_exception(e, ver)
