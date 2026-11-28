#!/usr/bin/env python3
"""Compare the SHA-256 of two independent release builds of the same commit.

G-13 requires bit-identical release binaries.  The workflow builds the same
commit twice, in two jobs on two runners and in two different checkout
directories, and hands both artifact directories to this script.  It fails
unless the two binaries are byte-identical, and prints diagnostics that name the
likely cause when they are not:

* differing build inputs (commit, rustc version, manifest fields);
* differing ELF sections (`readelf -S`), which separates text/codegen
  differences from metadata or debug-info differences;
* differing strings, with the checkout paths of each builder highlighted, which
  points at path embedding that `--remap-path-prefix` did not cover;
* exact byte counts and offsets of the first difference.

Usage:
    python3 -B scripts/compare_repro_builds.py ARTIFACT_ROOT [--summary FILE]

Only the Python standard library is used; `readelf` and `strings` are optional
and are only used for diagnostics.
"""

import argparse
import hashlib
import json
import pathlib
import re
import subprocess
import sys

BINARY = "rustscrapling"
PATH_HINT = re.compile(rb"/(?:home|build|tmp|workspace)/[A-Za-z0-9_./-]{6,}")


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def find_builds(root):
    builds = []
    for directory in sorted(pathlib.Path(root).iterdir()):
        binary = directory / BINARY
        manifest = directory / "manifest.json"
        if directory.is_dir() and binary.is_file():
            entry = {"name": directory.name, "binary": binary, "sha256": sha256(binary)}
            entry["size"] = binary.stat().st_size
            entry["manifest"] = (
                json.loads(manifest.read_text(encoding="utf-8")) if manifest.is_file() else {}
            )
            builds.append(entry)
    return builds


def run(command):
    try:
        result = subprocess.run(command, capture_output=True, text=True, check=False)
    except FileNotFoundError:
        return None
    return result.stdout if result.returncode == 0 else None


def sections(binary):
    output = run(["readelf", "-SW", str(binary)])
    if not output:
        return None
    table = {}
    for line in output.splitlines():
        match = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+(\S+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)", line)
        if match:
            table[match.group(1)] = {
                "type": match.group(2),
                "size": int(match.group(5), 16),
            }
    return table or None


def strings(binary):
    try:
        result = subprocess.run(
            ["strings", "-a", "-n", "6", str(binary)], capture_output=True, check=False
        )
        if result.returncode == 0:
            return {line for line in result.stdout.split(b"\n") if line}
    except FileNotFoundError:
        pass
    with open(binary, "rb") as handle:
        return set(re.findall(rb"[\x20-\x7e]{6,}", handle.read()))


def first_difference(left, right):
    offset = 0
    with open(left, "rb") as a, open(right, "rb") as b:
        while True:
            chunk_a = a.read(1 << 20)
            chunk_b = b.read(1 << 20)
            if chunk_a != chunk_b:
                for index, (byte_a, byte_b) in enumerate(zip(chunk_a, chunk_b)):
                    if byte_a != byte_b:
                        return offset + index
                return offset + min(len(chunk_a), len(chunk_b))
            if not chunk_a:
                return None
            offset += len(chunk_a)


def diagnose(builds):
    left, right = builds
    print("\nDiagnostics")
    inputs = {"git_sha", "rustc", "platform", "version"}
    for key in sorted(inputs):
        values = [build["manifest"].get(key) for build in builds]
        state = "same" if values[0] == values[1] else "DIFFERENT"
        print(f"  build input {key}: {state} {values}")

    if left["size"] != right["size"]:
        print(f"  size: {left['size']} vs {right['size']} bytes")
    offset = first_difference(left["binary"], right["binary"])
    print(f"  first differing byte offset: {offset}")

    section_maps = [sections(build["binary"]) for build in builds]
    if all(section_maps):
        names = sorted(set(section_maps[0]) | set(section_maps[1]))
        differing = [
            name
            for name in names
            if section_maps[0].get(name) != section_maps[1].get(name)
        ]
        print(f"  sections: {len(names)} total, {len(differing)} differ")
        for name in differing[:20]:
            print(f"    {name}: {section_maps[0].get(name)} vs {section_maps[1].get(name)}")
        if not differing:
            print(
                "  every section has the same size and type; the difference is inside a "
                "section body (codegen, symbol table or debug info)"
            )
    else:
        print("  readelf is unavailable; section comparison skipped")

    string_sets = [strings(build["binary"]) for build in builds]
    only_left = sorted(string_sets[0] - string_sets[1])
    only_right = sorted(string_sets[1] - string_sets[0])
    print(f"  strings: {len(only_left)} only in {left['name']}, "
          f"{len(only_right)} only in {right['name']}")
    for label, values in (("only left", only_left), ("only right", only_right)):
        for value in values[:10]:
            print(f"    {label}: {value[:160]!r}")

    hints = sorted({match.decode(errors="replace") for value in only_left + only_right
                    for match in PATH_HINT.findall(value)})
    if hints:
        print("  embedded absolute paths found in the differing strings:")
        for hint in hints[:20]:
            print(f"    {hint}")
        print(
            "  -> extend RUSTFLAGS `--remap-path-prefix=<checkout>=<canonical>` so every "
            "builder path maps to the same prefix"
        )


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("artifacts", help="directory holding the per-build artifact folders")
    parser.add_argument("--summary", help="write a Markdown summary here")
    parser.add_argument("--expected-sha", help="also require this SHA-256")
    args = parser.parse_args(argv)

    builds = find_builds(args.artifacts)
    if len(builds) != 2:
        print(
            f"::error::expected exactly two builds under {args.artifacts}, found "
            f"{[build['name'] for build in builds]}"
        )
        return 2

    lines = []
    print(f"{builds[0]['name']}: {builds[0]['sha256']} ({builds[0]['size']} bytes)")
    print(f"{builds[1]['name']}: {builds[1]['sha256']} ({builds[1]['size']} bytes)")
    identical = builds[0]["sha256"] == builds[1]["sha256"]
    inputs_equal = all(
        builds[0]["manifest"].get(key) == builds[1]["manifest"].get(key)
        for key in ("git_sha", "rustc", "version")
    )

    lines.append("# Reproducible release build (G-13)")
    lines.append("")
    lines.append(f"Commit: `{builds[0]['manifest'].get('git_sha')}`")
    lines.append(f"rustc: `{builds[0]['manifest'].get('rustc')}`")
    lines.append("")
    lines.append("| build | directory | bytes | SHA-256 |")
    lines.append("| --- | --- | --- | --- |")
    for build in builds:
        lines.append(
            f"| {build['name']} | `{build['manifest'].get('checkout')}` | "
            f"{build['size']} | `{build['sha256']}` |"
        )
    lines.append("")

    if not inputs_equal:
        print("::error::the two builds did not use the same commit, rustc or version")
        lines.append("**FAIL**: the two builds did not use the same commit, rustc or version.")
        identical = False
    elif identical:
        print("identical: the two builds are byte-identical")
        lines.append("**PASS**: both builds produced the same SHA-256.")
    else:
        print("::error::the two release builds differ")
        lines.append("**FAIL**: the two builds differ; see the job log diagnostics.")
        diagnose(builds)

    if args.expected_sha and builds[0]["sha256"] != args.expected_sha:
        print(
            f"::error::SHA-256 {builds[0]['sha256']} does not match the expected "
            f"{args.expected_sha}"
        )
        lines.append(f"**FAIL**: builds differ from the expected SHA-256 `{args.expected_sha}`.")
        identical = False
    elif args.expected_sha:
        lines.append(f"Both builds match the expected SHA-256 `{args.expected_sha}`.")

    if args.summary:
        pathlib.Path(args.summary).write_text("\n".join(lines) + "\n", encoding="utf-8")
        print(f"summary written to {args.summary}")
    return 0 if identical else 1


if __name__ == "__main__":
    sys.exit(main())
