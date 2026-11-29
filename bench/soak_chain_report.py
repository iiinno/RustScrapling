#!/usr/bin/env python3
"""Assemble the evidence of a `g10-soak-chain.yml` run.

Reads every `segment-*-summary.json` that the downloadable work artifacts
contain (the caller extracts them under one directory per segment), picks the
last segment's summary as the authoritative chain state, and writes:

  * `chain-summary.json` - profile, collected segments, per-segment table and the
    measured `chain.g10_evidence` / `g10_eligible` verdict;
  * `chain-report.md`   - the same as a Markdown table, appended to the run
    summary by the workflow.

Nothing is judged here: the verdict is what `bench/soak.py` computed from the
measured samples. This script only reads and formats it, so a reporting bug can
never turn a failed soak into a pass.

  python3 bench/soak_chain_report.py --root segments \
      --profile full --planned-segments 5 --planned-total-seconds 90000 \
      --out-json chain-summary.json --out-markdown chain-report.md
"""

from __future__ import annotations

import argparse
import json
import pathlib


def collect(root: pathlib.Path) -> list[dict]:
    """One summary per segment.

    Every work artifact carries the cumulative chain, so segment 1's summary
    appears in all five artifacts. Keep the newest copy of each index: artifacts
    are downloaded in name order, so a later copy is the more complete one.
    """
    by_index: dict[int, dict] = {}
    if not root.is_dir():
        return []
    for directory in sorted(root.iterdir()):
        if not directory.is_dir():
            continue
        for path in sorted(directory.glob("segment-*-summary.json")):
            try:
                summary = json.loads(path.read_text())
            except (OSError, ValueError) as error:
                print(f"warning: cannot read {path}: {error}")
                continue
            by_index[int(summary.get("segment_index", 0))] = summary
    return [by_index[index] for index in sorted(by_index)]


def render(bundle: dict) -> str:
    chain = bundle["chain"]
    verdict = bundle["verdict"]
    lines = [
        "# G-10 soak chain",
        "",
        f"- profile: `{bundle['profile']}`",
        f"- reason: {bundle['reason']}",
        f"- planned: {bundle['planned_segments']} segments / {bundle['planned_total_seconds']}s",
        f"- collected segments: {bundle['collected_segments'] or 'none'}",
        f"- cumulative soak: {chain.get('cumulative_duration_s')}s / "
        f"{chain.get('cumulative_cycles')} cycles / {chain.get('cumulative_samples')} samples",
        f"- failures: {chain.get('failure_count')}",
        f"- verdict: {'pass' if verdict.get('pass') else 'fail'}",
        f"- G-10 eligible (measured): {bundle['g10_eligible']}",
        "",
        "| segment | duration s | cycles | boundary | handoff | failures | verdict |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for entry in chain.get("per_segment", []):
        boundary = entry.get("boundary") or {}
        handoff = entry.get("handoff") or {}
        lines.append(
            f"| {entry['index']} | {entry['duration_s']} | {entry['cycles']} | "
            f"{'ok' if boundary.get('ok', True) else 'FAIL'} | "
            f"{'ok' if handoff.get('ok', True) else 'FAIL'} | "
            f"{entry.get('failures')} | {'pass' if entry['verdict']['pass'] else 'FAIL'} |")
    evidence = chain.get("evidence") or {}
    if evidence:
        lines += ["", "## Measured conditions", "", "| condition | met |", "| --- | --- |"]
        lines += [f"| {name} | {'yes' if met else 'no'} |" for name, met in evidence.items()]
    reasons = verdict.get("reasons") or []
    if reasons:
        lines += ["", "## Reasons", ""] + [f"- {reason}" for reason in reasons]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path("segments"))
    parser.add_argument("--profile", default="unknown")
    parser.add_argument("--reason", default="")
    parser.add_argument("--planned-segments", type=int, default=0)
    parser.add_argument("--planned-total-seconds", type=int, default=0)
    parser.add_argument("--out-json", type=pathlib.Path, default=pathlib.Path("chain-summary.json"))
    parser.add_argument("--out-markdown", type=pathlib.Path, default=pathlib.Path("chain-report.md"))
    args = parser.parse_args()

    summaries = collect(args.root)
    last = summaries[-1] if summaries else None
    chain = dict((last or {}).get("chain") or {})
    chain["cumulative_samples"] = (last or {}).get("samples")
    chain["failure_count"] = (last or {}).get("failures")
    bundle = {
        "profile": args.profile,
        "reason": args.reason or "(none)",
        "planned_segments": args.planned_segments,
        "planned_total_seconds": args.planned_total_seconds,
        "collected_segments": [int(summary.get("segment_index", 0)) for summary in summaries],
        "g10_eligible": bool(chain.get("g10_eligible", False)),
        "chain": chain,
        "verdict": (last or {}).get("verdict") or {"pass": False, "reasons": ["no segment summary"]},
        "final_segment_summary": last,
    }
    args.out_json.write_text(json.dumps(bundle, indent=1) + "\n")
    markdown = render(bundle)
    args.out_markdown.write_text(markdown)
    print(markdown)
    if not bundle["g10_eligible"]:
        print("::warning::this run does not satisfy the measured G-10 conditions")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
