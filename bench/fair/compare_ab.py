#!/usr/bin/env python3
"""Compare two bench/fair tool configurations for Issue #93 hedged A/B gating.

Reads one or more JSON Lines files produced by `bench/fair/run.py`, aggregates
overall and per-category (A/B/C/D) success counts (`error_route` excluded from
the denominator, matching `summary.py` and `report.py`), success latency p50
(median) and p90 (nearest-rank), deltas (`s` and `%`), peak RSS p50 (MB), CPU
p50 (s), and evaluates the Issue #93 acceptance gate:

    PASS iff candidate ok >= baseline ok AND candidate success p90 <= target
    (and both baseline and candidate have at least one non-route-error trial).

Standard library only; no network access.
"""
from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
from pathlib import Path

DEFAULT_CATEGORIES = ("A", "B", "C", "D")


def percentile(values: list[float], p: float) -> float | None:
    """Nearest-rank percentile matching bench/fair/report.py and summary.py."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil(p / 100.0 * len(ordered)))
    return float(ordered[rank - 1])


def median_or_none(values: list[float]) -> float | None:
    if not values:
        return None
    return float(statistics.median(values))


def load_rows(paths: list[str]) -> list[dict]:
    rows: list[dict] = []
    for raw_path in paths:
        path = Path(raw_path)
        try:
            fh = path.open(encoding="utf-8")
        except OSError as exc:
            raise SystemExit(f"{path}: failed to read file: {exc}") from exc
        with fh:
            for lineno, line in enumerate(fh, 1):
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    rows.append(json.loads(stripped))
                except json.JSONDecodeError as exc:
                    raise SystemExit(f"{path}:{lineno}: invalid JSON: {exc}") from exc
    return rows


def summarize_tool(rows: list[dict], tool: str) -> dict:
    tool_rows = [r for r in rows if r.get("tool") == tool]
    route_errors = sum(1 for r in tool_rows if r.get("error_route"))
    trials = [r for r in tool_rows if not r.get("error_route")]
    ok_rows = [r for r in trials if r.get("verdict") == "ok"]

    ok_elapsed = [
        float(r["elapsed_s"]) for r in ok_rows if r.get("elapsed_s") is not None
    ]
    rss_vals = [
        float(r["peak_rss_mb"]) for r in trials if r.get("peak_rss_mb") is not None
    ]
    cpu_vals = [float(r["cpu_s"]) for r in trials if r.get("cpu_s") is not None]

    n = len(trials)
    ok = len(ok_rows)
    return {
        "tool": tool,
        "n_all": len(tool_rows),
        "route_errors": route_errors,
        "n": n,
        "ok": ok,
        "rate": (ok / n) if n else None,
        "ok_p50_s": median_or_none(ok_elapsed),
        "ok_p90_s": percentile(ok_elapsed, 90),
        "peak_rss_p50_mb": median_or_none(rss_vals),
        "cpu_p50_s": median_or_none(cpu_vals),
    }


def _diff(cand: float | None, base: float | None) -> float | None:
    if cand is None or base is None:
        return None
    return cand - base


def _pct_diff(cand: float | None, base: float | None) -> float | None:
    if cand is None or base is None or base == 0:
        return None
    return (cand - base) / base * 100.0


def compute_delta(base: dict, cand: dict) -> dict:
    rate_delta_pp = None
    if base["rate"] is not None and cand["rate"] is not None:
        rate_delta_pp = (cand["rate"] - base["rate"]) * 100.0
    return {
        "ok_delta": cand["ok"] - base["ok"],
        "n_delta": cand["n"] - base["n"],
        "rate_delta_pp": rate_delta_pp,
        "ok_p50_delta_s": _diff(cand["ok_p50_s"], base["ok_p50_s"]),
        "ok_p50_delta_pct": _pct_diff(cand["ok_p50_s"], base["ok_p50_s"]),
        "ok_p90_delta_s": _diff(cand["ok_p90_s"], base["ok_p90_s"]),
        "ok_p90_delta_pct": _pct_diff(cand["ok_p90_s"], base["ok_p90_s"]),
        "peak_rss_p50_delta_mb": _diff(
            cand["peak_rss_p50_mb"], base["peak_rss_p50_mb"]
        ),
        "cpu_p50_delta_s": _diff(cand["cpu_p50_s"], base["cpu_p50_s"]),
    }


def evaluate_gate(base: dict, cand: dict, p90_target: float) -> dict:
    reasons: list[str] = []
    if base["n"] == 0:
        reasons.append(f"no baseline trials for {base['tool']}")
    if cand["n"] == 0:
        reasons.append(f"no candidate trials for {cand['tool']}")

    ok_non_regression = base["n"] > 0 and cand["n"] > 0 and cand["ok"] >= base["ok"]
    if base["n"] > 0 and cand["n"] > 0 and cand["ok"] < base["ok"]:
        reasons.append(
            f"candidate ok regressed ({cand['ok']} < baseline {base['ok']})"
        )

    cand_p90 = cand["ok_p90_s"]
    p90_meets_target = cand_p90 is not None and cand_p90 <= p90_target
    if cand["n"] > 0 and cand_p90 is None:
        reasons.append("candidate has no successful trials for p90")
    elif cand_p90 is not None and cand_p90 > p90_target:
        reasons.append(
            f"candidate p90 exceeds target ({cand_p90:.2f}s > {p90_target:.2f}s)"
        )

    passed = ok_non_regression and p90_meets_target
    return {
        "verdict": "PASS" if passed else "FAIL",
        "passed": passed,
        "ok_non_regression": ok_non_regression,
        "p90_meets_target": p90_meets_target,
        "p90_target_s": p90_target,
        "reasons": reasons,
    }


def compare_rows(
    rows: list[dict],
    *,
    baseline: str = "rustscrapling_warm_nohedge",
    candidate: str = "rustscrapling_warm",
    p90_target: float = 3.0,
    exclude_unverified: bool = False,
    sources: list[str] | None = None,
) -> dict:
    unverified_total = sum(1 for r in rows if r.get("expected_text_unverified"))
    if exclude_unverified:
        filtered = [r for r in rows if not r.get("expected_text_unverified")]
        excluded_unverified = unverified_total
    else:
        filtered = list(rows)
        excluded_unverified = 0

    relevant_cats = {
        str(r["category"])
        for r in filtered
        if r.get("tool") in (baseline, candidate) and r.get("category") is not None
    }
    extra_cats = sorted(c for c in relevant_cats if c not in DEFAULT_CATEGORIES)
    category_order = [*DEFAULT_CATEGORIES, *extra_cats]

    base_summary = summarize_tool(filtered, baseline)
    cand_summary = summarize_tool(filtered, candidate)
    overall_delta = compute_delta(base_summary, cand_summary)

    categories: dict[str, dict] = {}
    for cat in category_order:
        cat_rows = [r for r in filtered if r.get("category") == cat]
        cb = summarize_tool(cat_rows, baseline)
        cc = summarize_tool(cat_rows, candidate)
        categories[cat] = {
            "baseline": cb,
            "candidate": cc,
            "delta": compute_delta(cb, cc),
        }

    gate = evaluate_gate(base_summary, cand_summary, p90_target)
    return {
        "sources": sources or [],
        "total_rows": len(rows),
        "filtered_rows": len(filtered),
        "exclude_unverified": exclude_unverified,
        "unverified_rows": unverified_total,
        "excluded_unverified_rows": excluded_unverified,
        "baseline_tool": baseline,
        "candidate_tool": candidate,
        "p90_target_s": p90_target,
        "category_order": category_order,
        "baseline": base_summary,
        "candidate": cand_summary,
        "delta": overall_delta,
        "categories": categories,
        "gate": gate,
    }


def _fmt_num(val: float | None, digits: int = 2) -> str:
    return "-" if val is None else f"{val:.{digits}f}"


def _fmt_signed_metric(delta: float | None, pct: float | None, unit: str = "s") -> str:
    if delta is None:
        return "-"
    base = f"{delta:+.2f}{unit}"
    if pct is None:
        return base
    return f"{base} ({pct:+.1f}%)"


def _fmt_ok_n(summary: dict, *, with_pct: bool = False) -> str:
    text = f"{summary['ok']}/{summary['n']}"
    if with_pct and summary["rate"] is not None:
        text += f" ({summary['rate'] * 100.0:.1f}%)"
    return text


def render_markdown(report: dict) -> str:
    cats = report["category_order"]
    base = report["baseline"]
    cand = report["candidate"]
    delta = report["delta"]
    gate = report["gate"]

    lines: list[str] = []
    if report["sources"]:
        names = ", ".join(Path(s).name for s in report["sources"])
        suffix = (
            f" (excluded {report['excluded_unverified_rows']} unverified rows)"
            if report["exclude_unverified"]
            else ""
        )
        lines.append(f"Inputs: {names} ({report['filtered_rows']} rows){suffix}")
    lines.append(
        f"Comparison: `{cand['tool']}` (candidate) vs `{base['tool']}` (baseline) | "
        f"p90 target <= {gate['p90_target_s']:.2f}s | `error_route` excluded from `n`."
    )
    lines.append("")

    cat_headers = " | ".join(cats)
    cat_align = " | ".join("---:" for _ in cats)
    lines.append(
        f"| Config | {cat_headers} | All (ok/n) | Success p50 (s) | Success p90 (s) | "
        "Peak RSS p50 (MB) | CPU p50 (s) |"
    )
    lines.append(f"|---|{cat_align}|---:|---:|---:|---:|---:|")

    base_cat_cells = " | ".join(
        _fmt_ok_n(report["categories"][c]["baseline"]) for c in cats
    )
    cand_cat_cells = " | ".join(
        _fmt_ok_n(report["categories"][c]["candidate"]) for c in cats
    )
    delta_cat_cells = " | ".join(
        f"{report['categories'][c]['delta']['ok_delta']:+d}" for c in cats
    )

    lines.append(
        f"| `{base['tool']}` (baseline) | {base_cat_cells} | "
        f"{_fmt_ok_n(base, with_pct=True)} | {_fmt_num(base['ok_p50_s'])} | "
        f"{_fmt_num(base['ok_p90_s'])} | {_fmt_num(base['peak_rss_p50_mb'], 1)} | "
        f"{_fmt_num(base['cpu_p50_s'])} |"
    )
    lines.append(
        f"| `{cand['tool']}` (candidate) | {cand_cat_cells} | "
        f"{_fmt_ok_n(cand, with_pct=True)} | {_fmt_num(cand['ok_p50_s'])} | "
        f"{_fmt_num(cand['ok_p90_s'])} | {_fmt_num(cand['peak_rss_p50_mb'], 1)} | "
        f"{_fmt_num(cand['cpu_p50_s'])} |"
    )

    all_delta = f"{delta['ok_delta']:+d}"
    if delta["rate_delta_pp"] is not None:
        all_delta += f" ({delta['rate_delta_pp']:+.1f}pp)"
    rss_delta = (
        "-"
        if delta["peak_rss_p50_delta_mb"] is None
        else f"{delta['peak_rss_p50_delta_mb']:+.1f}"
    )
    cpu_delta = (
        "-" if delta["cpu_p50_delta_s"] is None else f"{delta['cpu_p50_delta_s']:+.2f}"
    )
    lines.append(
        f"| Delta (candidate - baseline) | {delta_cat_cells} | {all_delta} | "
        f"{_fmt_signed_metric(delta['ok_p50_delta_s'], delta['ok_p50_delta_pct'])} | "
        f"{_fmt_signed_metric(delta['ok_p90_delta_s'], delta['ok_p90_delta_pct'])} | "
        f"{rss_delta} | {cpu_delta} |"
    )
    lines.append("")

    if base["route_errors"] or cand["route_errors"]:
        lines.append(
            f"Route errors excluded: baseline={base['route_errors']}, "
            f"candidate={cand['route_errors']}."
        )
    if not report["exclude_unverified"] and report["unverified_rows"]:
        lines.append(
            f"Note: includes {report['unverified_rows']} rows with "
            "`expected_text_unverified=true` (pass `--exclude-unverified` to drop)."
        )

    if gate["passed"]:
        detail = (
            f"candidate ok {cand['ok']} >= baseline ok {base['ok']}; "
            f"candidate p90 {cand['ok_p90_s']:.2f}s <= target {gate['p90_target_s']:.2f}s"
        )
    else:
        detail = "; ".join(gate["reasons"])
    lines.append(f"**Issue #93 Gate: {gate['verdict']}** ({detail})")
    return "\n".join(lines) + "\n"


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Compare hedged vs non-hedged bench/fair JSONL results for Issue #93."
    )
    parser.add_argument(
        "jsonl",
        nargs="+",
        help="One or more bench/fair JSONL result files.",
    )
    parser.add_argument(
        "--baseline",
        default="rustscrapling_warm_nohedge",
        help="Baseline tool name (default: rustscrapling_warm_nohedge).",
    )
    parser.add_argument(
        "--candidate",
        default="rustscrapling_warm",
        help="Candidate tool name (default: rustscrapling_warm).",
    )
    parser.add_argument(
        "--p90-target",
        type=float,
        default=3.0,
        help="Maximum allowed candidate success p90 latency in seconds (default: 3.0).",
    )
    parser.add_argument(
        "--exclude-unverified",
        action="store_true",
        help="Exclude rows with expected_text_unverified=true.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON to stdout instead of Markdown.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    rows = load_rows(args.jsonl)
    report = compare_rows(
        rows,
        baseline=args.baseline,
        candidate=args.candidate,
        p90_target=args.p90_target,
        exclude_unverified=args.exclude_unverified,
        sources=args.jsonl,
    )
    if args.json:
        sys.stdout.write(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    else:
        sys.stdout.write(render_markdown(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
