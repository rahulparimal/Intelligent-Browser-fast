#!/usr/bin/env python3
"""Turn recorded traces (record_proxy.py output) into SFT examples: one prompt -> action line per step.

PRIVACY. An example is dropped whole (not edited) if its prompt or reply contains a private-vault placeholder or marker
(`{{private:..}}`, `[private:..]`, "Private values:"), any value listed in --deny-values-file, or any label in --deny-labels-file.
Card-number-like digit runs in what remains are masked. Only counts of drop reasons are printed, never content. Values are never
read from the vault by this script: if you keep private data, list it in the deny files (or run with --private off and nothing
private is in the traces to begin with).

Also dropped: replies that are not a valid action, and (with --only-ok) steps of runs not marked successful.

    python training/export_runs.py traces.jsonl --out data/sft.jsonl [--deny-values-file v.txt] [--deny-labels-file l.txt]
"""
from __future__ import annotations

import argparse
import collections
import hashlib
from pathlib import Path

from common import Scrubber, info, parse_actions, read_jsonl, write_jsonl


def load_list(p: Path | None) -> list[str]:
    # utf-8-sig: a file saved by Windows with a byte order mark must not hide its first value
    if not p:
        return []
    with open(p, encoding="utf-8-sig") as f:
        return [l.rstrip("\r\n") for l in f if l.strip()]


def export(traces: list[dict], scrub: Scrubber, only_ok: bool = False) -> tuple[list[dict], collections.Counter]:
    out, dropped, seen = [], collections.Counter(), set()
    for t in traces:
        if only_ok and t.get("ok") is not True:
            dropped["run-not-successful"] += 1
            continue
        system, user, reply = t.get("system", ""), t.get("user", ""), t.get("reply", "")
        why = scrub.reason_to_drop("\n".join((system, user, reply)))
        if why:
            dropped[why] += 1
            continue
        if parse_actions(reply) is None:
            dropped["not-a-valid-action"] += 1
            continue
        system, user, reply = scrub.clean(system), scrub.clean(user), scrub.clean(reply)  # hash what is exported, not what was masked
        key = hashlib.sha256(f"{system}\0{user}\0{reply}".encode()).hexdigest()
        if key in seen:
            dropped["duplicate"] += 1
            continue
        seen.add(key)
        out.append({
            "prompt": [{"role": "system", "content": system}, {"role": "user", "content": user}],
            "completion": [{"role": "assistant", "content": reply}],
            "meta": {"source": t.get("source", "recorded"), "id": key[:12]},
        })
    return out, dropped


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("traces", type=Path, nargs="+")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--deny-values-file", type=Path, help="one private value per line; any example containing one is dropped")
    ap.add_argument("--deny-labels-file", type=Path, help="one vault label per line; any example containing one is dropped")
    ap.add_argument("--only-ok", action="store_true", help="keep only steps of runs whose trace says ok=true")
    a = ap.parse_args()
    traces = [r for p in a.traces for r in read_jsonl(p)]
    rows, dropped = export(traces, Scrubber(load_list(a.deny_values_file), load_list(a.deny_labels_file)), a.only_ok)
    write_jsonl(a.out, rows)
    info(f"read {len(traces)} steps, wrote {len(rows)} examples to {a.out}; dropped: {dict(dropped) or 'none'}")


if __name__ == "__main__":
    main()
