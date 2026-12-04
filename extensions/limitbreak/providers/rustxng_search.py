#!/usr/bin/env python3
"""RustXNG / SearXNG search provider plugin (contract_version: 1 + CLI mode)."""
import json
import os
import sys
import urllib.parse
import urllib.request


def query_rustxng(query: str, endpoint: str, categories: str = "", language: str = "", limit: int = 10):
    if not query:
        return []
    params = {"q": query, "format": "json"}
    if categories:
        params["categories"] = categories
    if language:
        params["language"] = language
    sep = "&" if "?" in endpoint else "?"
    url = f"{endpoint}{sep}{urllib.parse.urlencode(params)}"
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=10) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    results = [
        {"url": item["url"], "title": item.get("title")}
        for item in data.get("results", [])
        if "url" in item
    ]
    return results[:limit]


def main() -> None:
    endpoint = os.environ.get("RUSTXNG_ENDPOINT", "http://127.0.0.1:8080/search")
    # CLI arg mode (compatible with `rustscrapling research --provider-cmd`)
    if len(sys.argv) > 1:
        results = query_rustxng(sys.argv[1], endpoint)
        print(json.dumps({"results": results}, ensure_ascii=False))
        return
    # Plugin contract v1 JSON-over-stdin/stdout mode
    raw = sys.stdin.read().strip()
    if not raw:
        print(json.dumps({"contract_version": 1, "ok": False, "error": "empty stdin"}))
        return
    req = json.loads(raw)
    action = req.get("action", "")
    payload = req.get("payload", {})
    if action == "health":
        print(json.dumps({"contract_version": 1, "ok": True, "data": {"endpoint": endpoint}}))
        return
    if action == "search":
        ep = payload.get("endpoint") or endpoint
        q = payload.get("query", "")
        if payload.get("dry_run"):
            print(json.dumps({"contract_version": 1, "ok": True, "data": {"results": [], "endpoint": ep, "query": q}}))
            return
        results = query_rustxng(
            q,
            ep,
            categories=payload.get("categories", ""),
            language=payload.get("language", ""),
            limit=int(payload.get("limit", 10)),
        )
        print(json.dumps({"contract_version": 1, "ok": True, "data": {"results": results}}, ensure_ascii=False))
        return
    print(json.dumps({"contract_version": 1, "ok": False, "error": f"unknown action: {action}"}))


if __name__ == "__main__":
    main()
