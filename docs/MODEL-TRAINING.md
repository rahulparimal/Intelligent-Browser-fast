# Training the small browser-use model

**Status: nothing in this document has been run on a GPU.** The build environment had no GPU, no access to huggingface.co and no
model weights. The scripts' data steps were run and tested; training, merging, quantising and the evaluation of a real model were
not. Costs and times below are planning estimates from typical published QLoRA throughput, not measurements; check them on the
first run.

## What is being trained, and why that base
* Base: **Qwen2.5-1.5B-Instruct** (Apache-2.0, so it can be redistributed and fine-tuned without a custom licence; Qwen2.5-3B uses a
  more restrictive licence, Llama 3.2 3B the Llama community licence with its own conditions).
* Goal: emit the agent's one-line JSON actions (`{"a":"click","h":12}` …) from the distilled page view reliably, which a 1.5B
  instruct model often does not do untuned. The model is **not** expected to match a large hosted model on hard or open-ended
  pages; the first evaluation decides whether it is worth shipping at all.
* Output: GGUF **Q4_K_M** (about 1.1 GB), downloaded by `intelli-rust model install`. Weights are never compiled into the binary.

## Hardware and cost (estimates)
| Item | Need |
|---|---|
| GPU | One 24 GB card (RTX 4090 / A10 / L4) is enough for QLoRA on 1.5B; an A100 40 GB is faster |
| Disk | 30 GB (base model, merged f16 about 3 GB, GGUF files, checkpoints) |
| Time | A few thousand to ~20k examples of about 2k tokens, 3 epochs: roughly 1 to 4 hours on a 4090/A100 |
| Cost | Rented at about $0.3 to $2 per GPU-hour: **about $5 to $30** including a failed first attempt |
| Your laptop | Only for the final test: 8 GB RAM, no GPU needed for the 1.5B Q4 model |

## Steps
Run from the repository root. `data/` and `out/` are git-ignored.

1. **Collect data** (on your laptop; needs a browser and `cargo build --release -p ibos-cli`)
   ```bash
   python3 training/gen_synthetic.py --out data/synth_traces.jsonl --repeats 20      # oracle teacher, 4 tasks: small and repetitive
   ```
   For real coverage record a strong hosted model on many tasks of your own: start `OPENAI_API_KEY=... python3 training/record_proxy.py
   --upstream https://<provider>/v1 --api-key-env OPENAI_API_KEY --out data/real_traces.jsonl --port 8099 --ok` and run
   `intelli-rust run ... --base-url http://127.0.0.1:8099/v1`. The proxy sends the key from the environment as `Authorization:
   Bearer`; `--ok` marks the steps recorded in that proxy session as from successful runs (use one proxy session per run you
   checked, with `--run-id`), which `--only-ok` in step 2 needs. The trace file is created owner-only (0600). Only record tasks
   you are entitled to use as training data.
2. **Export with the privacy scrub**
   ```bash
   python3 training/export_runs.py data/synth_traces.jsonl data/real_traces.jsonl --only-ok \
       --deny-values-file my-private-values.txt --out data/sft.jsonl
   ```
   Examples containing vault placeholders or labels, or any listed private value, are dropped whole. Read a sample of
   `data/sft.jsonl` yourself before it leaves your machine.
3. **Check the plan with no GPU**: `python3 training/train_sft.py --config training/configs/sft_qwen2.5-1.5b.json --data data/sft.jsonl --dry-run`
4. **Rent a GPU** (any provider with a CUDA image; Ubuntu, Python 3.10+). Copy `training/` and `data/sft.jsonl` up (not the vault,
   not your config folder):
   ```bash
   pip install -r training/requirements.txt          # floors, not tested pins
   python3 training/train_sft.py --config training/configs/sft_qwen2.5-1.5b.json --data data/sft.jsonl
   ```
   Expect to adjust field names to the installed TRL version.
5. **Merge and quantise** (on the GPU box, or anywhere with llama.cpp built):
   ```bash
   git clone https://github.com/ggml-org/llama.cpp && cmake -S llama.cpp -B llama.cpp/build && cmake --build llama.cpp/build -t llama-quantize
   python3 training/merge_quantize.py --adapter out/ibos-browser-1.5b-lora --llama-cpp llama.cpp --out out/ibos-browser-1.5b-q4_k_m.gguf
   ```
6. **Evaluate against the base model on the same tasks** (needs `llama-server` and the release binary):
   ```bash
   llama-server -m out/ibos-browser-1.5b-q4_k_m.gguf --host 127.0.0.1 --port 8080 &
   python3 training/evaluate.py --endpoint http://127.0.0.1:8080/v1 --model-name ibos-browser-1.5b-q4_k_m \
       --gguf out/ibos-browser-1.5b-q4_k_m.gguf --runs 5 --out eval-tuned.json
   # repeat with the untuned qwen2.5-1.5b-instruct-q4_k_m.gguf --out eval-base.json
   ```
   Report success rate and tokens per task for both. The suite is four easy tasks on a local site; a pass is necessary, not
   sufficient. Add your own tasks before trusting it.
7. **Publish** the file somewhere with a stable https URL (a GitHub release asset or a Hugging Face repo), then pin it:
   ```bash
   python3 training/publish.py --id ibos-browser-1.5b-q4_k_m --gguf out/ibos-browser-1.5b-q4_k_m.gguf \
       --url https://<host>/ibos-browser-1.5b-q4_k_m.gguf --eval-report eval-tuned.json
   ```
   `publish.py` refuses a missing/non-GGUF file, a non-https URL, and a tuned model without an `endpoint` evaluation report that
   names this model id, carries the SHA-256 of this exact file, has at least one run of every benchmark task and a success rate above 0. It
   writes the SHA-256 and size into `crates/ibos-model/manifest.json`. Then update the "not published yet" assertions in
   `crates/ibos-model` (manifest test) and `crates/ibos-cli/tests/model.rs`, run `cargo test -p ibos-model -p ibos-cli`, and make
   the tuned model the manifest `default` only if `eval-tuned.json` beats `eval-base.json`.
8. **Ship the base file too**: to let people install the untuned default, run `publish.py --id qwen2.5-1.5b-instruct-q4_k_m --gguf
   <downloaded file>` once you have downloaded it from the upstream repository and checked it yourself.

## Known gaps
* No evaluation of any real model exists. The first run of steps 4 to 6 may show the base model is unusable, or that the tune does not
  help; that is a valid result and should be reported, not hidden.
* Training data from the oracle teaches the action format on four pages; it does not teach web navigation. Recorded runs of a strong
  model are the realistic source, and they cost API money and need review for private content.
* Constrained (grammar) decoding of the action JSON would likely help a small model more than tuning does; it is not wired up
  (`docs/LOCAL-LLM.md`, "Planned").
* llama.cpp command-line options and TRL's `SFTConfig` fields change between releases; the scripts were written from the
  documentation, not run against a pinned version.
