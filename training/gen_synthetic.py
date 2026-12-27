#!/usr/bin/env python3
"""Synthetic training tasks against the repository's local test pages.

Runs the real agent (`intelli-rust run`, headless Chromium) on the benchmark tasks (login, form, product, lookup) against the local
test site, with the benchmark's deterministic oracle as the "teacher", and records every prompt -> action step. The result is
correct by construction for these pages and says nothing about the open web.

LIMITS (read before training on this): the oracle is a script, not a model. It covers four tasks on a handful of pages, so the
data is tiny and repetitive; it teaches the action format and the page-line grammar, not general browsing. For real coverage,
record a strong model on many tasks with record_proxy.py and export with export_runs.py.

    python training/gen_synthetic.py --out data/synthetic_traces.jsonl --repeats 3
    python training/gen_synthetic.py --dry-run        # no browser, no binary: writes a tiny canned set
"""
from __future__ import annotations

import argparse
from pathlib import Path

from common import REPO, info, read_jsonl, write_jsonl

SAMPLE = REPO / "training" / "sample" / "tiny_traces.jsonl"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--repeats", type=int, default=1)
    ap.add_argument("--tasks", nargs="*", help="default: all benchmark tasks")
    ap.add_argument("--dry-run", action="store_true", help="do not launch anything; write the canned tiny set")
    a = ap.parse_args()
    if a.dry_run:
        rows = read_jsonl(SAMPLE)
        write_jsonl(a.out, rows)
        info(f"dry run: wrote {len(rows)} canned steps (hand-written, not recorded from the agent) to {a.out}")
        return
    import bench_adapter as ba  # imports the benchmark; only needed for a real run

    why = ba.available()
    if why:
        raise SystemExit(f"cannot generate: {why}")
    base = ba.ab.start_site()
    out, failed = [], 0
    for task in a.tasks or list(ba.ab.TASKS):
        for i in range(a.repeats):
            res = ba.run_task(task, base, ba.oracle_upstream(task, base), f"{task}-{i}", model_name="oracle")
            info(f"{task} #{i}: ok={res['ok']} steps={res['calls']}")
            failed += not res["ok"]
            out.extend(res["records"])
    write_jsonl(a.out, out)
    info(f"wrote {len(out)} recorded steps to {a.out} ({failed} runs did not succeed; export with --only-ok to skip them)")


if __name__ == "__main__":
    main()
