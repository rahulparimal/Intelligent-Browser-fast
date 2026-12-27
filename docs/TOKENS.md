# How the browser agent keeps model tokens low

Every step costs the model's input tokens. This page lists what the agent does about it, with the numbers that were measured and
the ones that were not.

## What goes into one step's prompt

| Part | Size | Changes between steps? |
|---|---|---|
| System prompt (actions and rules) | about 250 tokens | No: identical every step, so a provider's prompt cache can serve it. The Anthropic client marks it for caching |
| The task, and (if used) the list of private labels | tens of tokens | No |
| Short history of earlier steps | bounded: the last steps in full, older ones one line each, then dropped | Grows, then stops growing |
| The page | 60 to 700 tokens on the sample pages | Yes |

## Measures, and what each is worth

| Measure | Measured effect |
|---|---|
| **Distil the page, never send HTML.** The accessibility tree plus layout becomes numbered, one-line elements | Sample pages: 18 KB to 678 KB of raw page data became **58 to 702 tokens** (login 58, form 123, products 246, table 163, article 702, menu 152; chars/4 estimate). Distilling takes 0.1 to 2.4 ms |
| **Collapse repeats.** A product grid or table shows its first six rows and a marker; the `more` action fetches the rest, filtered by text if wanted | Products page: **246 tokens collapsed, 2,475 tokens with every item listed (`distill --full`)**: 10 times less, and `more` fetches any rows wanted |
| **Count what is off screen instead of listing it** | "(+10 more below; scroll to see)" is one line |
| **Several actions in one reply.** A model may answer with an array of up to 6 actions (type, type, type, click). The agent still checks and logs each one, and stops the batch after a click, a refusal or an error | A 5-field form: **8 calls and 3,033 prompt tokens one at a time, 3 calls and 1,169 batched (61% fewer)**. Needs a model that actually returns valid batches: not measured with a real model |
| **Bounded history** | Prompt size stops growing with the number of steps |
| **Stable prefix for caching** | The prefix is byte-identical across steps (a test checks it). What a provider charges for cached input depends on the provider: not measured here |
| **Tidy addresses.** Tracking parameters (`utm_*`, `gclid`, `fbclid`, ...) and the `#fragment` are dropped, and the address is cut at 140 characters | Real addresses are often a few hundred characters; this shows only the part that identifies the page |
| **Private data by name.** The model writes `{{private:work_email}}` instead of being given values | Also a privacy measure: it never sees the values |
| **Do not repeat the model's work.** Typed text is stored in history only as a length | Keeps history short and keeps secrets out |

A bug that also wasted tokens was fixed: scrolled into the middle of a long collapsed list, the page looked empty and the model could
not ask for the rows in front of it. The marker is now shown if any hidden row is on screen (test: `scrolled_into_a_long_collapsed_list_the_model_still_gets_the_marker`).

## What was not measured

- **Real models.** All numbers above use a scripted stand-in for the model. Whether real models return valid batches, choose the
  right element, or need more steps than the scripts is untested. The earlier Rust-versus-Python comparison
  ([`bench/RESULTS.md`](../bench/RESULTS.md)) has the same limit.
- **Exact token counts.** Counts are characters divided by four. Build with `--features exact-tokens` for OpenAI's tokenizer.
- **Dollar cost.** It depends on the provider's prices and cache rules.

## Ideas not done

- Skip the `page:` line when the address and title did not change, and omit the `text` role label: small savings, but they change
  what real models see and cannot be validated here.
- Send only the changed part of a page (the engine can: `ContextConfig::deltas`). It is off because the prompt is rebuilt every
  step and a model cannot act on an element it saw in an earlier prompt.
