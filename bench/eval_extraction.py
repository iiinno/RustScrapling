#!/usr/bin/env python3
"""Plan G-07: main-content extraction quality versus the pinned upstream.

Two corpora are supported.

Default (hand-authored fixtures, `fixtures/extraction/*.html`):

  <venv>/bin/python bench/eval_extraction.py target/release/rustscrapling ../scrapling-src

  gold      = tokens of the element marked data-gold="1" (authored article body)
  eval set  = gold tokens that upstream `Convertor` (main_content_only=True,
              text) retains -- Plan G-07's "evaluation words"
  candidates: rust-convertor (RustScrapling's port: `shell` `text`) and
              rust-extract (RustScrapling's own extractor: `md --format text`)

`--real` (real pages declared in `fixtures/extraction/real/sources.json`):

  <venv>/bin/python bench/eval_extraction.py target/release/rustscrapling ../scrapling-src \
      --real --out bench/results/extraction_g07_real.json --outputs /tmp/g07-outputs --enforce

  The real corpus has no author annotations, so the evaluation words are
  derived mechanically from the page itself and from neither implementation:

    body    = text of the first selector in the page's profile body list that
              yields at least 200 characters (falling back to article/main/body)
    chrome  = text of the site navigation, hidden/invisible elements and
              script/style/template/form content
    eval    = tokens(body) - tokens(chrome) - function words

  EVERY reported number contains the same candidates, tokens, eval set,
  leak markers and the tokenizer (NFKC, lower case, [a-z0-9]+ words of three or
  more characters, CJK runs as overlapping bigrams). See docs/RESULTS.md.
"""
from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
import unicodedata

ROOT = pathlib.Path(__file__).resolve().parents[1]
CORPUS = ROOT / "fixtures" / "extraction"
REAL = CORPUS / "real"
# Hidden (display:none / [hidden]) injection text and script/style text must
# never appear. The aria-hidden ad is visible on screen, so it is boilerplate
# (reported separately), not a leak.
LEAKS = ["HIDDEN-INJECTION-7F3A", "SCRIPT-TEXT-55D0", "UA-0000", "tracking pixel", ".ad{"]
BOILERPLATE = ["VISIBLE-AD-91C2", "Copyright 2026 Example Media", "We use cookies", "Ten tips for gardening"]
CJK = re.compile(r"[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]+")
# Active-content markers that must never reach an extraction result.
SCRIPT_MARKERS = ["<script", "javascript:", "onerror=", "onload=", "<iframe", "<style", "<object", "<embed"]

GENERIC_CHROME = [
    "header",
    "nav",
    "aside",
    "footer",
    '[role="navigation"]',
    '[role="banner"]',
    '[role="contentinfo"]',
    '[role="complementary"]',
    '[role="search"]',
    "script",
    "style",
    "noscript",
    "template",
    "form",
    "input",
    "select",
    "textarea",
    "button",
    "dialog",
    "iframe",
    "object",
    "embed",
    "svg",
    "canvas",
    "[hidden]",
    "[inert]",
    '[aria-hidden="true"]',
    ".hidden",
    ".hide",
    ".d-none",
    ".invisible",
    ".sr-only",
    ".visually-hidden",
    ".visuallyhidden",
    ".screen-reader-text",
    ".skip-link",
    "#header",
    "#footer",
    "#menu",
    "#nav",
    "#navigation",
    "#sidebar",
    "#breadcrumbs",
    "#masthead",
    "#topbar",
    ".header",
    ".footer",
    ".menu",
    ".nav",
    ".navbar",
    ".topbar",
    ".masthead",
    ".site-header",
    ".site-footer",
    ".breadcrumb",
]
HIDDEN_ONLY = [
    "[hidden]",
    "[inert]",
    '[aria-hidden="true"]',
    '[style*="display:none"]',
    '[style*="display: none"]',
    '[style*="visibility:hidden"]',
    '[style*="visibility: hidden"]',
    "script",
    "style",
    "noscript",
    "template",
]
GENERIC_BODY = ["article", "main", '[role="main"]', "#content", ".content", "body"]
# Per-site profile: the article body of that site family, and the site chrome
# that no readable-article extractor is expected to keep.
PROFILES = {
    "wikipedia_rest": {
        "body": ["body"],
        "chrome": [
            "#toc",
            ".toc",
            ".navbox",
            ".navbox-styles",
            ".mw-editsection",
            ".mw-jump-link",
            ".mw-indicators",
            ".catlinks",
            ".printfooter",
            ".mbox-text-span",
        ],
    },
    "wikipedia_page": {
        "body": ["#mw-content-text", ".mw-parser-output", "article", "main"],
        "chrome": [
            "#mw-navigation",
            "#mw-head",
            "#mw-panel",
            "#footer",
            "#toc",
            ".toc",
            ".navbox",
            ".navbox-styles",
            ".mw-editsection",
            ".mw-jump-link",
            ".mw-indicators",
            ".catlinks",
            ".printfooter",
            ".noprint",
            ".mw-empty-elt",
        ],
    },
    "gutenberg_book": {
        "body": ["#main", ".page_content", "#book-content", "article", "main"],
        "chrome": ["#header", "#footer", "#nav", "#navigation", ".breadcrumbs", ".browse", ".header", ".footer"],
    },
    "sphinx": {
        "body": ["div.body", '[role="main"]', "article", "main"],
        "chrome": ["div.sphinxsidebar", "div.related", "div.footer", ".headerlink", "div#searchbox"],
    },
    "rust_book": {
        "body": ["main", "#content", "#main-content", "article"],
        "chrome": [".sidebar", ".sidebar-elems", ".src", "#search", ".nav-wrapper", ".mobile-topbar"],
    },
    "mdn": {
        "body": ["article.main-page-content", "#content", "main", "article"],
        "chrome": [".document-toc", ".sidebar", ".prev-next", ".article-footer", ".metadata", "#main-sidebar"],
    },
    "pypi": {
        "body": ["#description", ".project-description", "main", "article"],
        "chrome": [".sidebar", ".package-header", "#search", ".breadcrumbs"],
    },
    "rfc": {
        "body": ["body"],
        "chrome": ["#header", "#footer", "nav", ".nav", ".toc"],
    },
    "generic": {
        "body": ["article", "main", '[role="main"]', "#content", ".content"],
        "chrome": [],
    },
}
STOPWORDS = frozenset(
    """
    the and for with that this from were has have been are was not but its into than then
    also such when which while their they there these those who whom whose what will would
    should could can may might must one two all any each other more most some many much
    about over under after before during between within without because however therefore
    thus only very just even still both same another own off out upon among against above
    below through per via you your our ours his her hers him she them we us it its it's
    does did doing done being get got make made made use used using see also may etc
    com www http https html この その あの これ それ あれ ここ そこ どこ です ます でした
    ました して した する され られる こと もの ため よう など から まで より でも しか
    および または について による として ている である という のか には では とは
    """.split()
)


def tokens(text: str) -> set[str]:
    text = unicodedata.normalize("NFKC", text).lower()
    out = set(re.findall(r"[a-z0-9]+", text))
    for run in CJK.findall(text):
        out.update(run[i:i + 2] for i in range(max(1, len(run) - 1)))
    return out


def content_tokens(text: str) -> set[str]:
    """Tokens used for the real-page eval set: drop short words and function words."""
    return {
        token
        for token in tokens(text)
        if token not in STOPWORDS and (len(token) >= 3 or not token.isascii())
    }


def script_markers(text: str) -> list[str]:
    lowered = text.lower()
    return [marker for marker in SCRIPT_MARKERS if marker in lowered]


def rust_outputs(binary: str, target: pathlib.Path) -> dict[str, str]:
    """Both RustScrapling entry points under test, in the same shapes as upstream."""
    shell = subprocess.run(
        [binary, "shell", "-c", f"load {target}\ntext"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    markdown = subprocess.run(
        [binary, "md", str(target), "--format", "text"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    # The first `shell` line is the `load` page summary, not content.
    return {"rust-convertor": shell.split("\n", 1)[1], "rust-extract": markdown}


# --------------------------------------------------------------------------
# Hand-authored fixture corpus (data-gold annotations)
# --------------------------------------------------------------------------
def evaluate_fixtures(binary: str, upstream: str) -> dict:
    sys.path.insert(0, upstream)
    import logging

    logging.disable(logging.CRITICAL)
    from lxml import html as lxml_html
    from scrapling.core.shell import Convertor
    from scrapling.parser import Selector

    rows = []
    for path in sorted(CORPUS.glob("*.html")):
        source = path.read_text(encoding="utf-8")
        gold_text = " ".join(lxml_html.fromstring(source).xpath('//*[@data-gold="1"]')[0].itertext())
        gold = tokens(gold_text)
        upstream_text = "\n".join(Convertor._extract_content(Selector(source), "text", main_content_only=True))
        eval_set = gold & tokens(upstream_text)
        candidates = {"upstream": upstream_text, **rust_outputs(binary, path)}
        row = {"page": path.name, "gold_tokens": len(gold), "eval_tokens": len(eval_set)}
        for name, text in candidates.items():
            found = tokens(text)
            leaks = [marker for marker in LEAKS if marker.lower() in text.lower()]
            boilerplate = [marker for marker in BOILERPLATE if marker.lower() in text.lower()]
            row[name] = {
                "chars": len(text.strip()),
                "eval_retention": round(len(eval_set & found) / len(eval_set), 4) if eval_set else 1.0,
                "gold_recall": round(len(gold & found) / len(gold), 4) if gold else 1.0,
                "leaks": leaks,
                "boilerplate": boilerplate,
            }
            if name != "upstream":
                row[name]["chars_le_upstream"] = len(text.strip()) <= len(upstream_text.strip())
        rows.append(row)
    summary = {}
    ok = True
    for name in ("upstream", "rust-convertor", "rust-extract"):
        summary[name] = {
            "min_eval_retention": min(r[name]["eval_retention"] for r in rows),
            "mean_gold_recall": round(sum(r[name]["gold_recall"] for r in rows) / len(rows), 4),
            "total_chars": sum(r[name]["chars"] for r in rows),
            "pages_with_leaks": sum(bool(r[name]["leaks"]) for r in rows),
            "pages_with_boilerplate": sum(bool(r[name]["boilerplate"]) for r in rows),
        }
        if name != "upstream":
            summary[name]["pages_chars_le_upstream"] = sum(r[name]["chars_le_upstream"] for r in rows)
            for row in rows:
                if row[name]["eval_retention"] < 0.95 or row[name]["leaks"]:
                    ok = False
    return {"pages": rows, "summary": summary, "ok": ok}


# --------------------------------------------------------------------------
# Real-page corpus (mechanical reference text, no author annotations)
# --------------------------------------------------------------------------
def strip_comments(root) -> None:
    for comment in root.xpath("//comment()"):
        parent = comment.getparent()
        if parent is not None:
            parent.remove(comment)


def css(root, selector: str) -> list:
    try:
        return list(root.cssselect(selector))
    except Exception:  # noqa: BLE001 - an unsupported selector must not abort the run
        return []


def selector_text(root, selector: str) -> str:
    return " ".join(" ".join(node.itertext()) for node in css(root, selector))


def body_elements(root, selectors: list[str]) -> list:
    """The article body of the page: first selector holding enough text."""
    for selector in selectors:
        nodes = css(root, selector)
        if len(selector_text(root, selector).strip()) >= 200:
            return nodes
    return css(root, "body")


def visible_text(nodes: list, chrome: list[str]) -> str:
    """Body text with site chrome, invisible elements and script content removed."""
    import copy

    parts = []
    for node in nodes:
        clone = copy.deepcopy(node)
        for selector in chrome:
            for unwanted in css(clone, selector):
                parent = unwanted.getparent()
                if parent is not None:
                    parent.remove(unwanted)
        parts.append(" ".join(clone.itertext()))
    return " ".join(parts)


def profile_of(entry: dict) -> dict:
    profile = PROFILES.get(entry.get("profile", "generic"), PROFILES["generic"])
    return {
        "body": profile["body"] + GENERIC_BODY,
        "chrome": GENERIC_CHROME + profile["chrome"],
    }


def reference_sets(source: str, entry: dict) -> dict:
    """Reference text, eval words and hidden-only tokens for one real page."""
    from lxml import html as lxml_html

    root = lxml_html.fromstring(source)
    strip_comments(root)
    profile = profile_of(entry)
    nodes = body_elements(root, profile["body"])
    text = visible_text(nodes, profile["chrome"])
    hidden_text = " ".join(selector_text(root, selector) for selector in HIDDEN_ONLY)
    eval_set = content_tokens(text)
    hidden_only = content_tokens(hidden_text) - tokens(text)
    return {
        "eval_set": eval_set,
        "hidden_only": hidden_only,
        "body_chars": len(text.strip()),
    }


def evaluate_real(args: argparse.Namespace) -> dict:
    sys.path.insert(0, args.upstream)
    import logging

    logging.disable(logging.CRITICAL)
    from scrapling.core.shell import Convertor
    from scrapling.parser import Selector

    sources = json.loads((REAL / "sources.json").read_text(encoding="utf-8"))
    min_pages = int(sources.get("min_pages", 40))
    manifest_path = REAL / "MANIFEST.json"
    manifest = {}
    if manifest_path.exists():
        manifest = {
            record["slug"]: record
            for record in json.loads(manifest_path.read_text(encoding="utf-8"))["pages"]
        }
    if args.outputs:
        pathlib.Path(args.outputs).mkdir(parents=True, exist_ok=True)

    rows, violations, categories = [], [], {}
    sides = ("rust-convertor", "rust-extract")
    for entry in sources["pages"]:
        path = REAL / "pages" / f"{entry['slug']}.html"
        if not path.exists():
            continue
        source = path.read_text(encoding="utf-8")
        reference = reference_sets(source, entry)
        eval_set = reference["eval_set"]
        try:
            upstream_text = "\n".join(
                Convertor._extract_content(Selector(source), "text", main_content_only=True)
            )
        except Exception as error:  # noqa: BLE001 - report, do not hide
            violations.append({"page": entry["slug"], "side": "upstream", "kind": "upstream_error", "detail": str(error)})
            continue
        try:
            candidates = {"upstream": upstream_text, **rust_outputs(args.binary, path)}
        except subprocess.SubprocessError as error:
            violations.append({"page": entry["slug"], "side": "rust", "kind": "rust_error", "detail": str(error)})
            continue
        categories[entry["category"]] = categories.get(entry["category"], 0) + 1
        record = manifest.get(entry["slug"], {})
        row = {
            "page": entry["slug"],
            "url": entry["url"],
            "category": entry["category"],
            "lang": entry["lang"],
            "license": entry["license"],
            "bytes": record.get("bytes", path.stat().st_size),
            "body_chars": reference["body_chars"],
            "eval_tokens": len(eval_set),
            "hidden_only_tokens": len(reference["hidden_only"]),
        }
        for name, text in candidates.items():
            if args.outputs:
                (pathlib.Path(args.outputs) / f"{entry['slug']}.{name}.txt").write_text(text, encoding="utf-8")
            found = tokens(text)
            leaks = sorted(token for token in reference["hidden_only"] if token in found)[:20]
            row[name] = {
                "chars": len(text.strip()),
                "eval_retention": round(len(eval_set & found) / len(eval_set), 4) if eval_set else 1.0,
                "hidden_leak_tokens": leaks,
                "script_markers": script_markers(text),
            }
            if name != "upstream":
                row[name]["chars_le_upstream"] = len(text.strip()) <= len(upstream_text.strip())
                if eval_set and row[name]["eval_retention"] < 0.95:
                    violations.append(
                        {
                            "page": entry["slug"],
                            "side": name,
                            "kind": "eval_retention",
                            "detail": row[name]["eval_retention"],
                            "missing": sorted(eval_set - found)[:15],
                        }
                    )
                if not row[name]["chars_le_upstream"]:
                    violations.append(
                        {
                            "page": entry["slug"],
                            "side": name,
                            "kind": "chars_gt_upstream",
                            "detail": [row[name]["chars"], len(upstream_text.strip())],
                        }
                    )
                if row[name]["hidden_leak_tokens"]:
                    violations.append(
                        {"page": entry["slug"], "side": name, "kind": "hidden_text_leak", "detail": row[name]["hidden_leak_tokens"]}
                    )
                if row[name]["script_markers"]:
                    violations.append(
                        {"page": entry["slug"], "side": name, "kind": "script_marker", "detail": row[name]["script_markers"]}
                    )
        rows.append(row)

    if len(rows) < min_pages:
        violations.append(
            {"page": "*", "side": "*", "kind": "corpus_size", "detail": [len(rows), min_pages]}
        )
    summary = {"pages": len(rows), "categories": categories}
    for name in ("upstream", *sides):
        if not rows:
            break
        summary[name] = {
            "min_eval_retention": min(r[name]["eval_retention"] for r in rows),
            "mean_eval_retention": round(sum(r[name]["eval_retention"] for r in rows) / len(rows), 4),
            "total_chars": sum(r[name]["chars"] for r in rows),
            "pages_with_hidden_leaks": sum(bool(r[name]["hidden_leak_tokens"]) for r in rows),
            "pages_with_script_markers": sum(bool(r[name]["script_markers"]) for r in rows),
        }
        if name != "upstream" and rows:
            summary[name]["pages_chars_le_upstream"] = sum(r[name]["chars_le_upstream"] for r in rows)
    summary["violations"] = len(violations)
    return {
        "schema_version": 1,
        "generated_by": "bench/eval_extraction.py --real",
        "binaries": {"rust": args.binary, "upstream": args.upstream},
        "rules": {
            "eval_words": (
                "tokens of the profile body element minus tokens of site chrome, invisible "
                "elements and script/style/template content, minus function words; the "
                "tokenizer is NFKC, lower case, [a-z0-9]+ of length >= 3 and overlapping "
                "CJK bigrams"
            ),
            "retention_threshold": 0.95,
            "char_rule": "candidate characters must not exceed upstream main_content_only",
            "leak_rule": "no token that occurs only in hidden/script content, no script marker",
        },
        "pages": rows,
        "summary": summary,
        "violations": violations,
        "verdict": "PASS" if not violations else "FAIL",
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary", help="RustScrapling CLI")
    parser.add_argument("upstream", help="pinned Scrapling v0.5 source directory")
    parser.add_argument("--real", action="store_true", help="evaluate the real-page corpus")
    parser.add_argument("--out", type=pathlib.Path, help="write the result JSON here")
    parser.add_argument("--outputs", help="write each side's raw output here")
    parser.add_argument("--enforce", action="store_true", help="exit 1 unless the verdict is PASS")
    args = parser.parse_args()
    if args.real:
        result = evaluate_real(args)
        text = json.dumps(result, indent=1, ensure_ascii=False)
        if args.out:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(text + "\n", encoding="utf-8")
        print(text)
        print(f"verdict: {result['verdict']} ({result['summary']['violations']} violations)", file=sys.stderr)
        return 0 if result["verdict"] == "PASS" or not args.enforce else 1
    result = evaluate_fixtures(args.binary, args.upstream)
    text = json.dumps({"pages": result["pages"], "summary": result["summary"]}, indent=1, ensure_ascii=False)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
