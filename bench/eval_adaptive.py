#!/usr/bin/env python3
"""Evaluate calibrated adaptive relocation accuracy, false-adoption rate,
abstention recall, and Brier calibration score (§4.2)."""
from __future__ import annotations

import argparse
import json
import pathlib
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rust-bin", default=str(ROOT / "target" / "debug" / "rustscrapling"))
    ap.add_argument("--dataset", default=str(ROOT / "bench" / "adaptive_dataset.json"))
    ap.add_argument("--percentage", type=int, default=45)
    ap.add_argument("--min-confidence", type=float, default=0.50)
    ap.add_argument("--out", default=str(ROOT / "bench" / "results" / "adaptive_eval.json"))
    args = ap.parse_args()

    cases = json.loads(pathlib.Path(args.dataset).read_text(encoding="utf-8"))
    results = []
    pos_total = pos_correct = neg_total = neg_false_adopt = 0
    brier_terms = []

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = pathlib.Path(tmp)
        for c in cases:
            db = tmp_dir / f"{c['id']}.db"
            before = tmp_dir / f"{c['id']}_before.html"
            after = tmp_dir / f"{c['id']}_after.html"
            before.write_text(c["before_html"], encoding="utf-8")
            after.write_text(c["after_html"], encoding="utf-8")

            subprocess.run(
                [
                    args.rust_bin,
                    "select",
                    str(before),
                    "--css",
                    c["orig_css"],
                    "--id",
                    c["id"],
                    "--auto-save",
                    "--storage-file",
                    str(db),
                ],
                check=True,
                capture_output=True,
            )
            proc = subprocess.run(
                [
                    args.rust_bin,
                    "relocate",
                    str(after),
                    "--id",
                    c["id"],
                    "--percentage",
                    str(args.percentage),
                    "--min-confidence",
                    str(args.min_confidence),
                    "--storage-file",
                    str(db),
                    "--report",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            rep = json.loads(proc.stdout)
            adopted = rep["decision"] == "adopted"
            best_conf = rep["top_k"][0]["confidence"] if rep["top_k"] else 0.0
            y = 1.0 if c["expect_adopt"] else 0.0
            brier_terms.append((best_conf - y) ** 2)

            if c["expect_adopt"]:
                pos_total += 1
                ok = adopted and any(s["tag"] == c["expected_tag"] for s in rep["selected"])
                if ok:
                    pos_correct += 1
            else:
                neg_total += 1
                ok = not adopted
                if adopted:
                    neg_false_adopt += 1

            results.append(
                {
                    "id": c["id"],
                    "expect_adopt": c["expect_adopt"],
                    "decision": rep["decision"],
                    "best_confidence": best_conf,
                    "passed": ok,
                    "abstain_reason": rep.get("abstain_reason"),
                }
            )

    summary = {
        "total_cases": len(cases),
        "positive_cases": pos_total,
        "negative_cases": neg_total,
        "accuracy": round(pos_correct / pos_total, 4) if pos_total else 0.0,
        "false_adoption_rate": round(neg_false_adopt / neg_total, 4) if neg_total else 0.0,
        "abstention_recall": round((neg_total - neg_false_adopt) / neg_total, 4) if neg_total else 0.0,
        "brier_score": round(sum(brier_terms) / len(brier_terms), 4) if brier_terms else 0.0,
        "cases": results,
    }
    out_path = pathlib.Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
    print(json.dumps({k: v for k, v in summary.items() if k != "cases"}, indent=2))


if __name__ == "__main__":
    main()
