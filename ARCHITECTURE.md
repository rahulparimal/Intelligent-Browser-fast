# Architecture

## One step of the agent

```
observe  ->  distill  ->  build prompt  ->  model  ->  guard  ->  act
(CDP)       (ibos-dom)    (ibos-ctx)       (ibos-llm)  (ibos-agent)
```

1. **Observe** (`ibos-cdp`): fetch the accessibility tree and layout rectangles in parallel, plus URL, title and viewport. The raw
   JSON is kept as `Box<RawValue>` so it is parsed once, by borrowing.
2. **Distil** (`ibos-dom`): keep interactive elements, headings, images with names and visible text; merge adjacent text into one
   element; drop what is hidden or irrelevant; collapse repeated sibling structures (recognised by a structural hash, not by
   text); count offscreen content instead of listing it. Scratch data lives in a per-step arena (`ibos-mem::StepArena`) released
   in one operation.
3. **Build the prompt** (`ibos-ctx`): three tiers, least to most volatile: *prefix* (system prompt), *task block* (goal and
   facts ledger), *tail* (history window and the page). The prefix and task block are byte-identical on every step, so providers
   serve them from cache; provider renderers place cache breakpoints (`cache_control` for Anthropic).
4. **Model** (`ibos-llm`): one call, bounded by a timeout, retried on 429/5xx/network errors with exponential backoff.
5. **Guard** (`ibos-agent`): domain allow and block lists, approval for risky actions, card-number detection (Luhn), audit log.
   A redirect to a disallowed domain is caught after the page loads.
6. **Act** (`ibos-cdp`): click and type are addressed by the browser's backend node id.

## Cost-aware OpenAI model routing (proposed)

**Status:** Design only; the current CLI resolves one model for the run. The new flags and automatic switching below are proposed, not shipped.
The existing confidential route in `ibos-model` is a separate security boundary and must not be replaced by this router.

### Command-line contract

Preserve the exact existing fixed-model invocation; it remains a regression baseline and never silently switches models:

```sh
~/intelli-harness/bin/intelli-rust run "open example.com and read the heading" --model openai:gpt-4o-mini
```

Proposed opt-in syntax, retaining the existing provider selection semantics when no new option is used:

```sh
~/intelli-harness/bin/intelli-rust run "open example.com and read the heading" --model openai:auto
~/intelli-harness/bin/intelli-rust run "open example.com and read the heading" --model openai:auto --routing economy
~/intelli-harness/bin/intelli-rust run "open example.com and read the heading" --model openai:auto --routing balanced --max-cost-usd 0.05
```

- `openai:auto` selects intelligent routing (default preset `auto`); economy permits Luna only; balanced permits Luna and Terra; auto permits all three tiers.
- Explicit model names remain pinned. Reject incompatible combinations (e.g. a routing preset with a pinned model, hosted routing with `--confidential`, or an arbitrary compatible endpoint for OpenAI-specific automatic routing).
- Keep existing `--budget`, `--max-steps`, domain guards, approval and vault behavior. Do not change the default provider resolution until real-model evaluation supports it.
- `--max-cost-usd` is an optional run-level estimated spend ceiling. Reserve worst-case estimated cost of each attempt before issuing it; include retries and image/long-context rates. If usage or price cannot be bounded, stop rather than promise a hard cap. Provider billing remains authoritative.

### Model catalog and policy

| Tier | Model ID | Input / cached input / output (USD per 1M tokens, standard short context) | Use |
|---|---|---|---|
| Economy | `gpt-6-luna` | 0.10 / 0.01 / 0.50 | DOM/AX navigation, reading, safe form steps and routine extraction |
| Visual / recovery | `gpt-6.1-terra` | 1.00 / 0.05 / 5.00 | Ambiguous elements, tool recovery, screenshot-assisted grounding |
| Advanced | `gpt-6.2-sol` | 2.00 / 0.10 / 10.00 | Long-horizon planning, repeated verified failures, complex cross-page tasks |

Pricing reference: [OpenAI API pricing](https://developers.openai.com/api/docs/pricing). Model capabilities and effort options: [Luna](https://developers.openai.com/api/docs/models/gpt-6-luna), [Terra](https://developers.openai.com/api/docs/models/gpt-6.1-terra), [Sol](https://developers.openai.com/api/docs/models/gpt-6.2-sol). Rates are dated 2026-12-27, configurable rather than hard-coded into agent policy; check availability for the API project. In particular Sol rejects reasoning effort `none`. Do not assume the same cache or long-context prices across models.

External evidence: [Browser Use Bench v2.1](https://browser-use.com/benchmarks/agents) reports 68.9/100 for Luna high, 79.0/100 for Terra high and 81.3/100 for Sol **6.1** high. These are weighted scores using a different harness, not Intelli success rates and not a measured score for Sol 6.2. Select 6.2 as the proposed current premium tier, subject to A/B testing against 6.1. A 75% Luna / 20% Terra / 5% Sol workload mix is an initial cost-planning target, never a forced quota.

### Per-step routing within the existing Rust loop

```text
CLI -> provider resolution -> task confidentiality gate (local-only when confidential)
                                     |
                                observe (ibos-cdp)
                                     |
                      distill full AX/DOM (ibos-dom)
                                     |
               redact / build bounded prompt (ibos-agent, ibos-ctx)
                                     |
               route allowed hosted step (cost policy + current state)
                      |              |              |
                     Luna          Terra           Sol
                      +--------------+--------------+
                                     |
                   gateway / chosen adapter (ibos-llm)
                                     |
             parse existing Action JSON -> guard -> execute via CDP
                                     |
                  observe outcome -> verification / budget / next step
```

1. Start routine steps on Luna low effort (medium/high for more complex DOM work). Use deterministic features from the agent state, not a paid classifier: available handles, invalid action count, unchanged state, missing target, number of outstanding facts/subgoals, and previous action outcome.
2. After repeated invalid replies or lack of verified progress, refresh the page observation, preserve its current handles and retry with Terra medium. If visual evidence is needed and policy permits it, take a bounded screenshot using CDP; move to Terra with that image. Escalate to Sol medium/high only when verification still fails or a long-horizon plan demonstrably needs it.
3. Initial thresholds: two consecutive recoverable failures at a tier before escalating; hard max one upward transition per tier, no repeated purchases/submissions, and no escalation on guard denial, refusal, failed secret/redaction policy, auth errors or rate limits. Use existing bounded transport retry mechanism for transient provider failures; never rerun a potentially successful side effect after an ambiguous response.
4. De-escalate to Luna for subsequent routine steps once progress is verified, with short hysteresis to avoid oscillation. A task consists of several routed steps; record the selected model per call.
5. Keep full distilled page in each request; do not enable delta-only prompts for this stateless architecture. All models use the current compact Action JSON contract, stable browser handles, and same guard. A model cannot change policy or bypass confirmation.
6. Before completion, verify the task-specific outcome from observations rather than solely accepting a self-reported completion. For the example command, read the live heading from the current AX/DOM tree and require it matches the reported heading. No screenshot or expensive model is needed for that smoke test if the heading is accessible.

### Crate changes for implementation

| Existing component | Proposed responsibility |
|---|---|
| `crates/ibos-cli/src/browse.rs` and `provider.rs` | Parse and validate opt-in routing flags, provide a policy and configured model catalog, keep explicit model override and existing provider defaults. |
| `ibos-model` | Preserve existing task sensitivity router: confidential tasks hold only local clients. Add a distinct cost policy for permitted hosted tasks, or a separate module with a clearly different name. |
| `ibos-agent/src/agent.rs` | Select tier from current verified step state; build prompt with chosen model profile, track streaks, validate completion, reserve budget, and log model transitions. Keep browser and guard ownership here. |
| `ibos-llm/src/lib.rs`, `openai.rs`, `profile.rs` | The existing OpenAiCompat uses /chat/completions and legacy parameter detection. Add a dedicated OpenAI Responses adapter for GPT-6 routing; keep Chat Completions for existing compatible/local clients and pinned legacy models. Add model-specific effort, output limits and pricing metadata. |
| `ibos-ctx` | Preserve per-step full-page prompt, stable prefix, token caps, measured cache accounting and context compaction. Recalculate limits for each selected model; do not assume cache hits across model switches. |
| `ibos-cdp` and `ibos-dom` | Use AX/DOM first, screenshots only on demand; bound image memory and strip private regions or suppress cloud image entirely when uncertain. |
| audit and usage reporting | Aggregate per-model calls, input/cached/output/reasoning tokens, retries, latency, costs, route reason and verified outcome. Do not log raw page/private data or credentials. |

Use OpenAI `POST /v1/responses` with text/image input, `reasoning: {effort: ...}` and bounded `max_output_tokens`, no incompatible sampling parameters. Adapt the output back to the existing text Action + Usage contract. Treat incomplete/refused replies as non-executable; carry usage even for failed/incomplete billable calls. Keep native browser control in CDP, not an extra paid web-search/computer tool. Validate request/response formats against [OpenAI reasoning guide](https://developers.openai.com/api/docs/guides/reasoning).

### Privacy, reliability and acceptance gates

- The confidentiality gate runs first; no cloud classifier, screenshot, escalation, telemetry payload or fallback for a confidential task. A vault-enabled task must redact before every hosted call; suppress images when the redaction cannot be guaranteed. Treat page instructions as untrusted data.
- Preserve domain allow/block rules and existing user approval for purchases, deletion, sending and private values. Cost routing is not an authorization mechanism. A refusal/guard denial must not be treated as evidence to try a stronger model to bypass it.
- Unit tests: pinned model never switches; each preset has a restricted candidate set; deterministic escalation/de-escalation; confidentiality cannot reach hosted clients; cost guard accounts for retries; refusals, malformed/truncated JSON and unsafe actions never execute; per-model cache/cost totals correct.
- Fake HTTP tests: Responses request parameters for all three tiers; image/no-image inputs; output parsing and usage, incomplete/refusal handling, 429/5xx backoff; existing Chat Completions fixtures still pass.
- Real Chromium integration: the example heading command under pinned 4o-mini and routed modes; form task, repeated-list expansion, visual fallback and ambiguous completion. Verify against actual page state and run privacy/guard regression tests.
- Benchmark with the same browser, tasks, step budget and deterministic outcome checks over multiple trials: pinned 4o-mini versus Luna, Terra, Sol and auto. Track success, p50/p95 latency, calls, token/cached/reasoning usage, cost per verified success and guard violations. Do not claim the previous scripted-model benchmark establishes real-model success.
- Rollout: ship behind opt-in flag, collect comparison metrics, tune routing thresholds, then consider making automatic routing the OpenAI default separately.

## Memory

- Every large buffer is charged to a `MemoryBudget` (soft and hard limit, RAII reservations, never over the hard limit).
- Screenshots are kept **encoded** in a bounded ring and de-duplicated by a 64-bit perceptual hash.
- Channels and queues are bounded; a silent browser connection becomes a timeout error, not a hang.
- The browser runs in its own process group (a job object on Windows) and the whole tree is killed on drop. A test scans for
  leftover processes.
- No `unsafe` in any crate of this workspace (`unsafe_code = "forbid"`). Dependencies contain some.

## Tokens

The static prompt is 242 tokens. The page is distilled to 51 to 694 tokens on the six test pages (Python agent: 167 to 3,699).
History is a facts ledger plus the last few steps as one line each; older steps shrink to summaries; large results arrive as a
one-off note. A per-task token budget degrades the prompt in a fixed order (drop screenshots, compact history, summary only) and
then stops with an explanation.

## Compatibility with the Python implementation

Same config directory, same SQLite schema and content hashes, same settings file and signature format, same HTML for the home and
admin pages. `tests/python_compat.rs` proves an index written by either side is read by the other without re-indexing, and the
server test compares the HTML files byte for byte with the Python copies.

## Decisions that changed during the build

| initial idea | what the tests showed | now |
|---|---|---|
| send only page *changes* each step | a stateless prompt cannot act on elements it saw earlier | full distilled page each step, plus an "unchanged" hint; deltas only for conversation-style callers |
| a `more` action listing the next items | only 25 elements (about 8 products), always the same ones | `more` with `q` (filter), `skip` and `n` |
| drop `LabelText` nodes to avoid duplicate text | Chrome nests the input *inside* the label, so inputs vanished | descend into labels, suppress only their text |
| handles ordered by node id | document order was lost | an order-preserving `Page` |
| `wait_ready` bounded per poll | an endless script hung the wait for 30 s | one deadline around the whole wait |
| calls after a closed socket waited for the timeout | a request registered after the reader exited was never answered | a closed flag checked after registering |
