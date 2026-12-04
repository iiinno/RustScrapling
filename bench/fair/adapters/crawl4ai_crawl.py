"""Crawl4AI。毎回プロセスとブラウザを起動する。設定の保存先は CRAWL4_AI_BASE_DIRECTORY (run.py が試行ごとの
一時 dir を渡す)。本文はこのツールの成果物である Markdown (raw_markdown) をそのまま使う。"""
import asyncio
from importlib.metadata import version

from _common import classify_error_text, emit, emit_exception, parse_args, strip_query

args = parse_args()
ver = "crawl4ai " + version("crawl4ai")


async def go():
    from crawl4ai import AsyncWebCrawler, BrowserConfig, CacheMode, CrawlerRunConfig

    browser_cfg = BrowserConfig(headless=True, verbose=False, enable_stealth=True)
    run_cfg = CrawlerRunConfig(cache_mode=CacheMode.BYPASS, page_timeout=int(args.timeout * 1000),
                               wait_until="load", verbose=False)
    async with AsyncWebCrawler(config=browser_cfg) as crawler:
        res = await crawler.arun(url=args.url, config=run_cfg)
    final = strip_query(getattr(res, "redirected_url", None) or res.url)
    if not res.success:
        msg = (res.error_message or "")[:400]
        emit(status=res.status_code, final_url=final,
             error={"kind": classify_error_text(msg), "message": msg}, tool_version=ver)
        return
    md = res.markdown
    text = getattr(md, "raw_markdown", None) or str(md or "")
    emit(status=res.status_code, final_url=final, text=text, tier="browser", tool_version=ver)


try:
    asyncio.run(go())
except Exception as e:  # noqa: BLE001
    emit_exception(e, ver)
