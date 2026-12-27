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

## Step 7 revisited

> **Status: design, with a working prototype outside this repository.** Baseline is commit `a2e6742`. Figures marked **P** come from the
> real harness (Chrome, 59-call single-step script, `o200k_base`) running the prototype. No real model was called.

**Conclusion.** The 23,000 target is reachable: the prototype measures **21,681** (P, five runs) against 25,502 for the committed code.
Providers without a discount still get stateless prompts. The gain comes from one idea: after a scroll, lines the model has already
read stay valid, so the log only has to add what is new.

### 7R.1 Where the tokens go

| Task | Stateless | Log today | Prototype | What was wasted |
|---|---|---|---|---|
| login, form_single, form_batch | 3,170 | 3,170 | 3,158 | Nothing to gain: the prompts stay below the 512-token cache minimum |
| products | 1,182 | 1,314 | 1,314 | One cache write that is read once |
| shop | 8,827 | 5,767 | 4,317 | A whole page sent again after a click; link handles that flip while scrolling |
| inbox | 13,766 | 4,471 | 3,083 | A forced restart after 8 blocks (about 1,300); `[focused]` moving between lines |
| news | 4,455 | 3,729 | 3,506 | Little: most of each delta is text not seen before |
| dash | 2,655 | 2,327 | 1,994 | Overlapping rows sent again; 18 stray drop-down options on every scrolled page |
| article | 2,750 | 2,655 | 2,320 | Overlapping paragraphs sent again: plain text has no handle to anchor on |
| rustdoc | 3,159 | 2,067 | 1,985 | Overlap |
| **Total** | **39,964** | **25,502** | **21,677** | |

Task figures are single runs and are rounded, so they can differ from the total by 1. Of the prototype's total, about 2,000 is the ten
first calls, made before any page is open.

**Two harness defects made the old figures compare different work.**
- The scripted model read the whole log, not the current page. In `shop` it clicked an "Add to cart" from an old block, which scrolled the
  page back to the top and caused a 713-token delta.
- `inbox` looked for `[checked]`, but the view writes `[checked, focused]`. It toggled one checkbox eight times, with and without the log.

With both fixed, and stray options removed, both modes perform the same actions: stateless 39,651, log 25,405 (P). These fixes alone do
not reach the target.

| Cumulative change | Weighted, Claude 5.5/5.6 (P) |
|---|---|
| Committed code | 25,502 |
| Harness fixes, no stray options | 25,405 |
| Cumulative page, `@+`, no `[focused]`, up to 24 blocks | 23,037 |
| Collapse markers kept, `@=` for lines changed in place | **21,677** |
| The same, but still at most 8 blocks | 22,995 |

| Other measurements (P) | Before | Prototype |
|---|---|---|
| 40-call batching script, weighted | 20,941 (older commit); stateless with the prototype's view 28,059 | 18,685 |
| 59 calls, raw tokens with the log on | 65,661 | 60,503 |
| 59 calls, no cache discount | 39,964 | 39,615 |

The same prompts priced for other models (S; the engine still made its choices with the 0.05 rate):

| Models | Read price, minimum prefix | Weighted |
|---|---|---|
| Fable 5.1, 5.2 | 0.025, 512 | 20,580 |
| Opus and Sonnet 5.5, 5.6 | 0.05, 512 | 21,677 |
| Opus 5, Fable 5, Haiku 5.5 | 0.1, 512 | 23,872 |
| Opus 4.8, Sonnet 5, Sonnet 4.6 | 0.1, 1,024 | 32,276 |
| Opus 4.7 | 0.1, 2,048 | 50,804, worse than stateless: the correct profile (7R.4) must make the engine restart |

### 7R.2 Design

**The log describes a cumulative page.** It holds every line shown since the last restart that is still in the document, in document
order. Scrolling adds lines; it does not remove any. An element that leaves the *document* is removed by a region, as today.

1. The engine keeps `known`: the handles of all elements shown in this log, including plain text and collapse markers. It never leaves
   the process.
2. The distiller takes `known` and also returns those elements when they are outside the viewport, marked `off`. They pass through
   the same redaction as all others.
3. The log's rows are the compact view over visible plus `off` elements. The stateless view and block 0 skip `off` elements.
4. The existing `diff` compares the old and new cumulative rows. Its proof obligation is unchanged: old rows plus delta equal new rows.

**Block format**

```
4. scroll down -> scrolled
page changed
@=                               lines that changed in place, found by their handle
45 a Cart (1)
@A..B                            as today: the lines between A and B are now these
@+                               lines added after the last line
646 a Vintage folding backpack 663
on screen: 545..815 (+287 more below)
```

`on screen` is written only when it changed. The first delta of a log explains the marks in one line; the system prompt does not change.

**Ideas examined and not chosen**

| Idea | Finding |
|---|---|
| Drop stale page copies from the log | Any removal changes the prefix, so everything after it is written again at 1.25. That is a restart, which the cost model already prices |
| Fixed-size state block for old steps | History lines cost about 10 tokens each. Block 0 already carries the bounded history after a restart |
| Different cache markers | Keep the last two blocks. The API looks back 20 positions per marker, so 24 blocks are safe when the previous end is always marked |
| Extend the system prompt to 512 tokens | 18,395 if tasks follow each other within the 5-minute cache life, but **24,033** for tasks run on their own (S). Not worth it for a desktop agent; do not use the warm figure to claim the target |

### 7R.3 Implementation plan

Do the steps in order, one commit each. Weighted figures are "prompts as sent", 0.05 / 1.25, 512, `--append`. All existing tests must
pass unmodified except those named here. In the prototype all `ibos-agent` tests, canaries included, passed unmodified.

**Step A. Make the harness compare equal work** (`examples/perf/script.rs`)
- `view()` rebuilds the current page from the last `page:` line plus the later blocks. A missing anchor is a panic, so the harness also
  checks the format.
- Match `[checked` instead of `[checked]`.
- *Accept:* the list of actions is identical with and without `--append` apart from handle numbers; add this as a harness check. `inbox`
  ticks eight different boxes. Regenerate the tables in `BENCHMARKS.md` and note that older figures used the defective script.

**Step B. Stray options and focus** (`distill.rs`, `observe.rs`)
- Mark options that belong to the browser's own drop-down. The compact view leaves them out when their drop-down is not in the view.
  ARIA list boxes and multiple selects keep theirs.
- Leave `focused` out of the compact view. Decide from a flag on `Elem`, not by editing text as the prototype does: a page can contain
  the word `[focused]`.
- *Accept:* stateless at most 39,700; `dash` stateless at most 2,420. Tests: a drop-down scrolled out of view leaves no option lines; an
  ARIA list box keeps its options; literal page text `[focused]` survives.

**Step C. Cumulative page** (`distill.rs`, `engine.rs`, `agent.rs`)
- Add `DistillOptions::known` and `Elem::off`. `max_elements` counts visible elements only. A collapse marker whose handle is known is
  kept when none of its items is on screen; without this, `dash` and `rustdoc` become *more* expensive than today.
- A restart resets `known` to the visible elements. The `page unchanged` test and `render_full` ignore `off` elements.
- `off` elements also refresh `shown`, so the guard judges the current name of an off-screen element, not the one first shown.
- *Accept:* at most 24,500 with the block limit still 8 (E: this exact combination was not measured). With no discount, prompts are byte-identical to stateless.

**Step D. Block format and limits** (`log.rs`, `engine.rs`)
- Add `@=`, `@+` and `on screen`. Raise `MAX_APPENDED_BLOCKS` to 24 and keep the 12,000-token limit.
- A page line that starts with `@` still forces a restart. Also quote plain text that starts with `on screen:` or `page changed`, in
  `imitates_the_view`.
- *Tests to change:* `the_log_restarts_on_a_new_address_a_new_private_label_and_after_eight_blocks` (now 24) and
  `a_ticked_checkbox_is_one_region_around_it` (now an `@=` line). No others.
- *Accept:* **at most 22,500** (prototype 21,681, so 4% is left for the extra checks); batching script at most 19,500; no single task
  above its stateless cost by more than 150. The property test covers `@=` and `@+` together with regions, over random pages with random
  viewports, additions, removals and moves.

**Step E. Privacy and safety tests**
- A value visible in block 0, scrolled off, and then made private: no later request contains it, including in `off` lines (I5).
- An off-screen field that gains a private value is redacted when it appears in `@=` (I1, I2).
- An off-screen button renamed from `Next` to `Buy now` is judged as `Buy now` (I3).
- An off-screen element removed from the document disappears from the log's rows, and clicking it returns an error, not another element.
- *Accept:* all pass, and the existing canary tests are unmodified. Distil plus redact p95 on `rustdoc` rises by at most 10%.

**Stop rule.** If step D measures above 23,000, compare block by block with the prototype before trying new formats. Keep `append_log` off
by default until the real-model evaluation in section 7 passes. Whether a model reads a cumulative page as well as a fresh one is unknown.

### 7R.4 Open findings

**C77, cache numbers per model: fix it.** The Claude figures were checked against Anthropic's prompt-caching page on 2026-12-27. The finding
is correct, except that Sonnet 4.6 uses 0.1 and 1,024. Writes cost 1.25 on all rows (5-minute life).

| Models | Minimum prefix | Read |
|---|---|---|
| Fable and Mythos 5.1, 5.2 | 512 | 0.025 |
| Opus 5.5, 5.6; Sonnet 5.5, 5.6 | 512 | 0.05 |
| Opus 5, Fable 5, Mythos 5, Haiku 5.5 | 512 | 0.1 |
| Opus 4.8, Sonnet 5, Sonnet 4.6 | 1,024 | 0.1 |
| Opus 4.7 | 2,048 | 0.1 |
| Opus 4.5, 4.6; Haiku 4.5 | 4,096 | 0.1 |

- Match the longest model name first, so that `claude-opus-5` does not also catch `claude-opus-5-6`. An unlisted Claude model gets
  4,096 and 0.1.
- Change the test that expects a 512-token minimum for `claude-opus-4-8`, and the Sonnet 4.6 case. Test every row.
- **OpenAI: numbers unverified.** Its documentation hosts are blocked here. Search summaries of its guide say 1,024 tokens for recent
  models, 1,024 to 2,048 for older ones, and prices that differ by model. Keep `CONSERVATIVE` until someone reads the price page.

**C60, distant click listeners: fix it with one handle per block.** If an ancestor other than `html` or `body` has a click listener, give a
handle to the first plain line of each block that has none. Blocks that already have a link or control do not change.
- *Cost, upper bound (P):* giving **every** such block a handle, listener or not, costs +4.2% stateless (39,509 to 41,185) and brings the
  log to 22,848, still under 23,000. Pages with no such listener pay nothing.
- *Limit:* listeners on `document`, `html` or `body` stay uncovered. A `click "text"` action is the fallback if real use shows a need.
- *Accept:* the critic's page (`<main>` with `closest('[data-id]')`) passes in the compact view, harness totals do not change, and the
  guard sees the text of the whole block.

**New, not fixed here:** `~` can replace a drop-down's options. `dash` shows `5 select Filter 0 ~`, so the model does not see the choices.
Never shorten a line with folded options. Expected cost is about 15 tokens per such line (E).
