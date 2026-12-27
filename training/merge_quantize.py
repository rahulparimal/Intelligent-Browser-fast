#!/usr/bin/env python3
"""Merge the LoRA adapter into the base model and quantise to GGUF Q4_K_M with llama.cpp.

    python training/merge_quantize.py --adapter out/ibos-browser-1.5b-lora --base Qwen/Qwen2.5-1.5B-Instruct \
        --llama-cpp ~/llama.cpp --out out/ibos-browser-1.5b-q4_k_m.gguf
    python training/merge_quantize.py ... --dry-run      # prints the three steps, runs nothing

Steps: (1) peft `merge_and_unload` into a full-precision HF folder; (2) llama.cpp `convert_hf_to_gguf.py` to f16 GGUF;
(3) `llama-quantize` to Q4_K_M. NOT run in this repository (needs the adapter from a GPU run and a llama.cpp build).
"""
from __future__ import annotations

import argparse
import shlex
import subprocess
import sys
from pathlib import Path

from common import info


def commands(a: argparse.Namespace) -> list[list[str]]:
    merged = a.out.parent / (a.out.stem + "-merged")
    f16 = a.out.parent / (a.out.stem + "-f16.gguf")
    return [
        [sys.executable, __file__, "--merge-only", "--adapter", str(a.adapter), "--base", a.base, "--merged-dir", str(merged)],
        [sys.executable, str(a.llama_cpp / "convert_hf_to_gguf.py"), str(merged), "--outfile", str(f16), "--outtype", "f16"],
        [str(a.llama_cpp / "build" / "bin" / "llama-quantize"), str(f16), str(a.out), a.quant],
    ]


def merge(adapter: Path, base: str, merged: Path) -> None:  # pragma: no cover - needs torch
    import torch
    from peft import PeftModel
    from transformers import AutoModelForCausalLM, AutoTokenizer

    model = AutoModelForCausalLM.from_pretrained(base, torch_dtype=torch.bfloat16)
    model = PeftModel.from_pretrained(model, str(adapter)).merge_and_unload()
    model.save_pretrained(merged)
    AutoTokenizer.from_pretrained(base).save_pretrained(merged)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--adapter", type=Path, required=True)
    ap.add_argument("--base", default="Qwen/Qwen2.5-1.5B-Instruct")
    ap.add_argument("--llama-cpp", type=Path, default=Path("llama.cpp"))
    ap.add_argument("--out", type=Path, default=Path("out/ibos-browser-1.5b-q4_k_m.gguf"))
    ap.add_argument("--quant", default="Q4_K_M")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--merge-only", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--merged-dir", type=Path, help=argparse.SUPPRESS)
    a = ap.parse_args()
    if a.merge_only:
        merge(a.adapter, a.base, a.merged_dir)
        return
    for c in commands(a):
        info("$ " + shlex.join(c))
        if not a.dry_run:
            subprocess.run(c, check=True)
    info("dry run: nothing was executed" if a.dry_run else f"wrote {a.out}")


if __name__ == "__main__":
    main()
