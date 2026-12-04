"""本家 Scrapling v0.5 の StealthyFetcher (patchright の Chromium)。毎回プロセスを起動する。

強い設定として network_idle と solve_cloudflare を有効にする (usestring 方式: 各ツールの強い設定を
adapter に固定して監査できるようにする)。timeout はミリ秒。
"""
from importlib.metadata import version

from _common import emit, emit_exception, parse_args, strip_query

args = parse_args()
ver = "scrapling " + version("scrapling") + " / patchright " + version("patchright")
try:
    from scrapling.fetchers import StealthyFetcher

    page = StealthyFetcher.fetch(args.url, headless=True, timeout=args.timeout * 1000, network_idle=True,
                                 solve_cloudflare=True)
    emit(status=page.status, final_url=strip_query(page.url),
         text=page.get_all_text(separator="\n", strip=True), tier="stealth-browser", tool_version=ver)
except Exception as e:  # noqa: BLE001
    emit_exception(e, ver)
