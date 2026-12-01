#!/usr/bin/env python3
"""Generate the `prettify` expectations for `upstream_prettify_parity.rs`.

The expected strings come from the same lxml call Scrapling v0.5 makes in
`Selector.prettify` (`scrapling/parser.py`):

    tostring(root, encoding="utf-8", pretty_print=True, method="html",
             with_tail=False).strip().decode("utf-8")

with `root` parsed the way `Selector.__init__` parses it (`lxml.html.HTMLParser`
with `recover=True, remove_blank_text=True, remove_comments=not keep_comments,
encoding="utf-8", compact=True, huge_tree=True, default_doctype=True`) and
selected with a CSS selector.

`tostring` must be the one from `lxml.etree`: Scrapling imports it there, and
`lxml.html.tostring` differs (it strips `<meta http-equiv="Content-Type">`
from the serialised string).

Usage, from the repository root:

    python3 -m venv /tmp/prettify-oracle
    /tmp/prettify-oracle/bin/pip install lxml cssselect
    /tmp/prettify-oracle/bin/python \
        crates/rustscrapling-select/tests/prettify_oracle.py \
        --out crates/rustscrapling-select/tests/fixtures/prettify.json

The generated file records the lxml and libxml2 versions that produced it;
the expectations are only valid for that libxml2 HTML printer (the port in
`crates/rustscrapling-select/src/pretty.rs` transcribes libxml2 2.14.6).
"""

import argparse
import json
import sys

UPSTREAM_REVISION = "95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0"

DOCUMENTS = {
    # Block and inline layout: the newline rules of htmlNodeDumpFormatOutput.
    "layout": {
        "html": (
            "<html><head><title>Layout</title></head><body>"
            "<main id='main'>"
            "<h1>Heading</h1>"
            "<p>Paragraph with <b>bold</b> and <span>inline</span> runs.</p>"
            "<ul><li>one</li><li>two<span>tail</span></li></ul>"
            "<div id='blocks'><div>first</div><div>second</div></div>"
            "<div id='single'><div>only child</div></div>"
            "<div id='mixed'>lead<span>inline</span></div>"
            "<table><tbody><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></tbody></table>"
            "<form><label>Name</label><input type='text'><button>Go</button></form>"
            "<pre>  spaced  </pre>"
            "<div id='script'><script>if (a < b && c) {}</script><style>a{color:red}</style></div>"
            "<div id='custom'><my-widget><em>a</em><em>b</em></my-widget></div>"
            "<article id='article'><header>h</header><section>s</section></article>"
            "<div id='voids'><img src='/a.png' alt='a'><br><hr><meta charset='utf-8'></div>"
            "</main></body></html>"
        ),
        "keep_comments": False,
    },
    # Attribute printing: escaping, quoting, boolean and empty values, URIs.
    "attributes": {
        "html": (
            "<html><body><div id='attrs'>"
            "<div id='plain' class='a b' data-x='1' title='plain'>plain</div>"
            "<div id='amp' title='a &amp; b &lt;c&gt;'>escaped</div>"
            "<div id='quote' title='say \"hi\"'>double</div>"
            "<div id='apostrophe' title=\"it's\">single</div>"
            "<div id='both' title='a \"b\" and a &#39;c&#39;'>both</div>"
            "<div id='server-side' data-mw='{&quot;parts&quot;:[&quot;1986年&lt;!-- note --&gt;7月&quot;]}'>ssi</div>"
            "<div id='brace' data-mw='&amp;{x}'>brace</div>"
            "<div id='empty' title='' data-empty=''>empty</div>"
            "<div id='valueless' hidden foo>valueless</div>"
            "<input id='checked' type='checkbox' checked><input id='disabled' disabled=''>"
            "<a id='url' href='/search?q=a b&amp;lang=ja#top'>search</a>"
            "<a id='url-tab' href='/a\tb'>tab</a>"
            "<a id='url-utf8' href='/café'>utf8</a>"
            "<a id='url-quote' href='/a\"b'>quote</a>"
            "<a id='named' name='anchor name'>named</a>"
            "<img id='src' src='/img a.png' alt=''>"
            "<form id='action' action='/post me'></form>"
            "<div id='name-not-a' name='plain name'>name</div>"
            "</div></body></html>"
        ),
        "keep_comments": False,
    },
    # Tags without children: void elements, `li`/`html`-style saveEndTag
    # elements and elements that keep their end tag.
    "edges": {
        "html": (
            "<html><body><div id='edges'>"
            "<ul id='empties'><li></li><li>x</li></ul>"
            "<select id='select'><option>a</option><option>b</option></select>"
            "<div id='spans'><span></span><span></span></div>"
            "<dl id='dl'><dt>t</dt><dd>d</dd></dl>"
            "<p id='empty-p'></p>"
            "</div></body></html>"
        ),
        "keep_comments": False,
    },
    # Comments survive only with keep_comments=True, as in Scrapling.
    "comments": {
        "html": (
            "<html><body><div id='comments'>"
            "<!--lead--><p>a</p><!--middle--><p>b</p><!--tail-->"
            "</div></body></html>"
        ),
        "keep_comments": True,
    },
}

CASES = [
    ("layout", "html"),
    ("layout", "body"),
    ("layout", "#main"),
    ("layout", "p"),
    ("layout", "ul"),
    ("layout", "li"),
    ("layout", "#blocks"),
    ("layout", "#single"),
    ("layout", "#mixed"),
    ("layout", "table"),
    ("layout", "tr"),
    ("layout", "form"),
    ("layout", "pre"),
    ("layout", "#script"),
    ("layout", "#custom"),
    ("layout", "#article"),
    ("layout", "#voids"),
    ("attributes", "#attrs"),
    ("attributes", "#plain"),
    ("attributes", "#amp"),
    ("attributes", "#quote"),
    ("attributes", "#apostrophe"),
    ("attributes", "#both"),
    ("attributes", "#server-side"),
    ("attributes", "#brace"),
    ("attributes", "#empty"),
    ("attributes", "#valueless"),
    ("attributes", "#checked"),
    ("attributes", "#url"),
    ("attributes", "#url-tab"),
    ("attributes", "#url-utf8"),
    ("attributes", "#url-quote"),
    ("attributes", "#named"),
    ("attributes", "#src"),
    ("attributes", "#action"),
    ("attributes", "#name-not-a"),
    ("edges", "#edges"),
    ("edges", "#empties"),
    ("edges", "#select"),
    ("edges", "#spans"),
    ("edges", "#dl"),
    ("edges", "#empty-p"),
    ("comments", "#comments"),
    ("comments", "p"),
]


def parse(html, keep_comments):
    from lxml.etree import HTMLParser
    from lxml.html import fromstring

    parser = HTMLParser(
        recover=True,
        remove_blank_text=True,
        remove_comments=not keep_comments,
        encoding="utf-8",
        compact=True,
        huge_tree=True,
        default_doctype=True,
    )
    return fromstring(html, parser=parser)


def prettify(element):
    from lxml.etree import tostring

    content = tostring(
        element,
        encoding="utf-8",
        pretty_print=True,
        method="html",
        with_tail=False,
    )
    return content.strip().decode("utf-8")


def build():
    import lxml
    from lxml import etree
    from lxml.cssselect import CSSSelector

    documents = {}
    for name, document in DOCUMENTS.items():
        documents[name] = {
            "html": document["html"],
            "keep_comments": document["keep_comments"],
        }

    cases = []
    roots = {name: parse(doc["html"], doc["keep_comments"]) for name, doc in DOCUMENTS.items()}
    for document, selector in CASES:
        matches = CSSSelector(selector)(roots[document])
        assert matches, (document, selector)
        cases.append(
            {
                "document": document,
                "selector": selector,
                "prettify": [prettify(element) for element in matches],
            }
        )

    return {
        "schema_version": 1,
        "upstream_revision": UPSTREAM_REVISION,
        "generator": "crates/rustscrapling-select/tests/prettify_oracle.py",
        "lxml_version": lxml.__version__,
        "libxml2_version": ".".join(str(part) for part in etree.LIBXML_VERSION),
        "documents": documents,
        "cases": cases,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", help="write the JSON here instead of stdout")
    arguments = parser.parse_args()
    data = build()
    text = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
    if arguments.out:
        with open(arguments.out, "w", encoding="utf-8") as handle:
            handle.write(text)
    else:
        sys.stdout.write(text)


if __name__ == "__main__":
    main()
