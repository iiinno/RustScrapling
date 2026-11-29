#!/usr/bin/env python3
"""Generate the `Selector.__init__` differential fixtures from the pinned
upstream Scrapling oracle.

Output: fixtures/selector_init.json

Each case parses one `content` (str or bytes) with an `encoding` label and a
`huge_tree` flag, exactly like `Selector.__init__`, and records the oracle's
outcome: the raised exception class (`ValueError`, `TypeError`, `LookupError`)
or the parsed tree summary (document element tag, first ``<p>`` text content,
element tag counts). The Rust test
`crates/rustscrapling-dom/tests/selector_init_oracle.rs` replays the same
cases through `parse_selector_content`.

Cases are restricted to behaviours that do not depend on the libxml2 minor
version: the CI runner links the system libxml2 (2.9.x) while the oracle
bundles 2.14.6, and meta-charset overriding of an explicit label, UTF-16 BOM
detection and the exact `huge_tree=False` limit counts differ between them
(measured 2026-11-30 with libxml2 2.9.14 and 2.14.6; see the W2 report).
The pinned cases cover the `Selector.__init__` contract itself: content
preprocessing (strip, NUL removal, empty input), the str/bytes split, the
encoding label handling and the error conditions.

Usage:
    /path/to/python-with-scrapling oracle/gen_selector_init.py
"""
import base64
import json
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "scrapling-src"))
from scrapling import Selector  # noqa: E402


def first_p_text(page):
    matches = page.css("p")
    if not matches:
        return None
    return matches.first.get_all_text()


def tag_counts(page):
    counts = {}
    root = page._root
    if isinstance(root, str) or not hasattr(root, "iter"):
        return counts
    for element in root.iter():
        if not isinstance(element.tag, str):
            continue
        counts[element.tag] = counts.get(element.tag, 0) + 1
    return counts


def summarize(content, encoding, huge_tree, keep_comments=False):
    """Run one case against the oracle and describe the outcome."""
    case = {"encoding": encoding, "huge_tree": huge_tree, "keep_comments": keep_comments}
    try:
        page = Selector(content, encoding=encoding, huge_tree=huge_tree, keep_comments=keep_comments)
    except Exception as error:  # noqa: BLE001
        case["error"] = type(error).__name__
        case["message"] = str(error)
        return case
    case["error"] = None
    case["root_tag"] = page.tag
    case["p_text"] = first_p_text(page)
    case["counts"] = tag_counts(page)
    return case


def main():
    cases = []

    def add(case_id, content, encoding="utf-8", huge_tree=True, keep_comments=False):
        entry = {
            "id": case_id,
            "encoding": encoding,
            "huge_tree": huge_tree,
            "keep_comments": keep_comments,
        }
        if isinstance(content, bytes):
            entry["kind"] = "bytes"
            entry["b64"] = base64.b64encode(content).decode("ascii")
        else:
            entry["kind"] = "str"
            entry["value"] = content
        entry.update(summarize(content, encoding, huge_tree, keep_comments))
        cases.append(entry)

    # ---- str content: strip, NUL removal, empty -> <html/> ----
    add("str-plain", "<p>hello</p>")
    add("str-utf8-nonascii", "<p>café 日本語</p>")
    add("str-nul-removed", "<p>a\x00b</p>")
    add("str-nul-only", "\x00")
    add("str-whitespace-only", "   \n\t ")
    add("str-empty", "")
    add("str-stripped", "  <p>x</p>\n\t")
    # The encoding label does not apply to str content: lxml always parses a
    # str as UTF-8 whatever the label says.
    add("str-encoding-ignored-ascii", "<p>café</p>", encoding="ascii")
    add("str-encoding-ignored-cp1252", "<p>café €</p>", encoding="cp1252")
    add("str-encoding-ignored-utf16", "<p>café</p>", encoding="utf-16")
    add("str-meta-charset-ignored",
        '<html><head><meta charset="iso-8859-1"></head><body><p>café</p></body></html>')

    # ---- bytes content: NUL removal, label to libxml2 ----
    add("bytes-utf8-nonascii", "<p>café 日本語</p>".encode("utf-8"))
    add("bytes-nul-removed", b"<p>a\x00b</p>")
    add("bytes-empty", b"")
    add("bytes-nul-only", b"\x00")
    # A declared label that libxml2 knows (iconv) decodes the bytes.
    add("bytes-cp1252-declared", "<p>café</p>".encode("cp1252"), encoding="cp1252")
    add("bytes-windows-1252-alias", "<p>café</p>".encode("cp1252"), encoding="windows-1252")
    add("bytes-shift-jis-declared", "<p>日本語</p>".encode("shift_jis"), encoding="shift_jis")
    # Without a matching label, an undecodable byte becomes U+FFFD. The same
    # replacement happens on libxml2 2.9 (unconverted bytes, lossy text) and
    # 2.14 (libxml2's own replacement), so the case is version-stable.
    add("bytes-cp1252-default", "<p>café</p>".encode("cp1252"))
    add("bytes-shift-jis-default", "<p>日本語</p>".encode("shift_jis"))
    # A UTF-8 BOM is consumed when the label is UTF-8; both libxml2 2.9 (CI)
    # and 2.14 (oracle) agree on that case. A BOM plus a forced non-UTF-8
    # label is version-divergent (2.9 keeps the BOM bytes as text in a
    # synthesized first <p>, 2.14 consumes it) and stays out of the fixture.
    add("bytes-bom-utf8", b"\xef\xbb\xbf<p>caf\xc3\xa9</p>")
    # A meta charset that agrees with the label changes nothing.
    add("bytes-meta-charset-utf8",
        b'<html><head><meta charset="utf-8"></head><body><p>caf\xc3\xa9</p></body></html>')

    # ---- huge_tree: the default lifts the libxml2 limits ----
    deep = "<div>" * 300 + "x" + "</div>" * 300
    add("huge-tree-depth-300-huge", deep)
    # huge_tree=False on a normal document changes nothing.
    add("huge-tree-false-normal", "<p>x</p>", huge_tree=False)

    # ---- keep_comments reaches the parser ----
    add("comments-dropped-default", "<p>x<!--c--></p>")
    add("comments-kept", "<p>x<!--c--></p>", keep_comments=True)

    # ---- error conditions: unknown encoding label ----
    add("error-unknown-label", b"<p>x</p>", encoding="not-a-codec")
    add("error-empty-label", b"<p>x</p>", encoding="")

    # ---- constructor errors that have no Rust representation ----
    # `Selector()` (no content, no root) raises ValueError and
    # `Selector(123)` raises TypeError; `SelectorContent` makes both
    # unrepresentable in Rust, so they are recorded here for the record only.
    try:
        Selector()
    except Exception as error:  # noqa: BLE001
        cases.append({
            "id": "record-missing-content-valueerror",
            "kind": "unrepresentable",
            "error": type(error).__name__,
            "message": str(error),
        })
    try:
        Selector(123)
    except Exception as error:  # noqa: BLE001
        cases.append({
            "id": "record-wrong-content-typeerror",
            "kind": "unrepresentable",
            "error": type(error).__name__,
            "message": str(error),
        })

    import lxml.etree
    import lxml
    out_path = os.path.join(os.path.dirname(__file__), "..", "fixtures", "selector_init.json")
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump({
            "generator": "oracle/gen_selector_init.py",
            "upstream": "95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0",
            "lxml_version": lxml.__version__,
            "libxml2_version": ".".join(str(part) for part in lxml.etree.LIBXML_VERSION),
            "cases": cases,
        }, f, ensure_ascii=False, indent=1)
    print(f"wrote {out_path} cases={len(cases)}")


if __name__ == "__main__":
    main()
