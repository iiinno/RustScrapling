#!/usr/bin/env python3
"""Print the shell code blocks of one README section, in order.

`.github/workflows/g13-reproducible.yml` runs the clean-install jobs with the
commands that are *written in the README*, not with a private copy.  Every
`sh`/`bash` fenced block under the requested heading is concatenated into one
script, so a README step that is added, removed or reordered also changes what
CI executes.

Usage:
    python3 -B scripts/readme_steps.py README.md --heading "Installation"
    python3 -B scripts/readme_steps.py README.md --list

Options:
    --heading TEXT   Heading text or unique prefix; its fenced shell blocks are
                     printed.  Blocks of sub-headings are included, blocks of
                     the next heading of the same or a higher level are not.
    --list           Print one line per heading that has shell blocks.
    --check          Fail if any requested heading has no shell block.

Only the Python standard library is used.
"""

import argparse
import re
import sys

HEADING = re.compile(r"^(#{1,6})[ \t]+(.*?)[ \t]*$")
FENCE = re.compile(r"^[ \t]*(```+|~~~+)[ \t]*([A-Za-z0-9_+.-]*)[ \t]*$")
PROMPT = re.compile(r"^\$[ \t]+")


def parse(lines):
    """Return [(level, text, line_number)] for the headings outside code fences.

    A `#` comment inside a fenced shell block is not a heading, so fences are
    tracked while scanning.
    """
    headings = []
    fenced = False
    for number, line in enumerate(lines):
        if FENCE.match(line):
            fenced = not fenced
            continue
        if fenced:
            continue
        match = HEADING.match(line)
        if match:
            headings.append((len(match.group(1)), match.group(2), number))
    return headings


def blocks_under(lines, headings, index):
    """Fenced shell blocks belonging to headings[index] and its sub-headings."""
    level, _, start = headings[index]
    end = len(lines)
    for other_level, _, other_start in headings[index + 1:]:
        if other_level <= level:
            end = other_start
            break
    body = lines[start:end]
    blocks = []
    current = None
    for line in body:
        fence = FENCE.match(line)
        if fence and current is None:
            current = {"info": fence.group(2).lower(), "lines": []}
            continue
        if fence and current is not None:
            if current["info"] in {"sh", "shell", "bash", "console"}:
                blocks.append(current["lines"])
            current = None
            continue
        if current is not None:
            # Console blocks often carry a "$ " or "# " prompt.
            current["lines"].append(PROMPT.sub("", line))
    if current is not None:
        raise SystemExit(f"unterminated code fence in section '{headings[index][1]}'")
    return blocks


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("readme")
    parser.add_argument("--heading")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    with open(args.readme, encoding="utf-8") as handle:
        lines = handle.read().splitlines()
    headings = parse(lines)

    if args.list:
        for index, (_, text, _) in enumerate(headings):
            if blocks_under(lines, headings, index):
                print(text)
        return 0

    if not args.heading:
        parser.error("one of --heading or --list is required")

    matches = [
        index
        for index, (_, text, _) in enumerate(headings)
        if text == args.heading or text.startswith(args.heading)
    ]
    if len(matches) != 1:
        print(
            f"heading '{args.heading}' matched {len(matches)} sections in {args.readme}; "
            "use a unique prefix",
            file=sys.stderr,
        )
        return 2
    blocks = blocks_under(lines, headings, matches[0])
    if not blocks:
        print(f"section '{args.heading}' has no shell block", file=sys.stderr)
        return 2 if args.check else 0
    for index, block in enumerate(blocks):
        if index:
            print()
        print("\n".join(block).strip("\n"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
