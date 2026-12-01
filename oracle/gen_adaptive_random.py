#!/usr/bin/env python3
"""G-06: deterministic random adaptive cases and the upstream comparison.

The existing Stage 2 fixtures pin a handful of hand-written pages. This
script covers "fixture 外の入力" deterministically:

* ``generate`` renders seeded, reproducible HTML page pairs: page A holds the
  original element, page B is the same DOM after structural edits (attribute
  add/remove/pad, sibling insert/delete/reorder, tag change, text change,
  deeper nesting, un-wrapping, all-attributes-stripped, Japanese/emoji/
  NBSP/ideographic-space/whitespace jitter). Only the standard library is
  used, so it can run anywhere.
* ``oracle`` runs the pinned upstream Scrapling v0.5 (installed inside CI)
  and records the reference observations: element fingerprints, the full
  similarity-score vector over page B, ``relocate`` at several thresholds and
  ``find_similar`` results.
* ``compare`` diffs the Rust driver's output against those observations, and
  on a mismatch greedily minimizes the case (dropping subtrees, attributes,
  text and head content) while the mismatch survives, writing reduced cases
  to a fixture directory for the regression suite.
* ``check`` validates the generator itself (stdlib only, no upstream).
* ``run`` does generate + oracle + compare in one process.

Only ``oracle``/``compare`` import upstream; everything else stays stdlib.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import os
import random
import subprocess
import sys
import tempfile

GENERATOR_NAME = "gen_adaptive_random"
GENERATOR_VERSION = 1

# ---------------------------------------------------------------- tag model

FLOW = (
    "div",
    "section",
    "article",
    "aside",
    "header",
    "footer",
    "main",
    "nav",
    "form",
    "blockquote",
)
TEXTISH = ("p", "h1", "h2", "h3", "li", "dt", "label", "button", "figcaption")
INLINE = ("span", "em", "strong", "a", "code", "small", "b", "i")
VOID = ("img", "input", "br")
LIST = ("ul", "ol")
CELL = ("td", "th")

# Tags that may appear directly in flow content. List items, definition
# terms and table cells are excluded: they only make sense inside their own
# container, and the generators never place them outside it.
BLOCKISH = ("p", "h1", "h2", "h3", "label", "button", "figcaption")
FLOW_POOL = (
    tuple(t for t in FLOW if t != "form") + BLOCKISH + INLINE + VOID + LIST + ("table", "dl")
)

# A tag may only be swapped for another tag from its own group; the groups
# are chosen so the swap keeps the content model of the parent valid.
TAG_CHANGE_GROUPS = (
    ("div", "section", "article", "aside", "header", "footer", "nav", "blockquote"),
    ("p", "h1", "h2", "h3"),
    ("span", "em", "strong", "b", "i", "code", "small"),
    ("ul", "ol"),
    ("td", "th"),
)

PRETTY_PARENTS = set(FLOW) | {"body", "html", "ul", "ol", "table", "tr", "dl", "head"}

# ---------------------------------------------------------------- text pools

WORDS = (
    "In stock",
    "Out of stock",
    "Product",
    "価格",
    "税込",
    "在庫あり",
    "本文テキスト",
    "テキスト",
    "🙂",
    "🎉",
    "Ελληνικά",
    "Ünïcode",
    "item",
    "featured",
    "a & b",
    "x < y",
    "tab\there",
    "multi   space",
)

LONG_ALPHABET = "abcdefghij あいう🙂"
LONG_RARE = "Q"


def pick(rng, seq):
    return seq[rng.randrange(0, len(seq))]


def long_text(rng):
    n = rng.randrange(200, 361)
    rare = rng.random() < 0.5
    out = []
    for _ in range(n):
        if rare and rng.random() < 0.06:
            out.append(LONG_RARE)
        else:
            out.append(LONG_ALPHABET[rng.randrange(0, len(LONG_ALPHABET))])
    return "".join(out)


def random_text(rng):
    r = rng.random()
    if r < 0.10:
        return "  " + pick(rng, WORDS) + "  "
    if r < 0.17:
        return "\n  " + pick(rng, WORDS) + "\n  "
    if r < 0.23:
        return pick(rng, WORDS) + "\u00a0"
    if r < 0.28:
        return pick(rng, WORDS) + "\u3000" + pick(rng, WORDS)
    if r < 0.32:
        return ""
    if r < 0.36:
        return long_text(rng)
    return pick(rng, WORDS) + " " + pick(rng, WORDS)


# ---------------------------------------------------------------- tree model
# element: {"t": tag, "a": [[name, value], ...], "c": [child, ...]}
# text:    {"x": "content"}
# comment: {"m": "content"}


def el(tag, attrs=None, children=None):
    node = {"t": tag, "a": [list(a) for a in (attrs or [])]}
    if children:
        node["c"] = children
    return node


def tx(text):
    return {"x": text}


def cm(text):
    return {"m": text}


def child_tags(tag, in_anchor=False):
    inline = [t for t in INLINE if not (in_anchor and t == "a")]
    if tag in LIST:
        return ["li"]
    if tag == "table":
        return ["tr"]
    if tag == "tr":
        return ["td", "th"]
    if tag == "dl":
        return ["dt", "dd"]
    if tag == "title":
        return []
    if tag in TEXTISH:
        return inline + list(VOID)
    if tag in INLINE:
        return inline + list(VOID)
    return list(FLOW_POOL)


def children_of(node):
    return node.get("c", [])


def walk(node, depth=0, path=()):
    """Yield (node, depth, path) for every element, text and comment node."""
    yield node, depth, path
    for i, child in enumerate(children_of(node)):
        yield from walk(child, depth + 1, path + (i,))


def walk_elements(node, depth=0, path=()):
    if "t" in node:
        yield node, depth, path
    for i, child in enumerate(children_of(node)):
        yield from walk_elements(child, depth + 1, path + (i,))


def has_target(node):
    return any(k == "data-rs" for k, _ in node.get("a", []))


# ---------------------------------------------------------------- rendering


def esc_text(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def esc_attr(s):
    return esc_text(s).replace('"', "&quot;")


def render(node, depth, pretty, out):
    if "x" in node:
        out.append(esc_text(node["x"]))
        return
    if "m" in node:
        out.append("<!--" + node["m"].replace("--", "- -") + "-->")
        return
    tag = node["t"]
    attrs = "".join(' {}="{}"'.format(k, esc_attr(v)) for k, v in node.get("a", []))
    out.append("<" + tag + attrs + ">")
    if tag in VOID:
        return
    kids = children_of(node)
    pad = pretty and tag in PRETTY_PARENTS and any("t" in k for k in kids)
    for child in kids:
        if pad:
            out.append("\n" + "  " * (depth + 1))
        render(child, depth + 1, pretty, out)
    if pad:
        out.append("\n" + "  " * depth)
    out.append("</" + tag + ">")


def render_page(tree, pretty):
    out = ["<!DOCTYPE html>"]
    render(tree, 0, pretty, out)
    return "".join(out)


# ---------------------------------------------------------------- blocks


def block_product_list(rng):
    items = []
    for i in range(rng.randint(2, 6)):
        price = "${}.{:02d}".format(rng.randint(1, 99), rng.randint(0, 99))
        attrs = [("class", pick(rng, ("item", "item featured", "product  card")))]
        attrs.append(("data-id", str(i + 1)))
        if rng.random() < 0.4:
            attrs.append(("data-price", price.lstrip("$")))
        kids = [
            el("h3", None, [el("a", [("href", "/p/{}".format(i + 1))], [tx(pick(rng, WORDS))])]),
            el("span", [("class", "price")], [tx(price)]),
            el("p", [("class", "stock")], [tx(pick(rng, ("In stock", "Out of stock", "在庫あり")))]),
        ]
        if rng.random() < 0.3:
            kids.append(el("img", [("src", "/img/{}.png".format(i + 1)), ("alt", "shot")]))
        items.append(el("article", attrs, kids))
    container = el("div", [("class", "product-list")], items)
    wrapper = el(pick(rng, ("section", "main", "div")), [("class", "catalog")], [container])
    return el("main", [("id", "products")], [wrapper]) if rng.random() < 0.5 else wrapper


def block_header_nav(rng):
    links = []
    for i in range(rng.randint(2, 5)):
        cls = "nav-link" + (" active" if rng.random() < 0.3 else "")
        links.append(
            el("li", None, [el("a", [("href", "/n/{}".format(i)), ("class", cls)], [tx(pick(rng, WORDS))])])
        )
    return el(
        "header",
        [("class", "site-header")],
        [el("nav", [("id", "main-nav")], [el("ul", None, links)])],
    )


def block_deep(rng):
    node = el("p", [("class", "leaf")], [tx(random_text(rng))])
    for i in range(rng.randint(2, 6)):
        node = el(pick(rng, FLOW), [("class", "level-{}".format(i))], [node])
    return node


def block_table(rng):
    rows = []
    for r in range(rng.randint(1, 3)):
        cells = []
        for c in range(rng.randint(1, 3)):
            cells.append(el(pick(rng, ("td", "td", "th")), None, [tx(random_text(rng))]))
        rows.append(el("tr", None, cells))
    return el("table", [("class", "data")], rows)


def block_dl(rng):
    kids = []
    for _ in range(rng.randint(1, 3)):
        kids.append(el("dt", None, [tx(pick(rng, WORDS))]))
        kids.append(el("dd", None, [tx(random_text(rng))]))
    return el("dl", [("class", "spec")], kids)


def block_form(rng):
    return el(
        "form",
        [("id", "search"), ("action", "/q")],
        [
            el("label", [("for", "q")], [tx("Query")]),
            el("input", [("type", "text"), ("name", "q"), ("id", "q")]),
            el("button", [("type", "submit")], [tx(pick(rng, WORDS))]),
        ],
    )


def block_text_zoo(rng):
    kids = []
    for _ in range(rng.randint(2, 4)):
        tag = pick(rng, ("p", "p", "span", "em"))
        kids.append(el(tag, None, [tx(random_text(rng))]))
    if rng.random() < 0.4:
        kids.append(el("p", [("class", "nest")], [el("span", None, [el("em", None, [tx(random_text(rng))])])]))
    return el("div", [("class", "texts")], kids)


def block_attrs(rng):
    attrs = [
        ("class", pick(rng, ("a  b", "  padded  ", "one"))),
        ("id", "blk-{}".format(rng.randint(0, 999))),
        ("data-json", '{"k": "v", "n": 1}'),
        ("title", pick(rng, ("Ünïcode 日本", "x & y", "多 言語"))),
    ]
    if rng.random() < 0.5:
        attrs.append(("aria-label", pick(rng, WORDS)))
    rng.shuffle(attrs)
    if rng.random() < 0.3:
        attrs.insert(rng.randrange(0, len(attrs) + 1), ("data-empty", ""))
    return el("div", attrs, [el("p", None, [tx(random_text(rng))])])


def block_comments(rng):
    kids = [
        el("p", None, [tx("before")]),
        cm(" note {}".format(rng.randint(0, 9))),
        el("p", None, [tx("after")]),
        cm("-- tail"),
    ]
    return el("div", [("class", "with-comment")], kids)


def block_script(rng):
    return el(
        "div",
        [("class", "inline-assets")],
        [
            el("script", None, [tx("var a = 1;")]),
            el("p", None, [tx(random_text(rng))]),
        ],
    )


def block_inline(rng):
    return el(
        "p",
        [("class", "inline")],
        [
            el("a", [("href", "/i"), ("rel", "me")], [el("strong", None, [tx(random_text(rng))])]),
            el("br"),
            el("code", None, [tx(pick(rng, WORDS))]),
        ]
    )


def block_big_list(rng):
    n = rng.randrange(200, 261)
    items = []
    for i in range(n):
        items.append(
            el(
                "li",
                [("class", "entry")],
                [el("a", [("href", "/i/{}".format(i)), ("class", "entry-link")], [tx("Item")])],
            )
        )
    return el("ul", [("class", "menu")], items)


BLOCK_MAKERS = (
    (block_product_list, 6),
    (block_header_nav, 3),
    (block_deep, 3),
    (block_table, 2),
    (block_dl, 2),
    (block_form, 2),
    (block_text_zoo, 4),
    (block_attrs, 3),
    (block_comments, 2),
    (block_script, 1),
    (block_inline, 3),
)


def weighted_pick(rng, pairs):
    total = sum(w for _, w in pairs)
    roll = rng.random() * total
    for item, weight in pairs:
        roll -= weight
        if roll < 0:
            return item
    return pairs[-1][0]


def build_blocks(rng, index):
    blocks = []
    for _ in range(rng.randint(2, 4)):
        maker = weighted_pick(rng, BLOCK_MAKERS)
        blocks.append(maker(rng))
    if index % 97 == 0:
        blocks.append(block_big_list(rng))
    rng.shuffle(blocks)
    return blocks


def wrap_page(rng, blocks):
    title = pick(rng, ("Shop", "商品ページ", "Test — page 🙂", "a & b"))
    return el(
        "html",
        [("lang", pick(rng, ("en", "ja")))],
        [
            el("head", None, [el("title", None, [tx(title)])]),
            el("body", None, blocks),
        ],
    )


# ---------------------------------------------------------------- mutations


def find_parent(tree, path):
    """Return the parent node of the node at `path` (a tuple of indices)."""
    if not path:
        return None
    node = tree
    for step in path[:-1]:
        node = children_of(node)[step]
    return node


def node_at(tree, path):
    node = tree
    for step in path:
        node = children_of(node)[step]
    return node


def replace_at(tree, path, new_node):
    parent = find_parent(tree, path)
    if parent is None:
        return False
    parent["c"][path[-1]] = new_node
    return True


def container_paths(tree):
    """Paths of nodes that can take children, excluding html/head/title."""
    out = []
    for node, _depth, path in walk_elements(tree):
        if node["t"] in ("html", "head", "title", "img", "input", "br"):
            continue
        out.append((node, path))
    return out


def elem_paths(tree, skip_special=True):
    out = []
    for node, depth, path in walk_elements(tree):
        if skip_special and node["t"] in ("html", "head", "body", "title"):
            continue
        out.append((node, depth, path))
    return out


def make_node(rng, tag):
    if tag == "img":
        return el("img", [("src", "/gen.png"), ("alt", "gen")])
    if tag == "input":
        return el("input", [("type", "text"), ("name", "gen")])
    if tag == "br":
        return el("br")
    if tag == "li":
        return el("li", [("class", "entry")], [tx(random_text(rng))])
    if tag in CELL:
        return el(tag, None, [tx(random_text(rng))])
    if tag == "tr":
        return el("tr", None, [el("td", None, [tx(random_text(rng))])])
    if tag == "table":
        return el("table", [("class", "gen")], [el("tr", None, [el("td", None, [tx("1")])])])
    if tag == "dl":
        return el("dl", None, [el("dt", None, [tx("term")]), el("dd", None, [tx("def")])])
    if tag in LIST:
        return el(tag, [("class", "gen")], [el("li", None, [tx("a")]), el("li", None, [tx("b")])])
    if tag in INLINE:
        return el(tag, [("class", "gen")], [tx(random_text(rng))])
    if tag in TEXTISH:
        return el(tag, [("class", "gen")], [tx(random_text(rng))])
    return el(tag, [("class", "gen")], [el("p", None, [tx(random_text(rng))])])


def insert_node_into(rng, node, insert):
    kids = node.setdefault("c", [])
    kids.insert(rng.randrange(0, len(kids) + 1), insert)


def mut_attr_add(rng, tree):
    nodes = [n for n, _d, _p in elem_paths(tree)]
    node = pick(rng, nodes)
    name = pick(rng, ("class", "id", "data-x", "role", "title", "aria-label", "rel", "lang"))
    if any(k == name for k, _ in node["a"]):
        return False
    node["a"].append([name, pick(rng, ("extra", "x y", "   spaced  ", "Ünï", "多 言語"))])
    return True


def mut_attr_remove(rng, tree):
    nodes = [n for n, _d, _p in elem_paths(tree) if n["a"]]
    if not nodes:
        return False
    node = pick(rng, nodes)
    idx = rng.randrange(0, len(node["a"]))
    del node["a"][idx]
    return True


def mut_attr_value(rng, tree):
    nodes = [n for n, _d, _p in elem_paths(tree) if n["a"]]
    if not nodes:
        return False
    node = pick(rng, nodes)
    idx = rng.randrange(0, len(node["a"]))
    node["a"][idx][1] = pick(rng, ("changed", "a b  c", "  pad  ", "日本語", "🙂x", ""))
    return True


def mut_text(rng, tree):
    targets = []
    for node, _d, _p in walk_elements(tree):
        if node["t"] in ("table", "tr"):
            # Text directly inside a table or row is re-parented differently
            # across libxml2 versions; keep this out of the adaptive scope.
            continue
        for i, child in enumerate(children_of(node)):
            if "x" in child:
                targets.append((node, i))
    if not targets:
        return False
    node, i = pick(rng, targets)
    choice = rng.random()
    if choice < 0.2:
        node["c"][i] = tx(random_text(rng))
    elif choice < 0.45:
        node["c"][i] = tx(node["c"][i]["x"] + " " + pick(rng, WORDS))
    elif choice < 0.6:
        node["c"][i] = tx("\u00a0" + node["c"][i]["x"] + "\u3000")
    elif choice < 0.75:
        node["c"][i] = tx("")
    else:
        node["c"].insert(i + 1, tx(" " + random_text(rng)))
    return True


def mut_tag(rng, tree):
    nodes = elem_paths(tree)
    candidates = []
    for node, _d, path in nodes:
        parent = find_parent(tree, path)
        if parent is None:
            continue
        allowed = child_tags(parent["t"], parent["t"] == "a")
        group = next((g for g in TAG_CHANGE_GROUPS if node["t"] in g), None)
        if group is None:
            continue
        options = [t for t in group if t != node["t"] and t in allowed]
        if options:
            candidates.append((node, options))
    if not candidates:
        return False
    node, options = pick(rng, candidates)
    node["t"] = pick(rng, options)
    return True


def mut_insert_sibling(rng, tree):
    containers = container_paths(tree)
    if not containers:
        return False
    node, _path = pick(rng, containers)
    in_anchor = node["t"] == "a"
    options = child_tags(node["t"], in_anchor)
    if not options:
        return False
    insert_node_into(rng, node, make_node(rng, pick(rng, options)))
    return True


def mut_delete(rng, tree):
    nodes = [(n, p) for n, _d, p in elem_paths(tree)]
    nodes = [item for item in nodes if not has_target(item[0])]
    if not nodes:
        return False
    _node, path = pick(rng, nodes)
    parent = find_parent(tree, path)
    del parent["c"][path[-1]]
    return True


def mut_wrap(rng, tree):
    candidates = []
    for node, _d, path in elem_paths(tree):
        parent = find_parent(tree, path)
        if parent is None:
            continue
        if parent["t"] not in ("body", "html") and parent["t"] not in FLOW and parent["t"] not in CELL:
            continue
        candidates.append((node, path, parent))
    if not candidates:
        return False
    node, path, _parent = pick(rng, candidates)
    level = rng.randint(1, 2)
    wrapped = node
    for _ in range(level):
        wrapped = el(pick(rng, ("div", "section", "div")), [("class", "wrap")], [wrapped])
    return replace_at(tree, path, wrapped)


def mut_unwrap(rng, tree):
    candidates = []
    for node, _d, path in elem_paths(tree):
        if node["t"] not in ("div", "section"):
            continue
        parent = find_parent(tree, path)
        if parent is None:
            continue
        if parent["t"] not in ("body", "html") and parent["t"] not in FLOW and parent["t"] not in CELL:
            continue
        allowed = child_tags(parent["t"])
        kids = children_of(node)
        if not kids:
            continue
        if not all("x" in k or "m" in k or k["t"] in allowed for k in kids):
            continue
        candidates.append((path, parent, kids))
    if not candidates:
        return False
    path, parent, kids = pick(rng, candidates)
    idx = path[-1]
    parent["c"][idx : idx + 1] = kids
    return True


def mut_reorder(rng, tree):
    containers = [(n, p) for n, p in container_paths(tree)]
    containers = [c for c in containers if len(children_of(c[0])) >= 2]
    if not containers:
        return False
    node, _path = pick(rng, containers)
    kids = node["c"]
    i = rng.randrange(0, len(kids))
    child = kids.pop(i)
    kids.insert(rng.randrange(0, len(kids) + 1), child)
    return True


def mut_duplicate(rng, tree):
    nodes = [(n, p) for n, _d, p in elem_paths(tree) if not has_target(n)]
    if not nodes:
        return False
    node, path = pick(rng, nodes)
    clone = copy.deepcopy(node)
    if clone["a"] and rng.random() < 0.5:
        clone["a"][-1][1] = pick(rng, ("copy", "dup 1", "複製"))
    parent = find_parent(tree, path)
    parent["c"].insert(path[-1] + 1, clone)
    return True


def mut_strip_attrs(rng, tree):
    changed = False
    for node, _d, _p in walk_elements(tree):
        if node["t"] in ("html", "head", "title"):
            continue
        kept = [a for a in node["a"] if a[0] == "data-rs"]
        if len(kept) != len(node["a"]):
            node["a"] = kept
            changed = True
    return changed


def mut_drop_texts(rng, tree):
    changed = False
    for node, _d, _p in walk_elements(tree):
        if "c" not in node:
            continue
        kids = node["c"]
        kept = [k for k in kids if "x" not in k]
        if len(kept) != len(kids):
            node["c"] = kept
            changed = True
    return changed


MUTATIONS = (
    (mut_attr_add, 5),
    (mut_attr_remove, 4),
    (mut_attr_value, 5),
    (mut_text, 6),
    (mut_tag, 3),
    (mut_insert_sibling, 5),
    (mut_delete, 3),
    (mut_wrap, 3),
    (mut_unwrap, 2),
    (mut_reorder, 3),
    (mut_duplicate, 3),
    (mut_strip_attrs, 1),
    (mut_drop_texts, 1),
)


def apply_mutations(rng, tree):
    tries = 0
    applied = 0
    want = rng.randint(2, 6)
    while applied < want and tries < want * 6:
        tries += 1
        mutation = weighted_pick(rng, MUTATIONS)
        if mutation(rng, tree):
            applied += 1
    return applied


# ---------------------------------------------------------------- cases


def mark_targets(rng, tree):
    """Attach a unique data-rs marker to the elements we fingerprint."""
    pool = [
        (node, depth)
        for node, depth, _p in walk_elements(tree)
        if node["t"] not in ("html", "head", "body", "title") and depth >= 2
    ]
    if not pool:
        return []
    rich = [n for n, _d in pool if len(n.get("a", [])) >= 2 and any("x" in k for k in children_of(n))]
    deep = [n for n, d in pool if d >= 4]
    wide = [n for n, _d in pool if len(children_of(n)) >= 3]
    bare = [n for n, _d in pool if not n.get("a")]

    chosen = []
    seen = set()
    for bucket in (rich, deep, wide, bare, [n for n, _d in pool]):
        if not bucket:
            continue
        if len(chosen) >= rng.choice((1, 2, 2, 2, 3)):
            break
        for _ in range(6):
            node = pick(rng, bucket)
            if id(node) in seen:
                continue
            chosen.append(node)
            seen.add(id(node))
            break

    specs = []
    for i, node in enumerate(chosen):
        marker = "t{}".format(i)
        node["a"].append(["data-rs", marker])
        specs.append(
            {
                "selector": "{}[data-rs='{}']".format(node["t"], marker),
                "find_similar": find_similar_specs(rng),
            }
        )
    return specs


def find_similar_specs(rng):
    specs = [
        {
            "threshold": rng.choice((0.0, 0.2, 0.2, 0.5, 0.75, 0.9, 1.0)),
            "ignore": list(rng.choice((("href", "src"), ("href", "src", "data-rs"), ()))),
            "match_text": rng.random() < 0.4,
        }
    ]
    if rng.random() < 0.5:
        specs.append(
            {
                "threshold": rng.choice((0.0, 0.2, 0.6, 1.0)),
                "ignore": [],
                "match_text": rng.random() < 0.5,
            }
        )
    return specs


def build_case(seed, index):
    rng = random.Random("rs-adaptive-{}-{}".format(seed, index))
    keep_comments = rng.random() < 0.25
    pretty = rng.random() < 0.5
    if index % 97 == 0:
        pretty = True
    tree_a = wrap_page(rng, build_blocks(rng, index))
    targets = mark_targets(rng, tree_a)
    tree_b = copy.deepcopy(tree_a)
    apply_mutations(rng, tree_b)
    if render_page(tree_a, pretty) == render_page(tree_b, pretty):
        tree_b["c"].append(el("p", [("class", "added")], [tx("appended")]))
    percentages = rng.choice(
        ([0, 40], [0, 40], [0, 40, 90], [40], [0], [0, 40, 100], [0, 25, 75])
    )
    payload = payload_for(
        tree_a,
        tree_b,
        case_id="c{:05d}".format(index),
        pretty=pretty,
        keep_comments=keep_comments,
        percentages=list(percentages),
        targets=targets,
    )
    return payload, tree_a, tree_b


def payload_for(tree_a, tree_b, *, case_id, pretty, keep_comments, percentages, targets):
    return {
        "id": case_id,
        "pretty": bool(pretty),
        "keep_comments": bool(keep_comments),
        "html_a": render_page(tree_a, pretty),
        "html_b": render_page(tree_b, pretty),
        "percentages": list(percentages),
        "targets": copy.deepcopy(targets),
    }


def generate(seed, count):
    cases = []
    for index in range(count):
        payload, _a, _b = build_case(seed, index)
        cases.append(payload)
    return {
        "generator": {
            "name": GENERATOR_NAME,
            "version": GENERATOR_VERSION,
            "seed": seed,
            "count": count,
        },
        "cases": cases,
    }


# ---------------------------------------------------------------- oracle


def jsonable(value):
    """orjson-compatible view: tuples become lists, the lxml comment tag
    (a function object that cannot be serialized) becomes null."""
    if isinstance(value, dict):
        return {k: jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [jsonable(v) for v in value]
    if isinstance(value, str) or value is None:
        return value
    return None


def element_path(element):
    return element.getroottree().getpath(element)


def document_elements(root):
    return [node for node in root.iter() if isinstance(node.tag, str)]


def load_upstream():
    here = os.path.dirname(os.path.abspath(__file__))
    src = os.path.join(here, "scrapling-src")
    if os.path.isdir(src):
        sys.path.insert(0, src)
    from scrapling import Selector
    from scrapling.core.utils import _StorageTools

    return Selector, _StorageTools


def observe(payload, Selector, storage_tools):
    html_a = payload["html_a"]
    html_b = payload["html_b"]
    keep_comments = bool(payload.get("keep_comments", False))
    page_a = Selector(html_a, keep_comments=keep_comments)
    page_b = Selector(html_b, keep_comments=keep_comments)
    a_elements = document_elements(page_a._root)
    b_elements = document_elements(page_b._root)
    score_of = page_b._Selector__calculate_similarity_score

    result = {
        "id": payload["id"],
        "a_paths": [element_path(node) for node in a_elements],
        "b_paths": [element_path(node) for node in b_elements],
        "targets": [],
        "find_similar": [],
    }
    for spec in payload["targets"]:
        found = page_a.css(spec["selector"])
        if not found:
            raise SystemExit("{}: selector {!r} matched nothing in page A".format(payload["id"], spec["selector"]))
        target = found[0]
        fingerprint = storage_tools.element_to_dict(target._root)
        relocated = []
        for percentage in payload["percentages"]:
            moved = page_b.relocate(fingerprint, percentage=percentage)
            relocated.append([percentage, [element_path(node) for node in moved]])
        result["targets"].append(
            {
                "selector": spec["selector"],
                "path": element_path(target._root),
                "fingerprint": jsonable(fingerprint),
                "scores": [score_of(fingerprint, node) for node in b_elements],
                "relocated": relocated,
            }
        )
        for fs in spec.get("find_similar", []):
            similar = target.find_similar(
                similarity_threshold=fs["threshold"],
                ignore_attributes=tuple(fs["ignore"]),
                match_text=fs["match_text"],
            )
            result["find_similar"].append(
                {
                    "selector": spec["selector"],
                    "threshold": fs["threshold"],
                    "ignore": list(fs["ignore"]),
                    "match_text": fs["match_text"],
                    "paths": [element_path(item._root) for item in similar],
                }
            )
    return result


# ---------------------------------------------------------------- diffing


def first_difference(want, got, path=""):
    """Return a short human readable description of the first difference."""
    if type(want) is not type(got) and not (isinstance(want, (int, float)) and isinstance(got, (int, float))):
        return "{}: type {} != {}".format(path, type(want).__name__, type(got).__name__)
    if isinstance(want, dict):
        if set(want) != set(got):
            return "{}: keys {} != {}".format(path, sorted(want), sorted(got))
        for key in want:
            diff = first_difference(want[key], got[key], "{}.{}".format(path, key))
            if diff:
                return diff
        return None
    if isinstance(want, list):
        if len(want) != len(got):
            return "{}: length {} != {}".format(path, len(want), len(got))
        for i, (a, b) in enumerate(zip(want, got)):
            diff = first_difference(a, b, "{}[{}]".format(path, i))
            if diff:
                return diff
        return None
    if want != got:
        return "{}: {!r} != {!r}".format(path, want, got)
    return None


CATEGORIES = (
    ("a_paths", "parse/a"),
    ("b_paths", "parse/b"),
    ("targets", "targets"),
    ("find_similar", "find_similar"),
)


def diff_case(want, got):
    """Compare the Rust output (want) with the oracle output (got)."""
    findings = []
    for field, category in CATEGORIES:
        if field in ("a_paths", "b_paths"):
            if want.get(field) != got.get(field):
                findings.append(
                    (
                        category,
                        first_difference(want.get(field), got.get(field), field),
                    )
                )
            continue
        want_list = want.get(field) or []
        got_list = got.get(field) or []
        if len(want_list) != len(got_list):
            findings.append((category, "{} length {} != {}".format(field, len(want_list), len(got_list))))
            continue
        for i, (w, g) in enumerate(zip(want_list, got_list)):
            if w == g:
                continue
            if field == "targets":
                for key, cat in (
                    ("path", "parse/target"),
                    ("fingerprint", "fingerprint"),
                    ("scores", "score"),
                    ("relocated", "relocate"),
                ):
                    if w.get(key) != g.get(key):
                        findings.append((cat, first_difference(w.get(key), g.get(key), "targets[{}].{}".format(i, key))))
            else:
                findings.append(("find_similar", first_difference(w, g, "find_similar[{}]".format(i))))
    return findings


# ---------------------------------------------------------------- driver runs


def run_rust_driver(driver, payloads, workdir):
    cases_path = os.path.join(workdir, "cases.json")
    out_path = os.path.join(workdir, "rust.json")
    with open(cases_path, "w", encoding="utf-8") as handle:
        json.dump({"generator": {"name": GENERATOR_NAME, "version": GENERATOR_VERSION}, "cases": payloads}, handle)
    subprocess.run([driver, cases_path, out_path], check=True)
    with open(out_path, encoding="utf-8") as handle:
        return json.load(handle)["cases"]


# ---------------------------------------------------------------- minimizing


def protection_paths(tree):
    """Paths of target nodes and all their ancestors (never removed)."""
    keep = set()
    for node, _depth, path in walk_elements(tree):
        if has_target(node):
            for i in range(len(path) + 1):
                keep.add(path[:i])
    return keep


def marker_of(selector):
    return selector.split("data-rs='")[1].split("'")[0]


def targets_present(tree, targets):
    markers = set()
    for node, _d, _p in walk_elements(tree):
        for key, value in node.get("a", []):
            if key == "data-rs":
                markers.add(value)
    return all(marker_of(spec["selector"]) in markers for spec in targets)


def reduction_trials(tree_a, tree_b):
    """Yield reduced (tree_a, tree_b, label) candidates in a fixed order."""
    protected_a = protection_paths(tree_a)
    # 1. Drop whole top-level blocks (they are body children).
    body_a = tree_a["c"][-1]
    for index in range(len(children_of(body_a))):
        block = children_of(body_a)[index]
        if has_target(block) or any(
            has_target(node) for node, _d, _p in walk_elements(block)
        ):
            continue
        cand_a = copy.deepcopy(tree_a)
        cand_a["c"][-1]["c"].pop(index)
        if not children_of(cand_a["c"][-1]):
            continue
        cand_b = copy.deepcopy(tree_b)
        if index < len(children_of(cand_b["c"][-1])):
            cand_b["c"][-1]["c"].pop(index)
        yield cand_a, cand_b, "drop-block-{}".format(index)
    # 2. Drop single elements (as long as they are not a target or its ancestor).
    for node, _depth, path in sorted(elem_paths(tree_a), key=lambda item: -len(item[2])):
        if path in protected_a:
            continue
        cand_a = copy.deepcopy(tree_a)
        parent = find_parent(cand_a, path)
        if parent is None or path[-1] >= len(children_of(parent)):
            continue
        del parent["c"][path[-1]]
        cand_b = copy.deepcopy(tree_b)
        probe = cand_b
        try:
            for step in path[:-1]:
                probe = children_of(probe)[step]
            if probe["t"] == node["t"] and path[-1] < len(children_of(probe)):
                del probe["c"][path[-1]]
        except (IndexError, KeyError):
            pass
        yield cand_a, cand_b, "drop-elem-{}".format("/".join(str(s) for s in path))
    # 3. Strip attributes.
    for node, _depth, path in elem_paths(tree_a):
        for index, (key, _value) in enumerate(node.get("a", [])):
            if key == "data-rs":
                continue
            cand_a = copy.deepcopy(tree_a)
            try:
                del node_at(cand_a, path)["a"][index]
            except (IndexError, KeyError):
                continue
            cand_b = copy.deepcopy(tree_b)
            try:
                del node_at(cand_b, path)["a"][index]
            except (IndexError, KeyError):
                pass
            yield cand_a, cand_b, "drop-attr-{}-{}".format("/".join(str(s) for s in path), key)
    # 4. Shrink long text.
    for node, _depth, path in walk(tree_a):
        if "x" not in node or len(node["x"]) <= 6:
            continue
        cand_a = copy.deepcopy(tree_a)
        try:
            node_at(cand_a, path)["x"] = "x"
        except (IndexError, KeyError):
            continue
        cand_b = copy.deepcopy(tree_b)
        try:
            target = node_at(cand_b, path)
            if "x" in target:
                target["x"] = "x"
        except (IndexError, KeyError):
            pass
        yield cand_a, cand_b, "shrink-text-{}".format("/".join(str(s) for s in path))


def minimize(payload, tree_a, tree_b, driver, workdir, max_trials, Selector, storage_tools):
    trials = 0
    current = (payload, tree_a, tree_b)
    improved = True
    while improved and trials < max_trials:
        improved = False
        for cand_a, cand_b, label in reduction_trials(current[1], current[2]):
            if trials >= max_trials:
                break
            if not targets_present(cand_a, payload["targets"]):
                continue
            candidate_payload = payload_for(
                cand_a,
                cand_b,
                case_id=payload["id"],
                pretty=payload["pretty"],
                keep_comments=payload["keep_comments"],
                percentages=payload["percentages"],
                targets=payload["targets"],
            )
            trials += 1
            try:
                rust = run_rust_driver(driver, [candidate_payload], workdir)[0]
            except subprocess.CalledProcessError:
                continue
            got = observe(candidate_payload, Selector, storage_tools)
            if diff_case(rust, got):
                current = (candidate_payload, cand_a, cand_b)
                improved = True
                print("  minimized by {} ({} bytes/page)".format(label, len(candidate_payload["html_a"])))
                break
    return current[0], trials


# ---------------------------------------------------------------- commands


def cmd_generate(args):
    data = generate(args.seed, args.count)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(data, handle, ensure_ascii=False)
    total = sum(len(case["html_a"]) + len(case["html_b"]) for case in data["cases"])
    print("generated {} cases ({} bytes of HTML) -> {}".format(len(data["cases"]), total, args.out))


def cmd_oracle(args):
    tree_fixtures = []
    with open(args.cases, encoding="utf-8") as handle:
        data = json.load(handle)
    Selector, storage_tools = load_upstream()
    observations = []
    sample = []
    for index, payload in enumerate(data["cases"]):
        observed = observe(payload, Selector, storage_tools)
        observations.append(observed)
        if args.sample_every and index % args.sample_every == 0:
            sample.append({"payload": payload, "oracle": observed})
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump({"generator": data.get("generator", {}), "cases": observations}, handle)
    if args.sample:
        with open(args.sample, "w", encoding="utf-8") as handle:
            json.dump({"generator": data.get("generator", {}), "cases": sample}, handle, ensure_ascii=False)
    print("oracle observations for {} cases -> {} ({} sampled)".format(len(observations), args.out, len(sample)))


def cmd_run(args):
    """generate + oracle + compare in one process (used by CI)."""
    data = generate(args.seed, args.count)
    Selector, storage_tools = load_upstream()
    workdir = args.workdir or tempfile.mkdtemp(prefix="g06-adaptive-")
    os.makedirs(workdir, exist_ok=True)
    oracle_cases = []
    sample = []
    for index, payload in enumerate(data["cases"]):
        observed = observe(payload, Selector, storage_tools)
        oracle_cases.append(observed)
        if args.sample_every and index % args.sample_every == 0:
            sample.append({"payload": payload, "oracle": observed})
    rust_cases = run_rust_driver(args.driver, data["cases"], workdir)
    mismatches = 0
    categories = {}
    fixtures = []
    for rust, got in zip(rust_cases, oracle_cases):
        findings = diff_case(rust, got)
        if not findings:
            continue
        mismatches += 1
        for category, detail in findings:
            categories[category] = categories.get(category, 0) + 1
        print("MISMATCH {}: {}".format(got["id"], findings[0][1]))
    report = {
        "cases": len(data["cases"]),
        "matched": len(data["cases"]) - mismatches,
        "mismatched": mismatches,
        "categories": categories,
        "seed": args.seed,
    }
    if mismatches and args.fixture_dir and args.driver:
        os.makedirs(args.fixture_dir, exist_ok=True)
        reduced = 0
        for rust, got in zip(rust_cases, oracle_cases):
            if not diff_case(rust, got):
                continue
            index = int(got["id"][1:])
            payload, tree_a, tree_b = build_case(args.seed, index)
            minimized, trials = minimize(
                payload, tree_a, tree_b, args.driver, workdir, args.max_trials, Selector, storage_tools
            )
            observed = observe(minimized, Selector, storage_tools)
            name = "adaptive_random_min_{}.json".format(minimized["id"])
            path = os.path.join(args.fixture_dir, name)
            with open(path, "w", encoding="utf-8") as handle:
                json.dump({"generator": data["generator"], "cases": [{"payload": minimized, "oracle": observed}]}, handle, ensure_ascii=False)
            print("  wrote {} ({} trials)".format(path, trials))
            fixtures.append({"id": minimized["id"], "path": path, "trials": trials})
            reduced += 1
            if reduced >= args.max_cases:
                break
    if args.sample and sample:
        with open(args.sample, "w", encoding="utf-8") as handle:
            json.dump({"generator": data["generator"], "cases": sample}, handle, ensure_ascii=False)
    report["fixtures"] = fixtures
    if args.report:
        with open(args.report, "w", encoding="utf-8") as handle:
            json.dump(report, handle)
    print(json.dumps(report, indent=2))
    return 0 if mismatches == 0 else 1


def cmd_compare(args):
    with open(args.cases, encoding="utf-8") as handle:
        cases = json.load(handle)
    with open(args.oracle, encoding="utf-8") as handle:
        oracle_cases = json.load(handle)["cases"]
    if len(cases["cases"]) != len(oracle_cases):
        raise SystemExit("case count differs between the case file and the oracle dump")
    for payload, got in zip(cases["cases"], oracle_cases):
        if payload["id"] != got["id"]:
            raise SystemExit("case order differs at {}".format(payload["id"]))
    workdir = args.workdir or tempfile.mkdtemp(prefix="g06-compare-")
    os.makedirs(workdir, exist_ok=True)
    mismatches = []
    categories = {}
    rust_cases = run_rust_driver(args.rust_driver, cases["cases"], workdir)
    for rust, got in zip(rust_cases, oracle_cases):
        findings = diff_case(rust, got)
        if not findings:
            continue
        mismatches.append({"id": got["id"], "findings": findings})
        for category, _detail in findings:
            categories[category] = categories.get(category, 0) + 1
        if len(mismatches) <= 20:
            print("MISMATCH {}: {}".format(got["id"], findings[0][1]))
    report = {
        "cases": len(cases["cases"]),
        "matched": len(cases["cases"]) - len(mismatches),
        "mismatched": len(mismatches),
        "categories": categories,
        "mismatch_ids": [m["id"] for m in mismatches[:500]],
    }
    if args.fixture_dir and mismatches:
        Selector, storage_tools = load_upstream()
        os.makedirs(args.fixture_dir, exist_ok=True)
        generator = cases.get("generator", {})
        seed = int(generator.get("seed", 0))
        reduced = 0
        for item in mismatches:
            index = int(item["id"][1:])
            payload, tree_a, tree_b = build_case(seed, index)
            minimized, trials = minimize(
                payload, tree_a, tree_b, args.rust_driver, workdir, args.max_trials, Selector, storage_tools
            )
            observed = observe(minimized, Selector, storage_tools)
            name = "adaptive_random_min_{}.json".format(minimized["id"])
            path = os.path.join(args.fixture_dir, name)
            with open(path, "w", encoding="utf-8") as handle:
                json.dump({"generator": generator, "cases": [{"payload": minimized, "oracle": observed}]}, handle, ensure_ascii=False)
            print("  wrote {} ({} trials)".format(path, trials))
            reduced += 1
            if reduced >= args.max_cases:
                break
    if args.report:
        with open(args.report, "w", encoding="utf-8") as handle:
            json.dump(report, handle)
    print(json.dumps(report, indent=2))
    return 0 if not mismatches else 1


def cmd_check(args):
    first = generate(args.seed, args.count)
    second = generate(args.seed, args.count)
    digest = hashlib.sha256(
        json.dumps(first, sort_keys=True, ensure_ascii=False).encode("utf-8")
    ).hexdigest()
    if json.dumps(first, sort_keys=True) != json.dumps(second, sort_keys=True):
        raise SystemExit("generation is not deterministic")
    ids = set()
    for case in first["cases"]:
        if case["id"] in ids:
            raise SystemExit("duplicate case id {}".format(case["id"]))
        ids.add(case["id"])
        if case["html_a"] == case["html_b"]:
            raise SystemExit("{}: page B equals page A".format(case["id"]))
        for spec in case["targets"]:
            marker = marker_of(spec["selector"])
            occurrences = case["html_a"].count("data-rs=\"{}\"".format(marker))
            if occurrences != 1:
                raise SystemExit(
                    "{}: marker {} appears {} times in page A".format(case["id"], marker, occurrences)
                )
        if case["html_a"].count("<body") != 1 or case["html_b"].count("<body") != 1:
            raise SystemExit("{}: page without a single body".format(case["id"]))
    marked = sum(len(case["targets"]) for case in first["cases"])
    print(
        "check: {} cases, {} targets, digest {}".format(len(first["cases"]), marked, digest)
    )


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    generate_parser = sub.add_parser("generate", help="write deterministic random cases")
    generate_parser.add_argument("--out", required=True)
    generate_parser.add_argument("--count", type=int, default=5000)
    generate_parser.add_argument("--seed", type=int, default=20261130)
    generate_parser.set_defaults(func=cmd_generate)

    oracle_parser = sub.add_parser("oracle", help="collect upstream observations")
    oracle_parser.add_argument("--cases", required=True)
    oracle_parser.add_argument("--out", required=True)
    oracle_parser.add_argument("--sample", default=None)
    oracle_parser.add_argument("--sample-every", type=int, default=0)
    oracle_parser.set_defaults(func=cmd_oracle)

    compare_parser = sub.add_parser("compare", help="compare the Rust driver with the oracle dump")
    compare_parser.add_argument("--cases", required=True)
    compare_parser.add_argument("--oracle", required=True)
    compare_parser.add_argument("--rust-driver", required=True)
    compare_parser.add_argument("--report", default=None)
    compare_parser.add_argument("--workdir", default=None)
    compare_parser.add_argument("--fixture-dir", default=None)
    compare_parser.add_argument("--max-trials", type=int, default=160)
    compare_parser.add_argument("--max-cases", type=int, default=8)
    compare_parser.set_defaults(func=cmd_compare)

    run_parser = sub.add_parser("run", help="generate, observe, compare and minimize in one process")
    run_parser.add_argument("--driver", required=True)
    run_parser.add_argument("--count", type=int, default=5000)
    run_parser.add_argument("--seed", type=int, default=20261130)
    run_parser.add_argument("--sample", default=None)
    run_parser.add_argument("--sample-every", type=int, default=0)
    run_parser.add_argument("--fixture-dir", default=None)
    run_parser.add_argument("--report", default=None)
    run_parser.add_argument("--workdir", default=None)
    run_parser.add_argument("--max-trials", type=int, default=160)
    run_parser.add_argument("--max-cases", type=int, default=8)
    run_parser.set_defaults(func=cmd_run)

    check_parser = sub.add_parser("check", help="stdlib-only generator self-check")
    check_parser.add_argument("--count", type=int, default=200)
    check_parser.add_argument("--seed", type=int, default=20261130)
    check_parser.set_defaults(func=cmd_check)

    args = parser.parse_args(argv)
    return args.func(args) or 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
