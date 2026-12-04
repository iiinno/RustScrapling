"""curl_cffi: TLS/HTTP2 指紋を Chrome に偽装した HTTP GET。JS は実行しない。"""
from importlib.metadata import version

from _common import emit, emit_exception, html_to_text, parse_args, strip_query

args = parse_args()
ver = "curl_cffi " + version("curl_cffi")
try:
    from curl_cffi import requests

    r = requests.get(args.url, impersonate="chrome", timeout=args.timeout, allow_redirects=True)
    emit(status=r.status_code, final_url=strip_query(r.url), text=html_to_text(r.text), tier="http",
         tool_version=ver)
except Exception as e:  # noqa: BLE001
    emit_exception(e, ver)
