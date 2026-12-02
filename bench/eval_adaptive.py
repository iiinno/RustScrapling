#!/usr/bin/env python3
"""Evaluate adaptive relocation accuracy, false adoption rate, and abstention recall."""
from __future__ import annotations

import argparse
import json
import pathlib
import subprocess
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[1]
DATASET = ROOT / "bench" / "adaptive_dataset.json"
OUT_JSON = ROOT / "bench" / "results" / "adaptive_eval.json"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rust-bin", default=str(ROOT / "target" / "release" / "rustscrapling"))
    ap.add_argument("--dataset", default=str(DATASET))
    ap.add_argument("--out", default=str(OUT_JSON))
    args = ap.parse_args()

    cases = json.loads(pathlib.Path(args.dataset).read_text(encoding="utf-8"))
    results = []
    pos_total = pos_correct = 0
    neg_total = neg_false_adopted = neg_abstained = 0

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = pathlib.Path(tmp)
        db_path = tmp_dir / "adaptive.db"
        audit_path = tmp_dir / "audit.jsonl"

        for c in cases:
            before_f = tmp_dir / f"{c['id']}_before.html"
            after_f = tmp_dir / f"{c['id']}_after.html"
            before_f.write_text(c["before_html"], encoding="utf-8")
            after_f.write_text(c["after_html"], encoding="utf-8")

            # Save element from before_html
            subprocess.run(
                [
                    args.rust_bin,
                    "select",
                    str(before_f),
                    "--css",
                    c["save_css"],
                    "--auto-save",
                    "--id",
                    c["id"],
                    "--storage-file",
                    str(db_path),
                    "--url",
                    "https://example.com/",
                ],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

            t0 = time.perf_counter()
            proc = subprocess.run(
                [
                    args.rust_bin,
                    "relocate",
                    str(after_f),
                    "--id",
                    c["id"],
                    "--percentage",
                    str(c["percentage"]),
                    "--min-confidence",
                    str(c["min_confidence"]),
                    "--top-k",
                    "3",
                    "--audit-log",
                    str(audit_path),
                    "--report",
                    "--storage-file",
                    str(db_path),
                    "--url",
                    "https://example.com/",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            rep = json.loads(proc.stdout)
            decision = rep["decision"]
            top1_path = rep["selected"][0]["element_path"] if rep["selected"] else None

            if c["expect_adopted"]:
                pos_total += 1
                ok = decision == "adopted" and top1_path == c["expected_path"]
                if ok:
                    pos_correct += 1
            else:
                neg_total += 1
                if decision == "abstained":
                    neg_abstained += 1
                    ok = True
                else:
                    neg_false_adopted += 1
                    ok = False

            results.append(
                {
                    "id": c["id"],
                    "category": c["category"],
                    "expect_adopted": c["expect_adopted"],
                    "decision": decision,
                    "top1_path": top1_path,
                    "expected_path": c["expected_path"],
                    "top1_confidence": rep["top_k"][0]["confidence"] if rep["top_k"] else 0.0,
                    "abstain_reason": rep.get("abstain_reason"),
                    "ok": ok,
                    "elapsed_ms": round(elapsed_ms, 2),
                }
            )

        audit_lines = [line for line in audit_path.read_text(encoding="utf-8").splitlines() if line.strip()]

    summary = {
        "positive_cases": pos_total,
        "positive_correct": pos_correct,
        "accuracy": round(pos_correct / pos_total, 4) if pos_total else 0.0,
        "negative_cases": neg_total,
        "false_adoptions": neg_false_adopted,
        "false_adoption_rate": round(neg_false_adopted / neg_total, 4) if neg_total else 0.0,
        "abstention_recall": round(neg_abstained / neg_total, 4) if neg_total else 0.0,
        "audit_entries_recorded": len(audit_lines),
        "cases": results,
    }
    out_p = pathlib.Path(args.out)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    out_p.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
    print(json.dumps(summary, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
