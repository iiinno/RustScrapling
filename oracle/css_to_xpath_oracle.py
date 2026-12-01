#!/usr/bin/env python3
"""Record pinned-upstream `css_to_xpath` outputs for fixtures.

Writes `fixtures/oracle/css_to_xpath/expected.json`: for every CSS selector in
`CASES`, the XPath `scrapling.core.translator.css_to_xpath` returns at the
Scrapling v0.5 pin, or the exception class it raises.

The reference translator is cssselect's `HTMLTranslator` plus Scrapling's
`::text` / `::attr()` pseudo-elements, so the expectations come from the
pinned `scrapling/core/translator.py` loaded against a pinned cssselect.
Scrapling's v0.5 dependency is `cssselect>=1.5.0`; this oracle pins 1.5.0
because that is the output format the rest of the crate already matches
(1.6.0 changed the descendant combinator to `descendant::`).

Usage:

    python3 oracle/css_to_xpath_oracle.py --upstream ../scrapling-v05-reference

Needs a Python that has the pinned `cssselect` wheels installed (plus
`typing_extensions` for `scrapling.core._types`). The Scrapling package itself
is not imported through its `__init__.py`; only `scrapling.core.translator`
and `scrapling.core._types` are loaded, so no fetch/browser extras are needed.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib
import json
import sys
import types
from pathlib import Path

from inventory_upstream import UPSTREAM_SHA, verify_source_tree

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "fixtures/oracle/css_to_xpath/expected.json"

CSSSELECT_VERSION = "1.5.0"
# sha256 of cssselect 1.5.0's source files, so a regenerated fixture cannot
# silently come from a different translator.
CSSSELECT_SHA256 = {
    "parser.py": "1606f51ce9ca4213f2460eafd9d640d87b3fe13c4a272739a0723de89d34985d",
    "xpath.py": "680b6a92edaecf3cc1e73ddc47345281641f2508df2e4bad174d070940775cb6",
}

CASES = [
    # type, universal, id, class
    "div",
    "*",
    "#main",
    "#37signals",
    ".a",
    ".a-1",
    "div.a.b",
    "*.a",
    "DIV",
    "P.FOO",
    "#main.a",
    # attribute operators
    "a[href]",
    "[HREF]",
    "a[href='/x']",
    'a[href="/x"]',
    "a[href='']",
    "[a=b]",
    'a[href~="x"]',
    "e[class~='a b']",
    "e[class~='']",
    "a[href|='x']",
    "a[href|='']",
    "a[href^='x']",
    "a[href^='']",
    "a[href$='xy']",
    "a[href$='']",
    "a[href*='x']",
    "a[href*='']",
    "a[href!='x']",
    "a[href!='']",
    'a[title="it\'s"]',
    "a[title='a\\'b']",
    "a[title='a\"b\\'c']",
    # namespaces
    "svg|circle",
    "svg|*",
    "*|div",
    "|div",
    "[ns|href]",
    "[*|href]",
    "a[*|href^='x']",
    "[a|b]",
    # combinators
    "div p",
    "div > p",
    "div + p",
    "div ~ p",
    "div p > span + a ~ b",
    "p.a::text",
    "div/*comment*/ p",
    "h1, h2",
    "div > *",
    # pseudo-classes: structure
    "p:first-child",
    "p:last-child",
    "p:only-child",
    "p:first-of-type",
    "p:last-of-type",
    "p:only-of-type",
    "p:empty",
    "p:root",
    ":root",
    "p:FIRST-CHILD",
    ":scope > div",
    # pseudo-classes: nth-*
    "p:nth-child(2)",
    "p:nth-child(0)",
    "p:nth-child(+2)",
    "p:nth-child(- 2)",
    "p:nth-child(2n)",
    "p:nth-child(2n+1)",
    "p:nth-child(2n-1)",
    "p:nth-child(odd)",
    "p:nth-child(even)",
    "p:nth-child(3n)",
    "p:nth-child(0n+5)",
    "p:nth-child(-n)",
    "p:nth-child(-n+3)",
    "p:nth-child(-2n+4)",
    "p:nth-last-child(2)",
    "p:nth-of-type(1)",
    "p:nth-of-type(2n)",
    "p:nth-last-of-type(3n+2)",
    # pseudo-classes: logical
    "p:not(.a)",
    "p:not(:first-child)",
    "p:not([href])",
    "p:not(*)",
    "p:is(.a, .b)",
    "p:where(.a)",
    "p:matches(.a)",
    "div:is(a, b)",
    "p:where(*)",
    "p:is(*, .a)",
    "div:has(a)",
    "div:has(> a)",
    "div:has(+ p)",
    "div:has(~ p)",
    "div:has(.a)",
    # pseudo-classes: functions and HTML states
    "p:contains(x)",
    'p:contains("x y")',
    "p:lang(en)",
    "p:lang(EN)",
    "a:link",
    "input:checked",
    "p:enabled",
    "p:disabled",
    "p:visited",
    "p:hover",
    "p:active",
    "p:focus",
    "p:target",
    # pseudo-elements
    "p::text",
    "a::attr(href)",
    "p::attr(CLASS)",
    "*::text",
    "*::attr(href)",
    "div *::text",
    "div *::attr(href)",
    "p.a::text",
    "div > *::text",
    "p:nth-of-type(1) ::text",
    "a::text",
    # escapes
    "#a\\.b",
    "d\\69 v",
    "p:contains(a\\62 c)",
    # syntax errors (SelectorSyntaxError)
    "",
    " ",
    ",",
    "p,",
    "p, ,q",
    "p:not(a b)",
    "div:has(a b)",
    "p:not()",
    "p:is(:scope)",
    "p::text::attr(x)",
    "p:not(:not(a))",
    "a::attr()",
    "a::attr(x, y)",
    "p:nth-child(2n+1 of .a)",
    "p:nth-of-type(*)",
    "a[href i]",
    "|href]",
    "[|href]",
    "p, )",
    # expression errors (ExpressionError)
    "p:visible",
    "p::before",
    "p::unknown(1)",
    "p:unknown()",
    "*:first-of-type",
    "svg|*:nth-of-type(1)",
    "p:contains(2)",
    "p:contains()",
    "p:lang()",
    "p:nth-child()",
    "p:nth-child(x)",
]


def load_pinned_translator(upstream: Path):
    """Import `scrapling.core.translator` without Scrapling's heavy `__init__`."""

    sys.path.insert(0, str(upstream))
    for name, path in (("scrapling", "scrapling"), ("scrapling.core", "scrapling/core")):
        module = types.ModuleType(name)
        module.__path__ = [str(upstream / path)]
        sys.modules[name] = module
    return importlib.import_module("scrapling.core.translator")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--check", action="store_true", help="compare instead of writing")
    args = parser.parse_args()

    upstream = args.upstream.resolve(strict=True)
    verify_source_tree(upstream)

    import cssselect

    if cssselect.__version__ != CSSSELECT_VERSION:
        raise SystemExit(
            f"cssselect {cssselect.__version__} installed; this oracle pins {CSSSELECT_VERSION}"
        )
    cssselect_dir = Path(cssselect.__file__).parent
    for name, expected in CSSSELECT_SHA256.items():
        actual = sha256(cssselect_dir / name)
        if actual != expected:
            raise SystemExit(f"cssselect/{name} sha256 {actual} != pinned {expected}")

    module = load_pinned_translator(upstream)
    translate = module.css_to_xpath

    from cssselect import ExpressionError, SelectorSyntaxError

    cases = []
    for css in CASES:
        try:
            cases.append({"css": css, "xpath": translate(css)})
        except SelectorSyntaxError:
            cases.append({"css": css, "error": "SelectorSyntaxError"})
        except ExpressionError:
            cases.append({"css": css, "error": "ExpressionError"})

    document = {
        "source": {
            "scrapling_sha": UPSTREAM_SHA,
            "scrapling_translator_sha256": sha256(upstream / "scrapling/core/translator.py"),
            "cssselect_version": CSSSELECT_VERSION,
            "cssselect_sha256": CSSSELECT_SHA256,
            "prefix": "descendant-or-self::",
        },
        "cases": cases,
    }
    text = json.dumps(document, indent=2, ensure_ascii=False) + "\n"

    if args.check:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            raise SystemExit(f"{OUT} is stale; rerun without --check")
        print(f"{OUT} matches the pinned upstream")
        return 0

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {len(cases)} cases to {OUT}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
