# Intelli Browser OS (Rust): user guide

`intelli-rust` is one small program that (1) searches your documents on your computer, (2) drives a real browser from plain
English, (3) keeps private data (passwords, cards, addresses) in an encrypted store the AI never reads, and (4) can use a small
AI model that runs on your own computer, so confidential work never leaves it.

> **What has been checked, and what has not** is listed in [the last section](#what-has-been-verified-and-what-has-not). Short
> version: everything below works with the scripted stand-in; **no hosted model was run**; **the small local model is not published yet**, so
> `model install` refuses until a maintainer pins its checksum ([MODEL-TRAINING.md](MODEL-TRAINING.md)).

## 1. Install
* **From source** (any OS with [Rust](https://rustup.rs)): `cargo build --release -p ibos-cli`, then copy
  `target/release/intelli-rust` somewhere on your `PATH`.
* **macOS / Linux installer**: `curl -LsSf https://raw.githubusercontent.com/rahulparimal/Intelligent-Browser-fast/main/scripts/install.sh | sh`
  (no release has been published yet, so this has nothing to download until the first tag; see the README).
* **Windows**: `scripts\install.ps1` (never run on Windows).
* You also need **Chrome, Chromium or Edge** for browsing. `intelli-rust doctor` tells you what is missing and how to fix it.
* For the **local model** you additionally need [llama.cpp](https://github.com/ggml-org/llama.cpp)'s `llama-server`
  (`brew install llama.cpp`, `winget install llama.cpp`, or a release download). It is a separate program on purpose: the model
  weights and the inference engine are **not** bundled into `intelli-rust`.

## 2. First run
```bash
intelli-rust doctor          # version, config folder, API key, browser, search index
intelli-rust model status    # which local model exists, whether this computer can run it
```
Everything is stored in one folder (`~/.config/intelli-browser-os`, or `%APPDATA%\intelli-browser-os` on Windows; set
`INTELLI_HOME` to move it). Nothing is sent anywhere until you run a command that uses a model.

Choose a model for browsing, one of:
* a hosted one: set `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`;
* a server on your computer: `--model ollama:<name>` or `--model compat:<name> --base-url http://127.0.0.1:8080/v1`;
* the built-in local model: `--model local` (after section 3).

## 3. The small local model: consent first
```bash
intelli-rust model status             # size, licence, memory needed, state
intelli-rust model install            # asks: "Download ... from huggingface.co? [y/N]"
intelli-rust model install --yes      # the same, answering for you (scripts)
intelli-rust model serve              # runs it on 127.0.0.1 only, until Ctrl-C
intelli-rust model remove             # deletes it and any partial download
```
What you agreed to when you say yes: one download of about 1.1 GB from the address shown, nothing else is sent. The file is
checked against a checksum that is built into the program; if it does not match, it is deleted and nothing is installed. An
interrupted download continues where it stopped when you run `install` again. With no consent, nothing is downloaded and no file
is created.

Memory: the default model needs about 4 GB plus room for the browser. An 8 GB laptop is enough; `model status` warns on less.
The server listens on `127.0.0.1` only, on a random port, and is started with the model file alone (no download options).

**Not yet available:** the shipped manifest holds a *placeholder* checksum, so `model install` says "no pinned checksum" and
stops. That is intended: a download that cannot be verified is refused.

## 4. Confidential tasks never leave your computer
```bash
intelli-rust run "open https://intranet.example/hr and read the leave balance" --confidential --headless
```
`--confidential` means: only a model on this computer may see the task. It uses the local model, or a server on `localhost`. It
refuses `--model anthropic|openai` and any remote `--base-url`, and if no local model is available it **stops** instead of
quietly using a hosted one. Without `--confidential` you choose the model as usual.

What the program can and cannot check for a server on `localhost` (`--model ollama` or `compat:<name>`):
* It checks the **address** (a real loopback address; no proxy is used; redirects are refused) and refuses Ollama model names that end
  in `-cloud` or `:cloud`, which Ollama runs on its own servers.
* It cannot see what the program on that port does with the request. A gateway or relay on `localhost` that passes requests on to a
  hosted service (LiteLLM, `training/record_proxy.py` with a hosted `--upstream`, Ollama configured with a cloud model, a port
  forwarded to another machine) gets the task. The program refuses a server whose answer to `GET /models` carries a gateway header
  (`Via`, `X-LiteLLM-*`, `Helicone-*`, `X-Portkey-*`, `X-Intelli-Relay`), but a relay that adds none is not found. **You** must
  make sure the program on that port keeps the task on this computer. Every such run prints a line saying so.
Documents follow the same idea: anything not labelled otherwise is confidential (see `intelli-rust label --help`; `index
--allow-hosted` is how you say a hosted model may see a folder).

## 5. Private data vault
Passwords, cards and addresses are stored encrypted. The AI only writes a name such as `{{private:work_email}}`; the program types
the real value into the page, and only on the sites you allowed.
```bash
intelli-rust private init                                   # choose a passphrase (there is no recovery)
intelli-rust private add work_email --site "*.example.com"  # asks for the value without showing it
intelli-rust private list                                   # names and sites, never values
intelli-rust run "sign in to https://app.example.com" --private
```
Passwords and cards ask for your approval before they are typed (`--confirm off` switches that off; avoid it).

## 6. Browsing
```bash
intelli-rust run "open example.com and read the heading" --headless
intelli-rust run "..." --allow-domain "*.example.com"       # stay on these sites
intelli-rust distill https://example.com                    # what the model would see, and how many tokens
```
Purchases, deletions and sends ask you first. Every action is written to an audit log in the config folder. Running as `root`
needs `--allow-no-sandbox` (or `INTELLI_NO_SANDBOX=1`); then pages run with your full rights, so use trusted sites only.

### Per-step OpenAI model routing (optional, hosted)
```bash
export OPENAI_API_KEY=...                       # your own key; nothing else is needed (no Anthropic key)
intelli-rust run "open example.com and read the heading" --model openai:auto --headless
intelli-rust run "plan and book ..." --model openai:auto --plan --headless   # planning route on every step
```
`--model openai:auto` (or `--route auto` with `--model openai`) picks a model and a reasoning effort **for each step**. The first
rule that matches wins:

| Rule | Model | Effort |
|---|---|---|
| 2 or more failed steps in a row (refused, denied, error, invalid reply) | `gpt-6.2-sol` | high |
| planning needed (`--plan`, or the first call of a task of 40+ words) | `gpt-6.2-sol` | medium |
| complex page (150+ elements in the distilled view; screenshots are not used, so vision is never the reason) | `gpt-6.1-terra` | medium |
| several steps (3+ steps in the task text, or 3+ action verbs in it, or the last reply held several actions, or the run has made 6+ model calls) | `gpt-6-luna` | high |
| anything else | `gpt-6-luna` | low |

Escalation has a cap and a way back: once on the escalated route a run stays there until **two good steps in a row**, and at most
**10 model calls per run** go there, however many steps keep failing (a warning says when the cap is reached, and the run goes on
with the other routes). A page counts as complex from 150 elements and stops being so below 120, so a page near the limit does not
swing between two models. After 8 steps in a row that only scroll or list hidden items on one address, the next prompt says so and
asks the model to act or finish, and the run moves to the escalated route once (at most twice per run). A reply that is not a JSON
action is asked for once more in the same step with a reminder; if that second reply is valid, the step does not count as a failure.

**The model names above were supplied by the user and are not verified.** No live OpenAI call was made while building this, so
whether those names exist, and whether they accept `reasoning_effort`, is untested. Replace any of them without rebuilding:
```bash
export INTELLI_ROUTE_DEFAULT="gpt-4o-mini"         # model, or model:effort (low|medium|high)
export INTELLI_ROUTE_ESCALATED="o3:high"            # also PLANNING, VISION, MULTISTEP
# or a file, ~/.../routing.json in the config folder (or the path in INTELLI_ROUTE_FILE):
#   {"escalated": "o3:high", "default": "gpt-4o-mini"}
```
Order: built-in defaults, then the file, then the variables. A mistake in either is an error at start, not a silent default. The
effort is sent only to model names that reason (`o1`, `o3`, `gpt-5` and later); if the server refuses `reasoning_effort` the request is
repeated once without it (for status 400 or 422 naming `reasoning_effort`/`reasoning.effort`), and it is not sent to that model again;
the audit log and summary then show no effort for it. Reasoning routes get room to think: the output limit is 2048 tokens at low
effort, 4096 at medium, 8192 at high, and a reply cut off at the limit is asked for once more with four times as much (up to 32768)
instead of ending the run; the tokens of the cut-off reply are counted. A misspelt effort after a `gpt-`/`o` name (`gpt-5:medum`),
a control character in a name, a `null` in the file and a misspelt `INTELLI_ROUTE_` variable are reported (the last as a warning).
If OpenAI says a model does not exist or is not available to the key (404, or 400/403 naming the model), the run goes on with the
default route's model for the rest of the run and a warning says so; if that one is unknown too, the run ends with the error.
Every request, also one that fails, has its `model_call` line in the audit log. `auto` after any provider but `openai` is just a model
name.

Limits: routing exists only for the hosted `openai` provider. `--confidential` with `openai:auto` is refused, as with any hosted
model. The audit log records the model, effort, rule and failure count of every request (no page text); the end-of-run summary lists
the routes used and the calls per model. When the model changes between steps, the prompt log starts again, because a provider's
prompt cache belongs to one model.

## 7. Document search
```bash
intelli-rust index ~/Documents          # txt, md, html, pdf, docx
intelli-rust search "annual leave days"
intelli-rust                            # opens the search page in your browser
intelli-rust admin                      # settings and admin page
```

## 8. Troubleshooting
| Symptom | Fix |
|---|---|
| `no pinned checksum` on `model install` | The model has not been published in this build ([MODEL-TRAINING.md](MODEL-TRAINING.md)). Use a hosted model or your own server meanwhile |
| `downloading the model needs your consent` | Re-run with `--yes` (or answer `y` in a terminal) |
| `checksum mismatch ... deleted` | The download was corrupted or tampered with; nothing was installed. Retry; if it repeats, do not use that mirror |
| `could not find llama-server` | Install llama.cpp, put `llama-server` on `PATH`, or set `IBOS_LLAMA_SERVER=/full/path` |
| `the model server did not become ready` | See `<config>/logs/llama-server.log`; usually too little memory or an old llama.cpp |
| `model local is not installed; run `intelli-rust model install`` (on `run --confidential`) | Install the model, or drop `--confidential` if a hosted model may see the task |
| `no Chrome, Chromium or Edge found` | Install one, or set `INTELLI_BROWSER` to its path |
| Chromium refuses to start as root | `--allow-no-sandbox` or `INTELLI_NO_SANDBOX=1` (trusted sites only) |
| `No LLM configured` | Set an API key, or pass `--model local|ollama:<m>|compat:<m> --base-url ...` |
| Anything else | `INTELLI_LOG=debug intelli-rust ...` writes details to the terminal |

## 9. Local test harness
To try the whole thing on a laptop in an isolated folder (your own config and documents are not touched):
```bash
scripts/local-harness.sh                    # builds, installs into ~/intelli-harness, runs the smoke tests
scripts/local-harness.sh --with-model       # also installs and serves the local model (once one is published)
```
```powershell
.\scripts\local-harness.ps1                 # Windows; add -WithModel for the model step
```
It reports `[pass]`, `[FAIL]` and `[skip]` for: version and `doctor`; `model status`; indexing and searching two sample files;
`model install` refused without consent (checked by the text of the refusal); a confidential run refused with a hosted model (text of the refusal, with a dummy API key set) and without a local one; (if a browser
is found) `distill` of a test page and the four benchmark tasks driven by the scripted stand-in model; (with `--with-model` and
`llama-server`) install, serve on loopback, health check. The stand-in is a script that knows the right answers: those tasks
passing shows the browser agent works, **not** that any language model can do them. Set `HARNESS_DIR` to use another folder.

## What has been verified, and what has not
**Verified in the build container (Linux, no GPU, no internet to Hugging Face)**
* Unit and integration tests: downloader against a fake HTTP server (consent, checksum mismatch, resume, atomic install, placeholder
  refusal), runner against a fake `llama-server` (loopback-only binding, random ports, early exit, timeout, cleanup), routing
  (confidential never reaches a hosted model), the `model` and `--confidential` commands, the training scripts' privacy scrub.
* `scripts/local-harness.sh` ran end to end: 10 passed, 0 failed, 2 skipped (the model install consent check and the model step, both because no model is published). Its confidentiality checks fail on a build with the two guards removed (checked), and it sets a dummy API key so a refusal cannot be "no key". `--with-model` with a published model was never run.

**Not verified**
* **Model routing was never run against OpenAI.** The routes, the `reasoning_effort` request and the retry without it were tested against a local fake server and a scripted model only.
* **No real model was downloaded, trained, run or evaluated.** The default entry's checksum is a placeholder; the browser-use
  fine-tune does not exist. Any statement about how well a small model browses would be invented, so none is made.
* A real `llama-server` was never started (only a stand-in with the same HTTP shape); flags may differ in some releases.
* `local-harness.ps1`, `install.ps1` and everything on Windows and macOS were never run. 8 GB-laptop behaviour (speed, swapping) was not measured.
* The one-line installers have no release to download yet.
