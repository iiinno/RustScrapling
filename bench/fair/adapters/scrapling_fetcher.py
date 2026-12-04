"""本家 Scrapling v0.5 の Fetcher (curl_cffi による HTTP + TLS 偽装)。毎回プロセスを起動する。"""
from importlib.metadata import version

from _common import emit, emit_exception, parse_args, strip_query

args = parse_args()
ver = "scrapling " + version("scrapling")
try:
    from scrapling.fetchers import Fetcher

    page = Fetcher.get(args.url, timeout=args.timeout, stealthy_headers=True, follow_redirects=True,
                       impersonate="chrome")
    emit(status=page.status, final_url=strip_query(page.url),
         text=page.get_all_text(separator="\n", strip=True), tier="http", tool_version=ver)
except Exception as e:  # noqa: BLE001  失敗は error として記録する (握りつぶさない)
    emit_exception(e, ver)
