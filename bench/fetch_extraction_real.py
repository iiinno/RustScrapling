#!/usr/bin/env python3
"""Fetch the G-07 real-page corpus (Plan G-07) into a directory of HTML files.

This script is meant to run inside `.github/workflows/g07-extraction.yml`, not
on a development machine: the pages are downloaded once, stored as an artifact
and then committed as a frozen snapshot so the evaluation itself needs no
network access.

  python3 bench/fetch_extraction_real.py \
      --sources fixtures/extraction/real/sources.json \
      --out fixtures/extraction/real/pages \
      --manifest fixtures/extraction/real/MANIFEST.json

Rules (see fixtures/extraction/real/SOURCES.md):
  * one request per URL, at least `--delay` seconds apart (default 1.5 s);
  * a descriptive User-Agent that names the project;
  * no login, no cookies, no JavaScript; a redirect is followed once;
  * a response larger than `max_bytes` is recorded as excluded, not stored,
    because truncating HTML would change the extraction task.
Exit status is 1 when fewer than `min_pages` usable pages were fetched.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import pathlib
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

USER_AGENT = (
    "RustScrapling-G07-bench/1.0 (one-off documentation corpus fetch; "
    "+https://github.com/iiinno/RustScrapling)"
)


def parse_args() -> argparse.Namespace:
    root = pathlib.Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--sources", type=pathlib.Path, default=root / "fixtures/extraction/real/sources.json"
    )
    parser.add_argument(
        "--out", type=pathlib.Path, default=root / "fixtures/extraction/real/pages"
    )
    parser.add_argument(
        "--manifest", type=pathlib.Path, default=root / "fixtures/extraction/real/MANIFEST.json"
    )
    parser.add_argument("--delay", type=float, default=1.5)
    parser.add_argument("--timeout", type=float, default=45.0)
    parser.add_argument("--only", nargs="*", default=None, help="fetch only these slugs")
    return parser.parse_args()


def request_url(url: str) -> str:
    """Percent-encode non-ASCII path/query characters, keep the URL structure."""
    split = urllib.parse.urlsplit(url)
    path = urllib.parse.quote(split.path, safe="/%:@!$&'()*+,;=~-._")
    query = urllib.parse.quote(split.query, safe="=&%:@!$'()*+,;/?~-._")
    return urllib.parse.urlunsplit((split.scheme, split.netloc, path, query, ""))


def decode(body: bytes, content_type: str) -> str:
    charset = "utf-8"
    for part in content_type.split(";"):
        name, _, value = part.strip().partition("=")
        if name.lower() == "charset" and value:
            charset = value.strip().strip('"')
    try:
        return body.decode(charset, errors="replace")
    except LookupError:
        return body.decode("utf-8", errors="replace")


def fetch(url: str, timeout: float) -> tuple[str, str, int, bytes]:
    request = urllib.request.Request(
        url,
        headers={
            "User-Agent": USER_AGENT,
            "Accept": "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
            "Accept-Language": "en;q=0.8,ja;q=0.7,de;q=0.5,fr;q=0.5",
            "Accept-Encoding": "identity",
        },
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        body = response.read()
        return response.geturl(), response.headers.get_content_type() + "; " + (
            response.headers.get("Content-Type") or ""
        ), response.status, body


def main() -> int:
    args = parse_args()
    corpus = json.loads(args.sources.read_text(encoding="utf-8"))
    declared = corpus["pages"]
    wanted = set(args.only or [slug["slug"] for slug in declared])
    max_bytes = int(corpus.get("max_bytes", 512000))
    min_pages = int(corpus.get("min_pages", 40))
    args.out.mkdir(parents=True, exist_ok=True)

    records: list[dict] = []
    fetched = 0
    for index, entry in enumerate(declared):
        if entry["slug"] not in wanted:
            continue
        if index:
            time.sleep(args.delay)
        record = {
            "slug": entry["slug"],
            "url": entry["url"],
            "category": entry["category"],
            "lang": entry["lang"],
            "site": entry["site"],
            "license": entry["license"],
            "profile": entry["profile"],
        }
        target = args.out / f"{entry['slug']}.html"
        try:
            final_url, content_type, status, body = fetch(request_url(entry["url"]), args.timeout)
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            record.update(status=None, error=f"{type(error).__name__}: {error}")
            print(f"FAIL {entry['slug']}: {record['error']}", file=sys.stderr)
            records.append(record)
            continue
        record.update(
            status=status,
            final_url=final_url,
            bytes=len(body),
            fetched_at=datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat(),
        )
        if len(body) > max_bytes:
            record.update(excluded=True, reason=f"larger than {max_bytes} bytes")
            if target.exists():
                target.unlink()
            print(f"SKIP {entry['slug']}: {record['reason']}", file=sys.stderr)
            records.append(record)
            continue
        text = decode(body, content_type)
        target.write_text(text, encoding="utf-8")
        record.update(
            excluded=False,
            chars=len(text),
            sha256=hashlib.sha256(text.encode("utf-8")).hexdigest(),
        )
        fetched += 1
        print(f"OK   {entry['slug']}: {record['bytes']} bytes", file=sys.stderr)
        records.append(record)

    manifest = {
        "schema_version": 1,
        "generated_by": "bench/fetch_extraction_real.py",
        "generated_at": datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat(),
        "user_agent": USER_AGENT,
        "max_bytes": max_bytes,
        "storage": "pages/<slug>.html as returned by the server, UTF-8 re-encoded",
        "usable_pages": fetched,
        "declared_pages": len(declared),
        "pages": records,
    }
    args.manifest.write_text(
        json.dumps(manifest, indent=1, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print(f"fetched {fetched} usable pages (minimum {min_pages})", file=sys.stderr)
    if fetched < min_pages:
        print(f"error: fewer than {min_pages} usable pages", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
