#!/usr/bin/env python3
"""Write a model's real SHA-256 and size into crates/ibos-model/manifest.json, so that `intelli-rust model install` accepts it.

    python training/publish.py --id ibos-browser-1.5b-q4_k_m --gguf out/ibos-browser-1.5b-q4_k_m.gguf \
        --url https://<where you uploaded it>/ibos-browser-1.5b-q4_k_m.gguf --eval-report eval.json
    python training/publish.py --id qwen2.5-1.5b-instruct-q4_k_m --gguf qwen2.5-1.5b-instruct-q4_k_m.gguf     # the upstream base file

Guards: the file must exist and be a GGUF (magic bytes); the URL must be https; for an entry marked tuned_for_browser an
--eval-report from a real endpoint (not the oracle stand-in) is required, so the manifest cannot claim a tuned model that nobody
measured. After publishing, update the two tests that assert "not published yet" (crates/ibos-model manifest test, crates/ibos-cli
tests/model.rs) and set "default" to the tuned model only if its report beats the base model's.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

from common import MANIFEST, info


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def publish(manifest_path: Path, model_id: str, gguf: Path, url: str | None, eval_report: Path | None) -> dict:
    m = json.loads(manifest_path.read_text())
    entry = next((e for e in m["models"] if e["id"] == model_id), None)
    if entry is None:
        raise SystemExit(f"unknown id {model_id!r}; known: {[e['id'] for e in m['models']]}")
    if not gguf.is_file():
        raise SystemExit(f"{gguf} does not exist")
    with open(gguf, "rb") as f:
        if f.read(4) != b"GGUF":
            raise SystemExit(f"{gguf} is not a GGUF file (bad magic)")
    if entry["tuned_for_browser"]:
        if not eval_report:
            raise SystemExit("a tuned model needs --eval-report (output of evaluate.py against the model itself)")
        rep = json.loads(eval_report.read_text())
        if rep.get("model_kind") != "endpoint":
            raise SystemExit(f"{eval_report} is a {rep.get('model_kind')!r} report, not a measurement of a model")
    url = url or entry["url"]
    if not url.startswith("https://"):
        raise SystemExit("--url must be an https URL where the file will be served from")
    entry["sha256"] = sha256_of(gguf)
    entry["size_bytes"] = gguf.stat().st_size
    entry["approx_size_mb"] = round(entry["size_bytes"] / 1_000_000)
    entry["url"] = url
    manifest_path.write_text(json.dumps(m, indent=2) + "\n")
    return entry


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--id", required=True)
    ap.add_argument("--gguf", type=Path, required=True)
    ap.add_argument("--url")
    ap.add_argument("--eval-report", type=Path)
    ap.add_argument("--manifest", type=Path, default=MANIFEST)
    a = ap.parse_args()
    e = publish(a.manifest, a.id, a.gguf, a.url, a.eval_report)
    info(f"pinned {e['id']}: sha256={e['sha256']} size={e['size_bytes']}")
    info("now: update the 'not published yet' tests, run `cargo test -p ibos-model`, commit the manifest.")


if __name__ == "__main__":
    main()
