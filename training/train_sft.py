#!/usr/bin/env python3
"""LoRA / QLoRA supervised fine-tuning of the base model on exported prompt -> action examples (TRL + PEFT + bitsandbytes).

    python training/train_sft.py --config training/configs/sft_qwen2.5-1.5b.json --data data/sft.jsonl      # needs a CUDA GPU
    python training/train_sft.py --config ... --data ... --dry-run                                            # no GPU, no torch

--dry-run validates the config and the dataset (every line a prompt/completion pair whose completion is a valid action, no private
markers), estimates tokens and prints the plan. It imports nothing heavy and trains nothing.
The training path below has NOT been run in this repository (no GPU here); treat it as a starting point and read the TRL docs for
the version you install (the SFTConfig field names have changed between releases).
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path

from common import PRIVATE_MARKERS, info, parse_actions, read_jsonl

REQUIRED = {"base_model", "method", "lora", "train", "output_dir"}


def validate(cfg: dict, rows: list[dict]) -> list[str]:
    problems = [f"config is missing {k!r}" for k in sorted(REQUIRED - cfg.keys())]
    if not rows:
        problems.append("dataset is empty")
    for i, r in enumerate(rows, 1):
        try:
            prompt, completion = r["prompt"], r["completion"]
            reply = completion[-1]["content"]
        except (KeyError, IndexError, TypeError):
            problems.append(f"example {i}: needs 'prompt' and 'completion' message lists")
            continue
        if parse_actions(reply) is None:
            problems.append(f"example {i}: completion is not a valid action")
        text = json.dumps([prompt, completion])
        if any(m in text for m in PRIVATE_MARKERS):
            problems.append(f"example {i}: contains a private marker; re-run export_runs.py")
    return problems[:20]


def estimate_tokens(rows: list[dict]) -> int:
    """Crude (characters / 4). Only for the plan; the trainer counts for real."""
    return sum(len(json.dumps(r["prompt"])) + len(json.dumps(r["completion"])) for r in rows) // 4


def plan(cfg: dict, rows: list[dict]) -> dict:
    t = cfg["train"]
    steps_per_epoch = max(1, len(rows) // (t["per_device_batch_size"] * t["gradient_accumulation_steps"]))
    return {"base_model": cfg["base_model"], "method": cfg["method"], "examples": len(rows), "approx_tokens": estimate_tokens(rows),
            "epochs": t["epochs"], "optimizer_steps": steps_per_epoch * t["epochs"], "lora_r": cfg["lora"]["r"], "output_dir": cfg["output_dir"]}


def train(cfg: dict, data: Path) -> None:  # pragma: no cover - needs a GPU
    import torch
    from datasets import load_dataset
    from peft import LoraConfig
    from transformers import AutoModelForCausalLM, AutoTokenizer, BitsAndBytesConfig
    from trl import SFTConfig, SFTTrainer

    q = cfg.get("quantization") or {}
    bnb = None
    if cfg["method"] == "qlora":
        bnb = BitsAndBytesConfig(load_in_4bit=q["load_in_4bit"], bnb_4bit_quant_type=q["bnb_4bit_quant_type"],
                                 bnb_4bit_use_double_quant=q["bnb_4bit_use_double_quant"],
                                 bnb_4bit_compute_dtype=getattr(torch, q["bnb_4bit_compute_dtype"]))
    tok = AutoTokenizer.from_pretrained(cfg["base_model"])
    model = AutoModelForCausalLM.from_pretrained(cfg["base_model"], quantization_config=bnb, torch_dtype=torch.bfloat16, device_map="auto")
    lora = LoraConfig(r=cfg["lora"]["r"], lora_alpha=cfg["lora"]["alpha"], lora_dropout=cfg["lora"]["dropout"],
                      target_modules=cfg["lora"]["target_modules"], task_type="CAUSAL_LM")
    t = cfg["train"]
    args = SFTConfig(output_dir=cfg["output_dir"], num_train_epochs=t["epochs"], per_device_train_batch_size=t["per_device_batch_size"],
                     gradient_accumulation_steps=t["gradient_accumulation_steps"], learning_rate=t["learning_rate"],
                     lr_scheduler_type=t["lr_scheduler"], warmup_ratio=t["warmup_ratio"], bf16=t["bf16"], seed=t["seed"],
                     max_length=t["max_length"], completion_only_loss=t["completion_only_loss"], logging_steps=10,
                     save_strategy="epoch", report_to="none")
    ds = load_dataset("json", data_files=str(data), split="train").remove_columns(["meta"])
    trainer = SFTTrainer(model=model, args=args, train_dataset=ds, processing_class=tok, peft_config=lora)
    trainer.train()
    trainer.save_model(cfg["output_dir"])


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--config", type=Path, required=True)
    ap.add_argument("--data", type=Path, required=True)
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    cfg = json.loads(a.config.read_text())
    rows = read_jsonl(a.data)
    problems = validate(cfg, rows)
    if problems:
        raise SystemExit("invalid:\n  " + "\n  ".join(problems))
    p = plan(cfg, rows)
    info("plan: " + json.dumps(p))
    if a.dry_run:
        info("dry run: nothing was trained")
        return
    train(cfg, a.data)


if __name__ == "__main__":
    main()
