"""adapter 共通部。adapter は「URL を受け取り、状態・最終 URL・本文テキストを JSON で標準出力に返す」。

出力 (1 行の JSON):
  {"status": int|null, "final_url": str|null, "text": str, "tier": str|null,
   "tool_version": str|null, "error": {"kind": "dns|route|timeout|other", "message": str}|null}
text は「見える文字」。HTML を返すだけのツールは html_to_text で、ブラウザ系は innerText で作る。
"""
from __future__ import annotations

import argparse
import json
import sys
from html.parser import HTMLParser
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from verdict import classify_error_text  # noqa: E402


def parse_args(extra=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--timeout", type=float, default=28.0, help="ツール自身に渡す時間制限 (秒)")
    if extra:
        extra(ap)
    return ap.parse_args()


def emit(status=None, final_url=None, text="", tier=None, tool_version=None, error=None):
    sys.stdout.write(json.dumps({"status": status, "final_url": final_url, "text": text, "tier": tier,
                                 "tool_version": tool_version, "error": error}, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def emit_exception(exc: BaseException, tool_version=None):
    msg = f"{type(exc).__name__}: {exc}"[:400]
    emit(error={"kind": classify_error_text(msg), "message": msg}, tool_version=tool_version)


class _TextParser(HTMLParser):
    SKIP = {"script", "style", "noscript", "template", "head", "svg"}

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts: list[str] = []
        self.depth = 0

    def handle_starttag(self, tag, attrs):
        if tag in self.SKIP:
            self.depth += 1

    def handle_endtag(self, tag):
        if tag in self.SKIP and self.depth:
            self.depth -= 1

    def handle_data(self, data):
        if not self.depth and data.strip():
            self.parts.append(data.strip())


def html_to_text(html: str) -> str:
    """JS を実行しないツール用の「見える文字」。title は head にあるので含めない。"""
    p = _TextParser()
    try:
        p.feed(html)
        p.close()
    except Exception:
        pass
    return "\n".join(p.parts)


def strip_query(url: str | None) -> str | None:
    """最終 URL はトークンが付きうるので、クエリとフラグメントを落として記録する。"""
    if not url:
        return url
    return url.split("#", 1)[0].split("?", 1)[0]
