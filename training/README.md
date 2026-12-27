# training/: a small browser-use model

Scripts that turn recorded agent runs into a fine-tuned small model for `intelli-rust`. Full steps, hardware and cost are in
[`docs/MODEL-TRAINING.md`](../docs/MODEL-TRAINING.md).

## Status, honestly
| What | State |
|---|---|
| Data export with privacy scrub, synthetic generation, evaluation plumbing, publish | **Run here, with tests** (`python3 training/tests/test_training.py`, 11 tests) |
| Synthetic generation against the local test pages | **Run here** with the benchmark's scripted oracle as teacher (4 tasks, tiny) |
| `train_sft.py` real training, `merge_quantize.py` real merge | **Never run**: no GPU, no model weights, no huggingface.co access in the build environment. Only `--dry-run` was exercised |
| A trained model | **Does not exist.** Nothing here has been trained, quantised or evaluated as a model |
| `evaluate.py` against a real model | **Never run**; with `--stand-in oracle` it only proves the harness works (report says `oracle-stand-in`) |

## Pipeline
```
record_proxy.py ─┐                         ┌─ train_sft.py ─ merge_quantize.py ─ evaluate.py ─ publish.py
gen_synthetic.py ┴─ traces.jsonl ─ export_runs.py ─ sft.jsonl ┘
```
1. **Record** (`record_proxy.py`): the agent's audit log keeps actions only, not prompts, so runs are recorded by a proxy between
   `intelli-rust run --base-url` and the model server. Output: one JSON line per model call.
2. **Synthesize** (`gen_synthetic.py`): runs the real agent on the benchmark tasks against `fixtures/pages` with the oracle as teacher.
   Correct by construction, but four tasks on a few pages: it teaches the action format, not browsing in general.
3. **Export** (`export_runs.py`): prompt → action examples. Examples that mention private-vault placeholders (`{{private:..}}`,
   `[private:..]`), any value in `--deny-values-file`, or any label in `--deny-labels-file` are **dropped whole**; card numbers are
   masked; invalid actions and duplicates are dropped. Tested in `tests/test_training.py`.
4. **Train** (`train_sft.py`, `configs/sft_qwen2.5-1.5b.json`): QLoRA on Qwen2.5-1.5B-Instruct (Apache-2.0) with TRL.
5. **Merge and quantise** (`merge_quantize.py`): LoRA → merged HF → GGUF f16 → Q4_K_M with llama.cpp.
6. **Evaluate** (`evaluate.py`): runs the agent benchmark tasks against the model (served by `llama-server`) and reports success,
   calls and tokens. Compare with the base model's report.
7. **Publish** (`publish.py`): writes the real SHA-256 and size into `crates/ibos-model/manifest.json`. A tuned model is refused
   without an `endpoint` evaluation report.

## Dry run (no GPU, no browser, no network)
```bash
python3 training/gen_synthetic.py --dry-run --out /tmp/t.jsonl      # canned, hand-written 7-step fake set
python3 training/export_runs.py /tmp/t.jsonl --out /tmp/sft.jsonl   # drops the private and invalid ones, masks the card
python3 training/train_sft.py --config training/configs/sft_qwen2.5-1.5b.json --data /tmp/sft.jsonl --dry-run
python3 training/merge_quantize.py --adapter /tmp/a --out /tmp/m.gguf --dry-run
python3 training/evaluate.py --dry-run
```

## Privacy rules for traces
Traces hold page text and what was typed. Keep them out of git (`data/` is ignored). If you ran with `--private`, the agent never
saw values, but page text can still contain personal data: list known values in a deny file, and review a sample before training.
Do not train a shared model on traces from other people without their consent.
