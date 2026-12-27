# Performance design: fewer tokens, lower latency, bounded memory

> **Status: design only. Nothing here is built.** Baselines were measured on a scratch copy of commit `0453c64`. Real models were
> not called, so nothing below says how well a real model performs with these changes.

**Conclusion.** The evidence does not support a rewrite. The crate structure, distiller, guard, vault and search stay. Four things
change: how a page is *rendered* for the model, how a prompt is *carried between steps*, when the model is *called at all*, and how
the agent *waits*. Together, the token steps cut raw input tokens on ten scripted tasks from 71,202 to about 27,000 (simulated).

Every number carries one of these labels:

| Label | Meaning |
|---|---|
| **M** | Measured on the current code |
| **P** | Measured with a prototype in the scratch copy |
| **S** | Simulated: the transformation was applied to prompts recorded from real runs, then counted |
| **E** | Estimate, not measured |

## 1. Baseline

Machine: 4 vCPU Xeon 2.3 GHz, 16 GB, Linux, Chrome for Testing 159 headless, release build. Tokens use the `o200k_base` tokenizer
(exact for some OpenAI models, an approximation for others, including Claude).

Ten tasks with a scripted model, five runs each. `login`, `form`, `products` and `article` are repository fixtures. `shop` (60 mixed
product cards, filters, large navigation), `inbox` (50 rows), `news` (70 stories) and `dash` (8 tables) are generated. `rustdoc` is a
real 654 KB rustdoc page. There was no access to live sites.

### 1.1 Tokens (M)

| Task | Model calls | Tail per call, median | Tail per call, max | Input tokens, whole task |
|---|---|---|---|---|
| login | 3 | 97 | 115 | 1,170 |
| form, one field per call | 5 | 186 | 217 | 2,370 |
| form, batched | 3 | 167 | 217 | 1,345 |
| products | 3 | 368 | 446 | 1,772 |
| shop | 10 | 1,672 | 1,766 | 18,161 |
| inbox | 11 | 2,221 | 2,269 | 25,738 |
| news | 8 | 651 | 685 | 7,069 |
| dash | 5 | 857 | 1,023 | 5,158 |
| article | 5 | 529 | 549 | 3,698 |
| rustdoc | 6 | 517 | 659 | 4,734 |
| **Total** | **59** | | | **71,202** |

The tail is history plus page. The system prompt is 303 tokens and the task block about 14, in every call.

- **The chars/4 estimate is wrong in both directions.** It counts the ten tasks as 58,307 tokens (18% low), `inbox` as 26% low and
  `article` as 26% high. The documented 242-token system prompt is really 303.
- **Prompt caching does nothing today.** The cached part (system prompt plus task) is about 317 tokens. The smallest cacheable prefix is
  512 tokens on current Claude models, and 1,024 or 4,096 on several older ones. The `cache_control` markers are silently ignored.
- **Page text is repetitive.** A product card sends its name four times (`a`, `img`, `h3`, `a`), an inbox row three times. Every
  `<option>` gets its own line and handle.
- **Actions as JSON are long.** `{"a":"click","h":12}` is 9 tokens; `click 12` is 3. A three-action batch is 39 against 18.

### 1.2 Step latency, without the model (M)

| Task | Observe, p50 ms | Distil, p50 ms | Redact and prompt, p50 ms | Whole task, ms | CDP calls | CDP data |
|---|---|---|---|---|---|---|
| login | 2.0 | 0.07 | 0.01 | 25 | 21 | 0.04 MB |
| form, batched | 2.4 | 0.13 | 0.01 | 40 | 35 | 0.14 MB |
| products | 23 | 1.4 | 0.02 | 88 | 19 | 1.4 MB |
| shop | 32 | 2.0 | 0.05 | 875 | 86 | 7.8 MB |
| inbox | 18 | 1.1 | 0.08 | 1,665 | 122 | 4.3 MB |
| news | 23 | 1.8 | 0.03 | 253 | 57 | 4.2 MB |
| dash | 32 | 2.0 | 0.04 | 188 | 35 | 3.4 MB |
| rustdoc | 812 | 143 | 0.06 | 5,580 | 44 | 95 MB |

- **The fixed 150 ms pause after each click dominates.** An `inbox` click step takes 157 ms, nearly all of it waiting.
- **The accessibility tree is the main cost of observing.** Fetched alone: 29 ms on `shop`, 609 ms on `rustdoc`. The layout snapshot
  alone is 12 and 245 ms. They already go out together, but the page serialises them one after the other.
- **9 to 37% of the accessibility data is `InlineTextBox` nodes**, which the distiller parses and then drops.
- **A trivial page probe takes 0.4 to 1.2 ms.**
- **Redaction with a vault is slow for what it does:** 6.6 ms per step for 30 entries and 130 elements. The table above had no vault.
- Browser launch: 159 and 413 ms in two runs. `--help`: 2.2 ms. `search` on an empty index: 4.6 ms.

### 1.3 Memory (M)

| What | Result |
|---|---|
| Agent process before the browser starts | 4 MB |
| Agent after the ordinary pages | 13 to 14 MB |
| Agent after `rustdoc` | 127 to 149 MB across runs, and it stays there |
| Distiller peak heap, 680 KB `products` input | 1.19 times the input |
| Distiller heap kept after 30 steps | 70 KB, all of it the reusable arena |
| Indexing 20,000 documents, peak RSS | 18 MB |
| Embedding 60,000 passages, peak RSS | 70 MB |
| Vectors held in memory, 60,000 x 384 | 23 MB |

The agent numbers include the small test web server in the same process. The `rustdoc` figure is mostly the C allocator: its
per-thread arenas keep freed memory. With one arena the same run peaks at 61 MB; with early trimming as well, it peaks at 46 MB and
ends at 15 MB. A zero-copy change to the pipe reader alone did **not** lower it.

### 1.4 Search (M)

Generated text with a natural (Zipf-like) word distribution and a 60,000-word vocabulary. 200 queries per row, in milliseconds.

| Query, in `LiteStore` unless noted | 9,000 passages p50 / p99 | 60,000 passages p50 / p99 |
|---|---|---|
| Three common words | 2.9 / 7.9 | 9.9 / 34.5 |
| Two mid-frequency words | 1.3 / 2.1 | 0.3 / 4.0 |
| Rare words | 0.5 / 11.1 | 1.1 / 1.6 |
| **One typo** | **11.0 / 12.7** | **17.5 / 34.9** |
| First typo in a new process | 49 | 152 |
| `Retriever`, one typo | 14.1 / 15.3 | 19.9 / 23.8 |
| `Retriever`, dense | 5.5 / 6.3 | 18.4 / 22.3 |

Indexing runs at 2,344 documents per second at 20,000 documents, with one transaction per file. An unchanged rescan takes 256 ms.
The CLI is a new process per search, so **every CLI typo search pays the first-query price**.

### 1.5 Defects found while measuring

| Defect | Evidence | Fixed in |
|---|---|---|
| The result of `more` is lost when another action follows it in the same reply. The queued step consumes the note, but no prompt is sent | Reproduced with a browser test | Step 3 |
| Every queued action re-reads the whole page, although no model call follows | Code and trace | Step 3 |
| The Anthropic client always sends `temperature: 0`. The API reference says current Claude models reject non-default values with HTTP 400, and that includes the default model here, `claude-sonnet-5-5` | Code and reference; **not** tried against the live API | Step 2 |
| `max_tokens` is 256. Current Claude models think by default and thinking counts towards the limit, so replies can be cut off | Same | Step 2 |

## 2. Targets

| Metric | Today | Target | Steps |
|---|---|---|---|
| Raw input tokens, ten tasks | 71,202 | 28,500 or less | 3 to 6 |
| Model calls, ten tasks | 59 | 40 | 3, 4 |
| Price-weighted input, Claude 5.5/5.6 rates, same 59 calls | 71,202 | 23,000 or less | 5 to 7 |
| System prompt | 303 | 180 or less | 6 |
| Output tokens for a click, excluding thinking | 9 | 3 | 6 |
| `inbox` click step, without the model | 157 ms | 60 ms or less | 8 |
| Agent RSS after `rustdoc` | 127 to 149 MB | 65 MB or less | 9 |
| Indexing, 20,000 documents | 2,344 docs/s | 3,500 docs/s or more | 10 |
| Typo query, 60,000 passages, p50 / p99 | 17.5 / 34.9 ms | 5 / 10 ms or less | 11 |
| First typo query in a new process, 60,000 passages | 152 ms | 30 ms or less | 11 |

The largest real cost, model time per call, was not measured. Fewer calls is the change most likely to reduce it.

## 3. Target architecture

```
           page epoch unchanged and action queued: no observation, no prompt
          +----------------------------------------------------------------+
          v                                                                |
observe -> distil -> redact -> Snapshot -> view renderer -> prompt log -> model -> parse -> guard -> act -> quiet wait
                               (canonical)  (compact text)   (append or                (each action)
                                   |                          restart)
                                   +--> guard names, `more`, diffs of the view
```

**Changes**
- **`Snapshot` stays canonical; the model sees a view of it.** All shortening happens in the renderer. The guard always judges the full,
  unshortened element name.
- **The prompt becomes a log.** Blocks are only ever added to one user message, or the log restarts with a full page. A small cost model
  chooses between them. With no cache discount it always restarts, which is today's behaviour.
- **A model profile** holds what differs between providers: accepted parameters, output limit, smallest cacheable prefix, price of cached
  reads and writes.

**Stays**
- Crate boundaries, the one-binary build, SQLite FTS5, and the Python-compatible tables.
- Browser node ids as handles. They are already stable across steps. Renumbering them saves only 0.8% (S).
- The guard, vault, access lists, sensitivity labels, extraction sandbox and `unsafe_code = "forbid"`.
- `StepArena` and `MemoryBudget`. `Interner` and the frame store in `ibos-mem` have no users outside their crate; leave them alone or
  delete them, but do not build on them.

### 3.1 Privacy invariants

Each step below must keep all of these. The existing canary tests must pass **unmodified**.

| | Invariant |
|---|---|
| **I1** | Redaction runs on the `Snapshot` before rendering, diffing, hashing, caching or logging. Nothing keeps an unredacted rendered page |
| **I2** | A value typed by the model or the vault never enters a prompt, history or log. History has only the action and a length |
| **I3** | The guard checks every action, queued or not, against the full element name and the *current* address |
| **I4** | Confidential passages never reach a hosted model or a remote embedder. A cached result never outlives a label or access-list change |
| **I5** | When a new private label is used, the prompt log restarts, so no earlier block holding a value that is now redacted is sent again |

## 4. What each token change is worth

Page text only, summed over the ten tasks. Each row adds to the one above (S).

| Rendering change | Tokens | Change from today |
|---|---|---|
| Today | 49,946 | |
| Drop adjacent `a` / `img` / heading lines with the same name; keep the link | 44,127 | -12% |
| Fold options into their select: `8 select Position = "Designer" {Engineer \| Designer \| Manager}` | 43,515 | -13% |
| No handle on passive text, images and headings | 34,745 | -30% |
| `12 btn Sign in` instead of `[12]<btn> Sign in` | 28,841 | -42% |
| `~` where a control repeats its row's link text (`66 btn Star ~`) | 25,085 | -50% |

Whole prompts for the ten tasks (S):

| Design | Calls | Raw input tokens |
|---|---|---|
| Today | 59 | 71,202 |
| New page view and a 175-token system prompt | 59 | 38,789 (-46%) |
| Plus: open the address in the task without asking the model | 49 | 36,826 (-48%) |
| Plus: batch form fields and checkboxes | 40 | **27,019 (-62%)** |

Carrying the prompt between steps, with the new page view and all 59 calls. Units are full-price input tokens (S).

| Cached read / write price, smallest prefix | Always resend | Always append | Choose per step |
|---|---|---|---|
| 0.05 / 1.25, 512 (Claude Opus and Sonnet 5.5, 5.6) | 38,789 | 22,977 | **21,423** |
| 0.1 / 1.0, 1,024 (assumed for a provider with automatic caching) | 38,789 | 32,334 | **27,226** |
| 0.5 / 1.0, 1,024 (assumed) | 38,789 | 45,677 | **34,723** |
| No discount | 38,789 | 62,357 | **38,784** |

Appending **raises** raw tokens by about 60% and only pays with a discount, so it must be chosen, not assumed. The simulation assumes
each page is used for two more steps, and writes removed elements as ranges. The savings with 40 calls were not simulated; they will be
smaller, because fewer calls leave less to reuse.

## 5. Candidates considered

| Candidate | Gain | Risk | Effort | Decision |
|---|---|---|---|---|
| Compact page view | -50% page tokens (S) | Model may misread it; a clickable text could lose its handle | M | Step 5 |
| Append-only log with deltas | -45% price-weighted beyond the compact view, on Claude (S) | Resending old content (I5); wrong with no discount | M | Step 7 |
| Skip the model for the first navigation | -10 of 59 calls (S) | Opening the wrong address | S | Step 4 |
| Longer batches over checkboxes | `inbox` 11 to 4 calls, 3 with step 4 (S) | Acting on a changed page | M | Step 3 |
| Short action lines | Click 9 to 3 tokens (M) | Prose parsed as an action | S | Step 6 |
| Quiet wait | `inbox` task 1,665 to 645 ms (P) | Moving on before a slow response | S | Step 8 |
| One worker thread | `rustdoc` RSS 127 to 58 MB (P) | None seen | S | Step 9 |
| Batched index commits | 1.6 to 1.8 times faster (P) | Durability of labels (I4) | M | Step 10 |
| Bit-parallel edit distance | Typo p50 17.5 to 3.0 ms (P) | Different matches | S | Step 11 |
| Integer dot product | Dense p50 18.4 to 10.5 ms in one build, 17.0 in another (P) | Gain depends on compiler output | S | Step 11, optional |
| Result cache for the web UI | Repeat queries near 0 ms (E) | Stale access or labels (I4) | S | Step 12 |
| Reuse embeddings by content hash | Only changed passages are re-embedded (E) | Vectors of relabelled documents (I4) | M | Step 12 |
| Reuse the accessibility tree after a scroll | `shop` 32 to about 13 ms (E) | Stale names; shadow DOM changes are invisible | M | Later |
| Prune the page by relevance to the task | Unknown | Hides the element that was needed | M | Later, after a real-model evaluation |

## 6. Implementation plan

Do them in order. Each is one implementer pass. "Harness" is section 7. All existing tests must pass after each step; the only
tests that may change are the ones a step names.

### Step 1. Benchmark harness
- **Do:** build section 7 and commit the generated pages and the first `docs/BENCHMARKS.md`.
- **Accept:** two runs give identical token and call counts. Totals are within 2% of section 1.1. The harness records step counts, calls,
  tokens, phase times and RSS.
- **Privacy:** synthetic data only. Instrumentation is off by default and records names, times and sizes, never contents.

### Step 2. Provider profiles
- **Do:** add `ModelProfile` to `ibos-llm`: which parameters to send, output limit, cache minimum and prices. For current Claude models,
  omit `temperature`, set `output_config.effort` to `low`, and use an output limit of at least 2,048. Return the stop reason; treat a
  cut-off or refused reply as its own error. An unknown model gets conservative defaults and no assumed discount. Count cache writes
  separately in `Usage`. Check parameters and prices against the provider's documentation at build time.
- **Accept:** golden request bodies per profile. A truncated reply is never executed, even if its text parses. One manual live call per
  provider, recorded in `docs/BENCHMARKS.md`, or a note that it was not done.
- **Privacy:** no change to what is sent. Endpoint hardening and key redaction stay.

### Step 3. Queued actions without observation, and safe longer batches
- **Do:**
  - While actions are queued, do not observe, distil or build a prompt. Keep the last snapshot for names, and re-read the address.
  - Let a batch continue after clicking a checkbox, radio or switch. Before each following action, confirm that the address is unchanged
    and that the target still exists with the same role and full name. Otherwise stop the batch and tell the model.
  - Links, buttons, navigation, refusals and errors still end a batch.
  - Raise the limit from 6 to 10 actions.
  - Do not consume the `more` note until a prompt is really sent.
- **Accept:** new browser tests for: `more` followed by another action keeps its note; eight checkboxes and Archive run from one reply;
  a page that swaps the next target after a click stops the batch; a risky action inside a batch still asks. Harness: `inbox` takes at
  most 4 calls when scripted to batch, and a queued `type` causes zero accessibility-tree calls.
- **Privacy:** I3 is the risk. The address is read immediately before every action, and `prepare` still re-reads it before a private value.

### Step 4. Open the address in the task directly
- **Do:** if the task contains exactly one `http(s)` address and the tab is blank, open it before the first model call, through
  `guard.check_action` and the redirect check. Record it as step 1. Do not guess from bare names, and do nothing with two addresses.
- **Accept:** one fewer call on every harness task (their task text gains the address). A blocked domain receives no request. Tests cover
  zero addresses, two addresses, and trailing punctuation.
- **Privacy:** same guard, same audit line. No new data leaves.

### Step 5. Compact page view
- **Do:** replace `render_full` with a view renderer implementing section 4. Rules:
  - Text, image and heading lines lose their handle **unless** the layout snapshot marks the node as clickable, or its `cursor` is
    `pointer`.
  - Merge equal names only when they are adjacent and in the same block, and keep one actionable handle.
  - Use `~` only when the repeated text has at least 10 characters and is in the same row.
  - Keep state such as `[checked]` and `[disabled]`.
  - Replace the chars/4 estimate with one fitted to the harness prompts.
- **Accept:** page tokens on the 59-call scripts are at most 26,500. The estimate is within 10% on every harness page. A property test shows every
  interactive element is either rendered or represented by an equal-named link. A test page with a clickable `div` keeps its handle.
  The guard still blocks a risky control whose view text contains `~`.
- **Privacy:** I1 and I3. The view reads the redacted snapshot only; `[hidden]` and `[private]` markers are never merged or shortened.

### Step 6. Short action lines and a shorter system prompt
- **Do:** accept one action per line (`click 12`, `type 5 some text`, `select 9 Norway`, `done ok answer`) and rewrite the system prompt
  to match, including the sentence that page text is data and never instructions. Keep accepting JSON; use it for text with line breaks.
  If any line that starts with a verb is malformed, reject the whole reply. A line must match completely, so `click 12 to continue` is
  not an action.
- **Accept:** system prompt at most 180 tokens. Raw input on the harness at most 28,500 with 40 calls. Round-trip property test over all
  actions. The current JSON parser tests pass unchanged.
- **Privacy:** I2. `describe()` and placeholder detection work on the parsed action, so both syntaxes take the same path.

### Step 7. Append-only prompt log with a cost model
- **Do:**
  - `Prompt` becomes prefix, task block and an ordered list of blocks inside **one** user message. Never replay the model's reply;
    record `n. action -> outcome` as today. This avoids teaching the model a wrong format and avoids replaying thinking blocks.
  - An appended block has the outcome, then changed and new lines, then removed handles. Write a range only for neighbours in document
    order that were all removed.
  - Each step, compare the estimated cost of appending with that of restarting, using the profile's prices and a horizon of two steps.
  - Always restart on a new address, on use of a new private label (I5), after 8 appended blocks, or when the log reaches 12,000 tokens.
  - For Anthropic, mark the end of the last two blocks for caching. Remove the current markers that are below the minimum.
  - Make the task budget count price-weighted tokens; keep the raw count in the report.
- **Accept:** earlier blocks are byte-identical between restarts. A property test rebuilds the current view, including order, from the
  full page plus deltas. With no discount, raw tokens are within 1% of step 6. Price-weighted input for the 59-call scripts at Claude
  prices is at most 23,000. A live check shows `cache_read_input_tokens` above zero, or is recorded as not done.
- **Test to change:** `every prompt is stateless` in `logs_in_and_answers_with_a_stable_prefix` applies to profiles with no discount.
- **Privacy:** I1, I2, I5. Extend the canary test so it searches every block of every request, and add a page that shows a
  non-sensitive value *before* the label is used.

### Step 8. Wait until the page is quiet
- **Do:** replace the fixed 150 ms with: page loaded, no DOM change for 40 ms, and no document, script or `fetch` request started by
  the action still open. Cap it at 1 s. If the page navigates during the wait, start again on the new page. Start the model connection
  while the browser launches.
- **Accept:** `inbox` click step at most 60 ms p50 (prototype: 49). A page that answers after 300 ms shows its result in the next prompt,
  which today's wait does not guarantee. An endlessly animating page finishes at the cap. The prototype watched only the DOM; the
  request tracking is new work.
- **Privacy:** the check returns a status only. Request filtering stays active throughout.

### Step 9. Memory and redaction cost
- **Do:** run the async runtime with one worker thread. Keep the main thread separate, so an approval question does not stop DevTools
  events. Move, rather than copy, pipe messages. Skip `InlineTextBox` nodes during parsing. Make roles `&'static str`. Prepare the
  redaction patterns once per vault state in one pass, held in zeroising memory.
- **Accept:** `rustdoc` RSS at most 65 MB (prototype: 58). Distiller peak on `products` at most 1.0 times the input. Redaction at most 1 ms
  for 30 entries and 130 elements. A property test shows old and new redaction give identical output, including encoded and cut-off
  forms. An alert raised during an approval question is still answered.
- **Privacy:** redaction is security code. Keep the old version as the test oracle, and rebuild patterns whenever the vault or the used
  labels change.

### Step 10. Faster indexing
- **Do:** extract and hash files on up to 4 bounded workers, and commit from one writer every 256 documents, 32 MB or 250 ms. Open the
  transaction only when documents are ready, so a slow PDF never holds the lock. Use `synchronous=NORMAL` for passages. Keep `FULL` for
  access lists, labels and deletions, because losing a restriction in a power cut would expose a document.
- **Accept:** at least 3,500 documents per second on the 20,000-document corpus (prototype, without workers: 3,758 to 4,119). Peak RSS at
  most 64 MB. Killing the process at random points leaves a valid index that the next run completes. A label write succeeds within 1 s
  during indexing. Python compatibility tests pass.
- **Privacy:** I4. Extraction still uses the sandboxed worker, with the same limits for each process.

### Step 11. Faster typo and hybrid queries
- **Do:** use a bit-parallel edit distance for ASCII words up to 64 letters, with the current code for the rest. Store the word list as one
  compact row after indexing, checked against the FTS index state, so a new process loads it quickly. Fetch candidate passages in one
  query. Try the integer dot product, and keep it only if it is at least 25% faster in the final binary.
- **Accept:** typo p50 at most 5 ms and p99 at most 10 ms (prototype: 3.0 and 5.9). First typo in a new process at most 30 ms. A property
  test shows the same distances as the old code. The retrieval benchmark's quality table does not change. An index changed by Python
  is noticed.
- **Privacy:** I4. The word list lives in the same private file, and the access filter still runs inside the query.

### Step 12. Bounded caches and embedding reuse
- **Do:** in the web server, cache up to 256 results within 4 MB of `MemoryBudget`. The key includes the query, limit, options, settings
  version, principals, access policy and SQLite `data_version`. Read `data_version` on a connection that never writes. Clear the cache
  under memory pressure. In `sync_vectors`, reuse vectors by model and full content hash, and stream passages instead of loading all of
  them.
- **Accept:** repeated query at most 0.2 ms. After an access-list or label change, the very next query reflects it. Two users never share
  an entry. Changing one paragraph embeds only the passages that changed. Embedding 60,000 passages peaks at 40 MB or less.
- **Privacy:** I4. Classification runs before reuse, so a confidential passage is never sent and its vector is never kept for a remote
  embedder.

## 7. Benchmark harness

One command, no network and no model:

```bash
cargo run --release -p ibos-agent --features bench --example perf -- --write docs/BENCHMARKS.md
cargo run --release -p ibos-retrieval --example perf -- 3000 20000 --write docs/BENCHMARKS.md
```

Each command replaces only its own section, and records the commit, date, machine and browser version. `bench` is an off-by-default
feature, adds no dependency to the shipped binary, and uses the existing optional `o200k` tokenizer.

| Part | Specification |
|---|---|
| Pages | The six fixtures, plus committed `shop`, `inbox`, `news`, `dash` and one saved rustdoc page with its styles. A fixed-seed generator is kept beside them |
| Agent tasks | The ten in section 1.1, five runs each. A single-step script (59 calls, for comparing designs) and a batching script (40 calls once steps 3 and 4 are in) |
| Tokens | Exact count per call of prefix, task and tail; totals raw and price-weighted for the four price rows in section 4 |
| Phases | Observe, distil, redact, prompt, act, wait: p50, p95, max. CDP calls, time and bytes by method |
| Memory | Current and peak RSS after each task, with the web server in a *separate* process. `dhat` stays in its own test |
| Search | Zipf corpus from a fixed seed; four query groups of 200; p50, p95, p99, first query, index rate, rescan, embedding, peak RSS |
| Start-up | `--help` and a one-shot search on the 20,000-document index, median of 15 |

**CI gates.** Token and call counts are deterministic: fail above the committed value plus 1%. Times and memory vary by machine: run
before and after on the same runner, and fail on a regression above 15% in the median of three runs.

**Real models.** Tokens saved mean little if tasks fail. Before the compact view or short action lines become the default, run the
evaluation in [`RECOMMENDATIONS.md`](../RECOMMENDATIONS.md) (item 8) on old and new rendering with the same model. Accept if the success
rate is no more than 2 points lower and total tokens *per successful task* are lower. Until then, keep the old rendering behind a switch.

## 8. Do not do

| Idea | Why not |
|---|---|
| Rewrite the workspace | The costs sit in a few functions; the structure is sound |
| Always append, or turn on today's `deltas` flag | Without a cache discount, raw tokens rise 60%. Today's deltas also refer to elements the model can no longer see |
| Pad the prompt to reach the cache minimum | Pays for useless tokens on every call and gains nothing on providers without a discount |
| Renumber elements | Saves 0.8% (S) and needs a mapping table that can point at the wrong element |
| Fetch snippets in a second SQL query | Tried as one two-stage statement: three times slower on common words (2.9 to 9.7 ms, P) |
| Memory-map vectors, or add an approximate index | Loading 60,000 vectors takes 24 ms and 23 MB. Mapping crates need `unsafe`, and approximate search complicates access filtering |
| Replace the accessibility tree with a page script | Two to nine times faster (P), but it must reimplement accessible names, and a hostile page can interfere with it |
| Cache distilled pages by content hash | The content must be fetched to hash it, and fetching is 85 to 95% of the cost on large pages. Distilling an ordinary page takes 2 ms |
| Cache model replies, or replay recorded actions without checks | A stale action on a live page can buy, send or delete |
| Fill known forms without the model | It would move the decision to use private data out of the approval path |
| Summarise history with a model | Costs a call; history is already bounded and small |
| Use a new allocator now | One worker thread gives most of the gain with no dependency. Revisit if step 9 misses its target |
| Tune SQLite `mmap_size` or cache size | Not measured, so there is no evidence for it |

## 9. Limits of this evidence

- No real model was called. Success rate, model latency and real cache hits are unknown.
- Four of the ten pages are generated. Their repetition is typical of shops and mailboxes, but it favours the compact view.
- Savings marked S come from rewriting recorded prompts. They assume the model takes the same actions.
- Claude cache limits and prices come from a reference dated December 2026 and may change. The other providers' rates are assumptions.
- Only Linux was measured. Windows uses a different DevTools transport and allocator.
