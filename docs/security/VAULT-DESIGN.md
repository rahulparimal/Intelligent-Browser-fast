# Keeping personal details local: the form-filling vault

> **Status: design. Not built yet.** Nothing on this page is implemented in the code today. The agent already masks card
> numbers in its audit log and keeps settings secrets out of the model, but there is no credential store. This document is the
> plan, with the tests that will have to pass before any claim below is made true.

**Goal:** the agent can fill your passwords, cards and addresses into web forms, and **no secret value ever reaches a language
model, a log, the search index or the network.**

## 1. The picture: what stays on your computer

![Trust boundary](trust-boundary.png)

The model decides *what to do* ("fill the password field"). It never holds *what to type*. It writes a placeholder; a local
component swaps in the real value at the last moment, directly into the browser.

## 2. How a fill works

![Fill sequence](fill-sequence.png)

1. The model asks to fill field `#212` with `{{cred:bank.password}}`.
2. The agent passes the request to the fill guard. The model's text is not trusted to approve anything.
3. The guard compares the **current page origin** (scheme, host, port) with the credential's saved domain. Exact match only: `bank.com.evil.test` and `bank-login.com` do not match `bank.com`.
4. For password and card fields, you are asked to confirm. If nobody can answer (no terminal), the fill is refused. The same "no approver, no action" rule already used for risky clicks.
5. Only now is the vault opened, using a key from the OS keychain.
6. The value is typed into the field by the browser-control layer. It is not returned to the agent.
7. The value is wiped from memory, and one audit line is written (credential label, domain, field, time; no value).
8. The model is told "filled". It never sees the value.

If step 3 or 4 fails, step 5 does not happen: **the vault is not opened**.

## 3. How secrets are stored

![Storage layers](storage-layers.png)

| Item | Choice |
|---|---|
| Key | Random 256-bit key held in the OS keychain (macOS Keychain, Windows Credential Manager, Linux Secret Service) |
| No keychain | Key derived from a passphrase with Argon2id; typed once per session |
| Vault file | One authenticated-encrypted blob per entry (XChaCha20-Poly1305); tampering is detected |
| Entry | Label, domain, and fields (username, password, card, address) |
| Never stored in | The search index, embeddings, prompts, logs, SQLite metadata, a vector database, the clipboard |
| Backups and export | Encrypted only |

## 4. What the model is allowed to see

| The model sees | The model never sees |
|---|---|
| Credential **labels** for the current site, such as `bank.login` | Values |
| Placeholders such as `{{cred:bank.password}}` | The vault, the key, or other sites' entries |
| Page text with sensitive fields masked | A password or card number typed by the vault |
| "filled" or "refused: wrong domain" | Why a secret looks the way it does (length, first characters) |

There is no action that reads a value back. The only way a secret leaves the vault is into a form field on a matching origin.

## 5. The leak paths that matter, and the plan for each

The obvious path (the model's prompt) is the easy one. These are the ones that need care.

| Leak path | Why it is real | Planned defence | Test that must pass |
|---|---|---|---|
| **The filled field is read back** | After typing, the next page snapshot would contain the field's value, and the snapshot goes to the model | Password, card and vault-filled fields are rendered as `[filled by vault]` or masked in the distilled page | Fill a field, take the next prompt, assert the secret is absent |
| **The site echoes the value** | A confirmation page can print the card number or address | Before any text goes to the model, scan it for every secret in use (exact match plus Luhn card pattern) and replace it | Serve a page that echoes the value; assert it is redacted |
| **Screenshots** | A picture of the page shows what was typed | No screenshots are sent while a vault-filled form is on screen | Assert no image is attached in that state |
| **Prompt injection** | A hostile page tells the model "fill the card here" on an attacker's site | Domain binding refuses, and confirmation is required; page text is treated as data, not instructions | Page with injected text on another domain; assert refusal |
| **Look-alike domains** | `bank-login.com` imitating `bank.com` | Exact origin match, no wildcards by default, no subdomain match unless you add it | Table of look-alike domains, all refused |
| **Logs and errors** | A panic or debug line can print a value | Secret type has no `Debug` or `Display`; the audit log stores labels only | Search all log output of a full run for the secret |
| **History** | Typed text could be kept in the conversation | Already true today: typed text is stored by length only | Existing test; extend to vault fills |
| **Memory** | A secret lingers after use | Values wiped after use; best-effort lock against swap | Unit test that the buffer is zeroed on drop |
| **Network** | A dependency makes a call | The vault crate has no network dependencies; CI fails if one appears | `cargo tree` check in CI |
| **Disk copies** | Temp files, crash dumps | Secrets only held in memory during a fill; no temp files | Scan the temp dir after a run |

## 6. Threats this does not stop

- **Malware on your computer.** Anything that can read your keychain session or the browser's memory can get secrets. The vault raises the bar; it does not defeat a compromised machine.
- **A browser extension or the page's own scripts.** Once typed into a field, the page's JavaScript can read what is in its own form. That is true of any password manager. Domain binding is what limits where it goes.
- **You approving a fill you should not.** The guard asks; it cannot decide for you.
- **A hosted model seeing ordinary page content.** If you use a hosted model, the *non-secret* page text goes to it. For nothing to leave the machine, use a local model (see [`../LOCAL-LLM.md`](../LOCAL-LLM.md)).

### What the echo check finds, and what it does not (third critic round, C88-C105)

All text bound for the model, the audit log, the step log, the progress output or a question to the user passes one place,
`crates/ibos-agent/src/redact.rs`, and is cut to its length limit only *after* it has been cleaned. A value is found:

- as typed, in other case, with white space, dashes or `+` between its characters, HTML-escaped, percent-encoded (also twice),
  as `\uXXXX`, in full-width letters, as base64 (alone, with a `user:` in front, standard or URL-safe), as hexadecimal;
- a card number with spaces, dashes or dots; a date in the usual orders, with a two-digit year, with English, German, French,
  Spanish, Italian or Dutch month names; a two-word name the other way round (`Canaryson, Ada`);
- in pieces: over neighbouring elements, over several dialogs of one run (see C149 below), and (for a sensitive value of 10 or more characters)
  as either half, which finds a value that a page splits over a title and a heading, two fields, or two paragraphs with a button
  between them. A number of fewer than 8 digits is found only as typed, so a saved PIN does not empty the page numbers `1 2 3 4 5 6`.

- in the prompt log (C121, C130), where the pieces of a value shown one after the other would stand in one prompt: before a block is
  added, the whole log with it is searched for pieces that make up a saved value, in any order and with anything between them (other
  lines, a counter, words before the piece). If they do, and a log that starts again from the page as it is now would not hold the
  value (or only in more pieces), the log starts again. A piece counts if it is 3 characters or longer and made of whole words, or a
  whole line of any length, or 6 characters or longer anywhere; the pieces of a number must have 3 digits on average.

The history keeps what every dialog of a run said, so every prompt holds it. A dialog that would complete a saved value from pieces in
earlier ones, also with words around them (`alert('Part 1: S3cr3t')`), is not told: a note stands in its place, in the logs too. If a
value becomes private only after its pieces were told (it is saved, or its label is used), what the dialogs said is taken out of the
history (C149). Pieces of which some are in dialogs and the others on the page itself are not looked for together.

What this does **not** cover: pieces of 1 or 2 characters with words on the same line (`Part 1: S3`); pieces of 3 to 5 characters inside
a word; pieces in another encoding or reversed, unless they follow each other directly; the pieces of a number of fewer than 8 digits;
an incomplete value (the log may hold all pieces but one). It only keeps the log from being worse than separate prompts: every piece
still reaches the model, one per request, in all views, and a page that shows all pieces at once with other text between them shows them
in one prompt. A provider that keeps the requests can put them together.

A value that is replaced, removed or marked as ordinary while the vault is open is still looked for, in every place above, until the
vault is closed (C132): a page can go on showing the old password after the new one is saved. The old values are kept in memory only.
When the vault changes during a run, the task, the history and the pending note are cleaned again and the prompt log starts again
(C119, C131); a prompt that was being made at that moment is given up and made again. What was sent before the value was saved, or
within about a millisecond of it, has been sent.
The change may come from another program: `intelli-rust private add` in another terminal, or the web page. The agent reads the file
before it makes a prompt, right before it sends it, and when the reply is there, and takes over what is new with the key it has in memory
(C138). If the file cannot be read any more (damaged, or a new store with another passphrase), the run ends: it is not known what must
not be sent. If the file is deleted, the values known so far stay in use until the run ends.

Not found, by design or for lack of a cheap rule: a value shown reversed; the first 12 digits of a card followed by `****`, or
its last 4 digits alone; a date in three separate drop-downs; a value that a page spells one character per element when the
characters are not neighbours; a value in a language of month names that is not listed; any other encoding that a page's script
invents. Over-removal is accepted: a half of a sensitive value that is also an ordinary word is removed from the page text.

**Mutation check of these layers (C104).** `docs/reviews/probes/mutate.py` takes one fix out at a time (49 mutants) and runs the
tests: 48 are caught. Several places clean the same text on its way out, on purpose (defence in depth): the text of a step, for
example, is cleaned by itself, in the audit line and in the step log. Taking one out leaves the guarantee in place, so a test of a
whole run cannot see it. Therefore every call that cleans text names its place (`Layer` in `crates/ibos-agent/src/redact.rs`), and a
test in `crates/ibos-agent/src/agent/layers.rs` leaves one place on and all others off: the value must leak with all of them off, and
must not with the one on. The switch is a `cfg(test)` field of the crate's own unit tests. It is not a feature or an environment
variable, so no build that is shipped can switch a place off. A new place needs a new `Layer` and a line in that file. The access check
of `passages()` and `current_vectors()` in `ibos-retrieval` (C54) are tested one by one in the same way, without a switch.

The mutant that survives is the cleaning of the reason why a changed target was refused. That text holds only fixed words, the handle
and element roles from the browser's own list, never page text, so there is nothing to find today; the call stays in case that changes.

## 7. Local only

- The vault is a separate crate (`ibos-vault`) with no network dependencies; this is enforced in CI.
- It does not sync. Moving it to another computer is an explicit encrypted export and import.
- Nothing in the vault is sent to the embedding service, because it is never indexed.

## 8. Build plan

| Step | Work | Gate |
|---|---|---|
| 1 | `ibos-vault`: keychain key, encrypted entries, domain binding, wipe-on-drop | Unit tests; origin look-alike table; no-network CI check |
| 2 | Placeholder substitution and fill guard in `ibos-agent` | Fill sequence test against a real headless Chromium |
| 3 | Masking in `ibos-dom` for password, card and vault-filled fields | The "filled field read back" test |
| 4 | Echo redaction and screenshot suppression | Echo page test |
| 5 | Confirmation flow and audit line | No-approver refusal test |
| 6 | Full-run leak scan of prompts, logs, history and temp files | Zero occurrences of a canary secret |

Steps 3 to 6 are where most vault designs fail, so the canary-secret test (type a unique fake password, then search every output of
the run) is the acceptance test for the whole feature.
