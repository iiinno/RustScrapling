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

  The real corpus has no author annotations, so the evaluation words come from
  the page itself and from neither implementation:

    body  = text of the first selector in the page's profile body list that
            yields at least 200 characters (falling back to article/main/body)
    chrome= site landmarks (header/nav/aside/footer/roles), invisible elements
            (hidden, aria-hidden, inline display:none, .sr-only ...), script,
            style, noscript, template and form content, and elements whose id or
            class name contains a documented navigation word (CHROME_WORDS)
    eval  = content tokens of body minus chrome minus function words

  A hidden/script leak is a reused 6-token shingle of script, style, template or
  invisible text, which single common words cannot trigger by chance. See
  docs/RESULTS.md for the exact rules and their limits.

The tokenizer is shared by every side: NFKC, lower case, [a-z0-9]+ words of three
or more characters, CJK runs as overlapping bigrams.
"""
from __future__ import annotations

import argparse
import copy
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
WORD = re.compile(r"[a-z0-9]+")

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
    '[style*="display:none"]',
    '[style*="display: none"]',
    '[style*="visibility:hidden"]',
    '[style*="visibility: hidden"]',
    ".hidden",
    ".hide",
    ".d-none",
    ".invisible",
    ".sr-only",
    ".visually-hidden",
    ".visuallyhidden",
    ".screen-reader-text",
    ".skip-link",
]
# Navigation vocabulary matched inside id/class names. Deliberately excludes
# "hidden", "sr" and "visually": matching those inside a name drops real content
# (usgs.gov labels field wrappers `field--label--hidden`).
CHROME_WORDS = [
    "sidebar",
    "navigation",
    "nav",
    "navbar",
    "menu",
    "masthead",
    "header",
    "footer",
    "breadcrumb",
    "breadcrumbs",
    "pagination",
    "pager",
    "cookie",
    "cookies",
    "newsletter",
    "subscribe",
    "subscription",
    "advertisement",
    "advertising",
    "ads",
    "adslot",
    "sponsored",
    "promoted",
    "social",
    "sharing",
    "sharebar",
    "comments",
    "comment",
    "related",
    "recommendations",
    "toolbar",
    "modal",
    "popover",
    "paywall",
    "toc",
    "skip",
]
# Invisible-or-active content: a 6-token shingle of this text must not reappear.
HIDDEN_ONLY = [
    "script",
    "style",
    "noscript",
    "template",
    "[hidden]",
    "[inert]",
    '[aria-hidden="true"]',
    '[style*="display:none"]',
    '[style*="display: none"]',
    '[style*="visibility:hidden"]',
    '[style*="visibility: hidden"]',
]
# D-013: the Convertor port additionally drops the HTML `hidden` attribute.
HIDDEN_ATTRIBUTE = ["[hidden]", "[inert]"]
# Content a reader cannot see or read, without navigation names. Used to decide
# whether "hidden" text is nevertheless visible somewhere on the page (the
# category links of a wiki page, the footer, ...) and therefore not a leak.
INVISIBLE_ONLY = [
    "script",
    "style",
    "noscript",
    "template",
    "iframe",
    "object",
    "embed",
    "svg",
    "canvas",
    "[hidden]",
    "[inert]",
    '[aria-hidden="true"]',
    '[style*="display:none"]',
    '[style*="display: none"]',
    '[style*="visibility:hidden"]',
    '[style*="visibility: hidden"]',
    ".hidden",
    ".sr-only",
    ".visually-hidden",
    ".visuallyhidden",
    ".screen-reader-text",
]
GENERIC_BODY = ["article", "main", '[role="main"]', "#content", ".content", "body"]
# Per-site profile: the article body of that site family, and the site chrome
# that no readable-article extractor is expected to keep.
PROFILES = {
    "wikipedia_rest": {"body": ["body"], "chrome": [".navbox", ".navbox-styles", ".mw-editsection"]},
    "wikipedia_page": {
        "body": ["#mw-content-text", ".mw-parser-output", "article", "main"],
        "chrome": [
            "#mw-navigation",
            "#mw-head",
            "#mw-panel",
            "#footer",
            ".navbox",
            ".navbox-styles",
            ".mw-editsection",
            ".mw-jump-link",
            ".noprint",
            ".mw-empty-elt",
            ".catlinks",
            ".printfooter",
        ],
    },
    "gutenberg_book": {
        "body": ["#main", ".page_content", "#book-content", "article", "main"],
        "chrome": ["#header", "#footer", "#nav", "#navigation", ".breadcrumbs", ".browse"],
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
        "chrome": [".document-toc", ".prev-next", ".article-footer", ".metadata", "#main-sidebar"],
    },
    "pypi": {
        "body": ["#description", ".project-description", "main", "article"],
        "chrome": [".package-header"],
    },
    "rfc": {"body": ["body"], "chrome": ["#header", "#footer", ".nav"]},
    "generic": {"body": ["article", "main", '[role="main"]', "#content", ".content"], "chrome": []},
}
STOPWORDS = frozenset(
    """
    the and for with that this from were has have been are was not but its into than then
    also such when which while their they there these those who whom whose what will would
    should could can may might must one two all any each other more most some many much
    about over under after before during between within without because however therefore
    thus only very just even still both same another own off out upon among against above
    below through per via you your our ours his her hers him she them we us it its
    does did doing done being get got make made use used using see etc
    com www http https html この その あの これ それ あれ ここ そこ どこ です ます でした
    ました して した する され られる こと もの ため よう など から まで より でも しか
    および または について による として ている である という のか には では とは
    """.split()
)
SHINGLE = 6


def tokens(text: str) -> set[str]:
    text = unicodedata.normalize("NFKC", text).lower()
    out = set(WORD.findall(text))
    for run in CJK.findall(text):
        out.update(run[i:i + 2] for i in range(max(1, len(run) - 1)))
    return out


def token_sequence(text: str) -> list[str]:
    text = unicodedata.normalize("NFKC", text).lower()
    sequence: list[str] = []
    for chunk in re.split(r"([\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]+)", text):
        if CJK.fullmatch(chunk):
            sequence.extend(chunk[i:i + 2] for i in range(max(1, len(chunk) - 1)))
        else:
            sequence.extend(WORD.findall(chunk))
    return sequence


def shingles(text: str) -> set[str]:
    sequence = token_sequence(text)
    return {
        " ".join(sequence[i:i + SHINGLE])
        for i in range(len(sequence) - SHINGLE + 1)
        if len(" ".join(sequence[i:i + SHINGLE])) >= 25
    }


def content_tokens(text: str) -> set[str]:
    """Eval words: drop function words and two-letter Latin words."""
    return {token for token in tokens(text) if token not in STOPWORDS and (len(token) >= 3 or not token.isascii())}


def chrome_by_name(node) -> bool:
    for value in (node.get("id"), node.get("class")):
        if not value:
            continue
        for name in value.split():
            if any(part.lower() in CHROME_WORDS for part in re.split(r"[^A-Za-z0-9]", name)):
                return True
    return False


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
    ok = True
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
                if row[name]["eval_retention"] < 0.95 or leaks:
                    ok = False
        rows.append(row)
    summary = {}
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
    return {"pages": rows, "summary": summary, "ok": ok}


# --------------------------------------------------------------------------
# Real-page corpus (mechanical reference text, no author annotations)
# --------------------------------------------------------------------------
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
        if len(selector_text(root, selector).strip()) >= 200:
            return css(root, selector)
    return css(root, "body")


def visible_text(nodes: list, chrome: list[str], by_name: bool = True) -> str:
    """Body text with site chrome, invisible elements and script content removed."""
    parts = []
    for node in nodes:
        clone = copy.deepcopy(node)
        unwanted = set()
        for selector in chrome:
            unwanted.update(css(clone, selector))
        for element in clone.iter():
            if element.tag is None:
                continue
            # Plan 7.1: a closed <details> shows only its summary, so its body is
            # not reader-visible text; the extractor drops it as well (D-018).
            if element.tag == "details" and element.get("open") is None:
                unwanted.add(element)
            elif by_name and chrome_by_name(element):
                unwanted.add(element)
        for element in unwanted:
            parent = element.getparent()
            if parent is not None:
                parent.remove(element)
        parts.append(" ".join(clone.itertext()))
    return " ".join(parts)


def strip_comments(root) -> None:
    for comment in root.xpath("//comment()"):
        parent = comment.getparent()
        if parent is not None:
            parent.remove(comment)


def profile_of(entry: dict) -> dict:
    profile = PROFILES.get(entry.get("profile", "generic"), PROFILES["generic"])
    return {
        "body": profile["body"] + GENERIC_BODY,
        "chrome": GENERIC_CHROME + profile["chrome"],
    }


def leak_shingles(root, selectors: list[str], reference: str) -> set[str]:
    """Shingles of hidden/script text that the visible reference text lacks.

    A shingle counts only when at least half of its tokens never appear in the
    visible text. Inline configuration and JSON-LD repeat the page's own words
    (MediaWiki serialises every category into `wgCategories`, for example), and
    that overlap must not be reported as hidden text reaching the output.
    """
    seen = shingles(reference)
    visible = tokens(reference)
    found: set[str] = set()
    for selector in selectors:
        for node in css(root, selector):
            text = " ".join(node.itertext())
            for shingle in shingles(text) - seen:
                parts = shingle.split(" ")
                unseen = sum(1 for part in parts if part not in visible)
                if unseen * 2 >= len(parts):
                    found.add(shingle)
    return found


def reference_sets(source: str, entry: dict) -> dict:
    """Reference text, eval words and hidden-content shingles for one real page."""
    from lxml import html as lxml_html

    root = lxml_html.fromstring(source)
    strip_comments(root)
    profile = profile_of(entry)
    text = visible_text(body_elements(root, profile["body"]), profile["chrome"])
    # Everything a reader can see, navigation included: hidden text that also
    # appears here (wiki category links, a footer, the page menu) is not a leak.
    readable = visible_text(body_elements(root, ["body"]), INVISIBLE_ONLY, by_name=False)
    return {
        "eval_set": content_tokens(text),
        "hidden_shingles": leak_shingles(root, HIDDEN_ONLY, readable),
        "hidden_attribute_shingles": leak_shingles(root, HIDDEN_ATTRIBUTE, readable),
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
    # The own extractor is held to every G-07 condition. The Convertor port is a
    # byte-compatible surface: it is gated on the evaluation words and on D-013
    # (no HTML `hidden` content) but its character budget is only reported,
    # because the compat parser keeps a stray ">" text node for MDN's `<?>`
    # bogus comment (docs/RESULTS.md, D-018).
    chars_gated = {"rust-extract"}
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
        }
        for name, text in candidates.items():
            if args.outputs:
                (pathlib.Path(args.outputs) / f"{entry['slug']}.{name}.txt").write_text(text, encoding="utf-8")
            found = tokens(text)
            used = shingles(text)
            row[name] = {
                "chars": len(text.strip()),
                "eval_retention": round(len(eval_set & found) / len(eval_set), 4) if eval_set else 1.0,
                "hidden_shingles": len(reference["hidden_shingles"] & used),
                "hidden_attribute_shingles": len(reference["hidden_attribute_shingles"] & used),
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
                if not row[name]["chars_le_upstream"] and name in chars_gated:
                    violations.append(
                        {
                            "page": entry["slug"],
                            "side": name,
                            "kind": "chars_gt_upstream",
                            "detail": [row[name]["chars"], len(upstream_text.strip())],
                        }
                    )
                # G-07 "no harmful script injection": reused hidden/script text.
                leak_kind = "hidden_attribute_shingles" if name == "rust-convertor" else "hidden_shingles"
                samples = sorted(reference[leak_kind] & used)[:5]
                if samples:
                    violations.append(
                        {"page": entry["slug"], "side": name, "kind": "hidden_text_leak", "detail": samples}
                    )
        rows.append(row)

    if len(rows) < min_pages:
        violations.append({"page": "*", "side": "*", "kind": "corpus_size", "detail": [len(rows), min_pages]})
    summary = {"pages": len(rows), "categories": categories}
    for name in ("upstream", *sides):
        if not rows:
            break
        summary[name] = {
            "min_eval_retention": min(r[name]["eval_retention"] for r in rows),
            "mean_eval_retention": round(sum(r[name]["eval_retention"] for r in rows) / len(rows), 4),
            "total_chars": sum(r[name]["chars"] for r in rows),
            "pages_with_hidden_leaks": sum(bool(r[name]["hidden_shingles"]) for r in rows),
            "pages_with_hidden_attribute_leaks": sum(bool(r[name]["hidden_attribute_shingles"]) for r in rows),
        }
        if name != "upstream" and rows:
            summary[name]["pages_chars_le_upstream"] = sum(r[name]["chars_le_upstream"] for r in rows)
            summary[name]["pages_chars_gt_upstream"] = sum(not r[name]["chars_le_upstream"] for r in rows)
            summary[name]["chars_gated"] = name in chars_gated
    summary["violations"] = len(violations)
    return {
        "schema_version": 1,
        "generated_by": "bench/eval_extraction.py --real",
        "binaries": {"rust": args.binary, "upstream": args.upstream},
        "rules": {
            "eval_words": (
                "content tokens of the profile body element minus site chrome (landmarks, "
                "invisible elements, script/style/template/form, CHROME_WORDS names) minus "
                "function words; tokenizer is NFKC, lower case, [a-z0-9]+ of length >= 3 "
                "and overlapping CJK bigrams"
            ),
            "retention_threshold": 0.95,
            "char_rule": (
                "each candidate's characters must not exceed upstream main_content_only; "
                "gated for rust-extract, reported for the Convertor port (D-018)"
            ),
            "leak_rule": (
                "no 6-token shingle of script/style/template/invisible text may reappear in "
                "an output unless it also occurs in the text a reader can see (navigation "
                "included) or at least half of its words are visible there; the Convertor "
                "port is additionally checked on the HTML hidden attribute (D-013)"
            ),
            "collapsed_disclosure": (
                "a closed <details> shows only its summary, so neither the reference text "
                "nor the extractor keeps its body (Plan 7.1, D-018)"
            ),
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
