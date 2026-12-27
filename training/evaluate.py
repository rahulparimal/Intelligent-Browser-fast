#!/usr/bin/env python3
"""Run the repository's agent benchmark tasks with a model and report success and token numbers.

    # a real model served by llama-server (or anything OpenAI-compatible)
    python training/evaluate.py --endpoint http://127.0.0.1:8080/v1 --model-name my-model --runs 5 --out eval.json
    # plumbing check with the benchmark's scripted oracle (NOT a model; results say so)
    python training/evaluate.py --stand-in oracle --runs 1 --out eval-oracle.json
    # no browser, no binary: checks the task list and the scoring, runs nothing
    python training/evaluate.py --dry-run

Every report carries "model_kind": "endpoint" or "oracle-stand-in". publish.py refuses a stand-in report. The tasks are the four of
bench/agent_bench.py on the local test site: a small, easy suite. Passing it does not show the model can browse the real web.
"""
from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path

from common import info
from publish import sha256_of


def summarise(results: list[dict]) -> dict:
    by_task: dict[str, list[dict]] = {}
    for r in results:
        by_task.setdefault(r["task"], []).append(r)
    med = lambda rs, k: statistics.median(x[k] for x in rs) if rs else None  # noqa: E731
    tasks = {t: {"runs": len(rs), "success_rate": sum(x["ok"] for x in rs) / len(rs), "median_calls": med(rs, "calls"),
                 "median_prompt_tokens": med(rs, "prompt_tokens"), "median_completion_tokens": med(rs, "completion_tokens"),
                 "median_wall_s": med(rs, "wall_s")} for t, rs in by_task.items()}
    return {"overall_success_rate": sum(r["ok"] for r in results) / len(results) if results else None, "runs": len(results), "tasks": tasks}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--endpoint", help="OpenAI-compatible base URL of the model, e.g. http://127.0.0.1:8080/v1")
    ap.add_argument("--model-name", default="local")
    ap.add_argument("--gguf", type=Path, help="the GGUF file the endpoint serves; its SHA-256 goes into the report (publish.py checks it)")
    ap.add_argument("--stand-in", choices=["oracle"], help="use the benchmark's scripted oracle instead of a model")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--tasks", nargs="*")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    import bench_adapter as ba

    tasks = a.tasks or list(ba.ab.TASKS)
    if a.dry_run:
        # the scoring, on canned answers: no browser, no binary
        ba.ab.Site.events[:] = [("submit", {"kind": "login", "email": "me@example.com"})]
        assert ba.ab.check("login", "Welcome me@example.com") and not ba.ab.check("login", "nope")
        info(f"dry run: tasks={tasks}; scoring self-check passed; nothing launched. Real run needs {ba.RUST} and Chromium.")
        return
    if bool(a.endpoint) == bool(a.stand_in):
        raise SystemExit("give exactly one of --endpoint or --stand-in oracle")
    why = ba.available()
    if why:
        raise SystemExit(f"cannot evaluate: {why}")
    if a.endpoint and not (a.gguf and a.gguf.is_file()):
        raise SystemExit("--endpoint needs --gguf <the file it serves>, so the report can say what was measured")
    base = ba.ab.start_site()
    results = []
    for task in tasks:
        for i in range(a.runs):
            up = ba.oracle_upstream(task, base) if a.stand_in else a.endpoint
            r = ba.run_task(task, base, up, f"{task}-{i}", "oracle" if a.stand_in else a.model_name)
            r.pop("records")
            results.append(r)
            info(f"{task} #{i}: ok={r['ok']} calls={r['calls']} prompt_tokens={r['prompt_tokens']} completion_tokens={r['completion_tokens']}")
    report = {"model_kind": "oracle-stand-in" if a.stand_in else "endpoint", "model": "oracle" if a.stand_in else a.model_name,
              "gguf_sha256": sha256_of(a.gguf) if a.gguf else None, "summary": summarise(results), "results": results,
              "caveat": "four easy tasks on a local test site; an oracle is a script, not a model" if a.stand_in
              else "four easy tasks on a local test site; not evidence about the open web"}
    text = json.dumps(report, indent=1)
    if a.out:
        a.out.write_text(text)
    print(json.dumps(report["summary"], indent=1))


if __name__ == "__main__":
    main()
