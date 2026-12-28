use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use ibos_cdp::{CdpError, NodeIdentity, Page, RawObservation, Sameness};
use ibos_ctx::history::StepRecord;

use ibos_ctx::history::one_line;
use ibos_ctx::usage::{Usage, UsageLedger};
use ibos_ctx::{ContextConfig, ContextEngine, FittedTokenizer, StepInputs, Tokenizer};
use ibos_dom::{DistillOptions, Distilled, distill};
use ibos_llm::{ChatRequest, Llm};
use ibos_mem::StepArena;
use serde_json::json;

use crate::action::{Action, Dir, parse_actions};
use crate::guard::{Guard, GuardConfig, Verdict};
use crate::prompt::{SYSTEM_PROMPT, SYSTEM_PROMPT_SHORT};
use crate::redact::{DIALOG_NOTE, Layer, Redaction, redact_pieces, without_dialogs};

/// What a `more` action asks for.
#[derive(Debug, Clone, Copy)]
struct Expansion<'a> {
    marker: u32,
    query: Option<&'a str>,
    skip: usize,
    limit: usize,
    context: usize,
}

/// How many hidden items one `more` action lists by default, and at most.
const MORE_DEFAULT: usize = 25;
const MORE_MAX: usize = 200;

/// How many of the elements shown have their identity taken beside the model's reply. An action on any other element is refused
/// once, and the element is then the first whose identity is taken.
const MAX_BASELINE: usize = 200;

/// A target that was checked longer ago than this is checked again right before the action.
const RECHECK_AFTER: Duration = Duration::from_millis(20);

/// The words (2 letters or more, lower case) and the numbers of a text of the page view, without its state (`[checked]`), the value
/// of a field, a marker of a withheld value and a last word that was cut.
fn words_of(text: &str) -> BTreeSet<String> {
    let text = &text[..text.find(" = \"").unwrap_or(text.len())];
    let mut plain = String::new();
    let mut depth = 0u32;
    for c in text.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            c if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let cut = plain.trim_end().ends_with("...");
    let mut words: Vec<String> = Vec::new();
    let mut kind = 0;
    for c in plain.to_lowercase().chars() {
        let k = if c.is_ascii_digit() { 1 } else { u8::from(c.is_alphabetic()) * 2 };
        match words.last_mut() {
            Some(w) if k != 0 && k == kind => w.push(c),
            _ if k != 0 => words.push(c.to_string()),
            _ => {}
        }
        kind = k;
    }
    if cut {
        words.pop();
    }
    words.into_iter().filter(|w| w.chars().nth(1).is_some() || w.bytes().all(|b| b.is_ascii_digit())).collect()
}

/// Whether `action` may only run on an element of which it was recorded what it was when it was shown. Not for typing into a heading or
/// a line of text (`shown` is `role text`): those never become a field, and the error of the attempt says so. A handle that was never
/// shown and is on no page is refused by the guard.
fn needs_record(action: &Action, shown: Option<&str>) -> bool {
    let passive = |s: &str| {
        let role = s.split(' ').next().unwrap_or("");
        role == "text" || (role.len() == 2 && role.starts_with('h'))
    };
    shown.is_some_and(|s| matches!(action, Action::Click { .. }) || !passive(s))
}

/// Every word of a text of the page view, to the letter: letters, digits and symbols are words of their own. Without its state
/// (`[checked]`) and the value of a field, like [`words_of`].
fn exact_words(text: &str, into: &mut HashSet<String>) {
    let text = &text[..text.find(" = \"").unwrap_or(text.len())];
    let mut word = String::new();
    let mut kind = 0;
    for c in text.chars().chain([' ']) {
        let k = if c.is_whitespace() {
            0
        } else if c.is_numeric() {
            1
        } else if c.is_alphabetic() {
            2
        } else {
            3
        };
        if k != kind && !word.is_empty() {
            into.insert(std::mem::take(&mut word));
        }
        kind = k;
        if k != 0 {
            word.push(c);
        }
    }
}

/// What the prompt said about the elements the model may act on: enough to tell whether an identity that was taken a little later
/// still describes the same thing.
#[derive(Default)]
struct Shown {
    /// The count of changes of the document when it was read (see [`RawObservation::changes`]).
    changes: i64,
    /// The words of each element, and those of the row (the block) it was shown in.
    own: HashMap<u32, BTreeSet<String>>,
    rows: HashMap<u32, BTreeSet<String>>,
    /// The block of each element, and every word of each block, to the letter.
    block: HashMap<u32, u32>,
    exact: HashMap<u32, HashSet<String>>,
}

/// Whether a record of an element describes what the prompt showed of it.
enum Agreement {
    Yes,
    /// All but the numbers at these places of it (see [`Page::proves_live`]): a clock moved in between, or another row stands there.
    Numbers(Vec<usize>),
    No,
}

impl Shown {
    /// Does `id` describe what was shown under `h`? Yes if the document has not changed in between. Else every word that was shown for
    /// the element must be in its name and every word of its row (numbers aside) around it. If it is one of a list, its row must also
    /// have no word, letter, number or symbol that was not shown; if it stands alone, no number that the page view does not have.
    fn agrees(&self, h: u32, id: &NodeIdentity) -> Agreement {
        if id.changes >= 0 && id.changes == self.changes {
            return Agreement::Yes;
        }
        let name = words_of(&id.name);
        if self.own.get(&h).is_some_and(|own| !own.is_subset(&name)) {
            return Agreement::No;
        }
        let row_kept = self.rows.get(&h).is_none_or(|row| {
            row.iter()
                .filter(|w| !w.bytes().all(|b| b.is_ascii_digit()))
                .all(|w| name.contains(w) || id.text.contains(w) || id.values.contains(w))
        });
        if !row_kept {
            return Agreement::No;
        }
        let shown = self.block.get(&h).and_then(|b| self.exact.get(b));
        if id.listed && shown.is_none() {
            return Agreement::No;
        }
        let mut numbers = Vec::new();
        for (i, w) in id.row.iter().enumerate() {
            if w.starts_with([ibos_cdp::FIELD, ibos_cdp::TYPED, ibos_cdp::ADDRESS]) {
                continue;
            }
            let mut parts = HashSet::new();
            exact_words(w.trim_start_matches(ibos_cdp::LIVE), &mut parts);
            let number = |p: &String| p.chars().all(char::is_numeric);
            if id.listed {
                parts.retain(|p| shown.is_none_or(|s| !s.contains(p)));
                if parts.iter().any(|p| !number(p)) {
                    return Agreement::No;
                }
            } else {
                parts.retain(|p| number(p) && !self.exact.values().any(|s| s.contains(p)));
            }
            if !parts.is_empty() {
                numbers.push(id.place_in_row(i));
            }
        }
        if numbers.is_empty() { Agreement::Yes } else { Agreement::Numbers(numbers) }
    }
}

/// Why an action does not run on its target.
struct Refusal {
    why: String,
    /// Only numbers changed, or something was added: if the action is asked for again, a number that is seen to live, or what is added
    /// now, does not stop it for good.
    drift: bool,
}

/// What the elements the model may act on were when the page was shown.
#[derive(Default)]
struct Baseline {
    was: HashMap<u32, NodeIdentity>,
    /// Places of a record whose numbers are not what was shown (see [`Agreement::Numbers`]).
    doubt: HashMap<u32, Vec<usize>>,
    /// The targets of queued actions of which it was seen, before the first action of the reply ran, that they were still what they had
    /// been: what is new around them since then is our own doing.
    still: HashSet<u32>,
}

/// How the target of an action was found.
struct Target {
    /// The name it has now, if that differs from the one that was seen (the guard must judge it).
    name: Option<String>,
    now: Option<NodeIdentity>,
}

#[derive(Clone)]
pub struct AgentConfig {
    pub model: String,
    pub max_steps: u32,
    /// Token budget for the whole task (prompt + completion across all calls).
    pub token_budget: u64,
    pub max_output_tokens: u32,
    pub distill: DistillOptions,
    /// After an action, wait until the page has been quiet this long (loaded, no change to the DOM, no document, script or fetch
    /// request open), but at most `settle_cap`.
    pub settle: Duration,
    pub settle_cap: Duration,
    /// How long an action that seems to have done nothing (no DOM change, no request, no dialog) is waited for before the result
    /// is believed: a timer or a debounced handler shows its result 60 to 150 ms later.
    pub settle_grace: Duration,
    /// The same after typing, where suggestions are usually debounced (150 to 300 ms).
    pub type_grace: Duration,
    /// Stop after this many replies in a row that are not valid actions.
    pub max_invalid_replies: u32,
    pub guard: GuardConfig,
    pub tokenizer: Option<Arc<dyn Tokenizer>>,
    /// Show the model the compact page view (see `ibos_ctx::observe::render_compact`). Off by default until the view has been
    /// compared with the old one on a real model; `IBOS_COMPACT_VIEW=1` turns it on for the command-line tools.
    pub compact_view: bool,
    /// Keep the prompt as an append-only log when the provider's cache (see `cache`) makes that cheaper. Needs `compact_view`.
    /// Off by default; `IBOS_APPEND_LOG=1` turns it on for the command-line tools.
    pub append_log: bool,
    /// What cached prompt text costs at the provider. The default assumes no discount, so the log restarts at every step.
    pub cache: ibos_ctx::CacheTerms,
    /// Per-step model routing. `None`: every step uses `model`. Only meaningful for a hosted provider that takes `reasoning_effort`;
    /// the command-line tool sets it only for `--model openai:auto`.
    pub routing: Option<crate::AgentRouting>,
    /// After this many steps in a row that only scroll or list hidden items on the same address, the next prompt says so and asks
    /// the model to act or finish; with routing the run also moves to the escalated route once. At most twice a run. 0: never.
    pub no_progress_after: u32,
    /// Called after every step (for progress output).
    pub on_step: Option<StepCallback>,
}

/// A progress callback.
pub type StepCallback = Arc<dyn Fn(&StepLog) + Send + Sync>;

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("model", &self.model)
            .field("max_steps", &self.max_steps)
            .field("token_budget", &self.token_budget)
            .finish_non_exhaustive()
    }
}

impl AgentConfig {
    /// Take the cache terms from the provider profile of the model.
    #[must_use]
    pub fn with_profile(mut self, profile: &ibos_llm::ModelProfile) -> Self {
        self.cache = ibos_ctx::CacheTerms {
            min_prefix: profile.cache_min_prefix,
            read: profile.cache_read,
            write: profile.cache_write,
        };
        self
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_steps: 30,
            token_budget: 200_000,
            max_output_tokens: 2048,
            distill: DistillOptions::default(),
            settle: Duration::from_millis(40),
            settle_cap: Duration::from_secs(1),
            settle_grace: Duration::from_millis(150),
            type_grace: Duration::from_millis(300),
            max_invalid_replies: 3,
            guard: GuardConfig::default(),
            tokenizer: None,
            compact_view: false,
            append_log: false,
            cache: ibos_ctx::CacheTerms::NONE,
            routing: None,
            no_progress_after: 8,
            on_step: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Done,
    MaxSteps,
    Budget,
    TooManyInvalidReplies,
    ModelError(String),
    BrowserError(String),
    /// The store of private values changed during the run and cannot be read any more: what must be hidden is not known.
    PrivateData(String),
}

/// Time spent in each part of a step, in microseconds. Durations only: nothing about the page or the model's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Phases {
    pub observe_us: u64,
    pub distil_us: u64,
    pub redact_us: u64,
    pub prompt_us: u64,
    pub act_us: u64,
    /// The part of `act_us` spent waiting for the page to settle.
    pub wait_us: u64,
}

fn micros(t: std::time::Instant) -> u64 {
    u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// The model a step asked, and why. No page text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCall {
    pub model: String,
    /// The reasoning effort sent (`low`, `medium`, `high`); `None` when routing is off.
    pub effort: Option<&'static str>,
    /// Which routing rule chose it (`failures`, `planning`, `vision`, `multi_step`, `default`); `None` when routing is off.
    pub reason: Option<&'static str>,
}

const INVALID_REPLY_REMINDER: &str =
    "\n\nYour last reply was not a JSON action. Answer with exactly one JSON action and nothing else.";

#[derive(Debug, Clone)]
pub struct StepLog {
    pub n: u32,
    /// The model call of this step; `None` for a queued action (nothing was asked of the model) or a step without a call.
    pub call: Option<ModelCall>,
    pub action: String,
    pub outcome: String,
    /// Estimated tokens of the whole prompt, of its stable prefix, and of the volatile tail.
    pub prompt_tokens: usize,
    pub prefix_tokens: usize,
    pub tail_tokens: usize,
    pub observation_was_delta: bool,
    pub usage: Usage,
    pub phases: Phases,
}

impl RunReport {
    /// How many steps used each route, in order of first use: `(model, effort, steps)`. Steps whose action came from a queue ask
    /// nothing and are not counted.
    pub fn routes(&self) -> Vec<(String, Option<&'static str>, usize)> {
        let mut out: Vec<(String, Option<&'static str>, usize)> = Vec::new();
        for c in self.steps.iter().filter_map(|s| s.call.as_ref()) {
            match out.iter_mut().find(|(m, e, _)| *m == c.model && *e == c.effort) {
                Some(o) => o.2 += 1,
                None => out.push((c.model.clone(), c.effort, 1)),
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub success: bool,
    pub answer: String,
    pub stop: StopReason,
    pub steps: Vec<StepLog>,
    pub usage: UsageLedger,
    pub denied: usize,
}

pub struct Agent {
    page: Page,
    llm: Arc<dyn Llm>,
    guard: Guard,
    cfg: AgentConfig,
    /// Private data the model may *name* (`{{private:label}}`) but never sees.
    vault: Option<Arc<std::sync::Mutex<ibos_vault::Vault>>>,
    /// Microseconds spent waiting for the page to settle since the step began.
    wait_us: std::sync::atomic::AtomicU64,
    /// The one place where text is cleaned of saved values before it leaves the process.
    red: Redaction,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent").field("cfg", &self.cfg).finish_non_exhaustive()
    }
}

/// An action ready to run, and the private labels it uses (empty for an ordinary action).
struct Prepared {
    action: Action,
    labels: Vec<String>,
}

/// `label = "value"` becomes `label = [private]` in an element's text.
fn hide_value(text: &str) -> String {
    match (text.find(" = \""), text.rfind('"')) {
        (Some(start), Some(end)) if end > start + 3 => format!("{} = [private]{}", &text[..start], &text[end + 1..]),
        _ => text.to_owned(),
    }
}

/// Words that, just before an address, ask for it to be opened, read or used.
const OPENING: [&str; 26] = [
    "open",
    "opens",
    "goto",
    "go",
    "to",
    "visit",
    "on",
    "at",
    "see",
    "read",
    "summarise",
    "summarize",
    "view",
    "browse",
    "load",
    "fetch",
    "check",
    "from",
    "use",
    "using",
    "in",
    "into",
    "navigate",
    "launch",
    "look",
    "of",
];

/// Words that, in the sentence of an address, mean the user asks *about* it and not to open it.
const TALKS_ABOUT: [&str; 18] = [
    "why",
    "what",
    "is",
    "safe",
    "scam",
    "phishing",
    "download",
    "mail",
    "email",
    "says",
    "said",
    "wrong",
    "fake",
    "suspicious",
    "legit",
    "trust",
    "does",
    "was",
];

/// Words that say the address that follows is something *not* to open, or only to be looked at.
const AVOID: [&str; 14] = [
    "never",
    "don't",
    "dont",
    "do not",
    "not ",
    "avoid",
    "without",
    "instead",
    "ignore",
    "except",
    "rather than",
    "stay away",
    "no need",
    "unless",
];

/// An address that ends where the next one starts or where the sentence goes on: at white space, a quote, an angle bracket, or a
/// comma that is followed by another address.
fn address_at(task: &str, start: usize) -> &str {
    let rest = &task[start..];
    let mut end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '\u{201d}' | '\u{2019}'))
        .unwrap_or(rest.len());
    // another address inside it (`a,http://b`, `a;http://b`): the first ends before it
    let lower = rest[..end].to_ascii_lowercase();
    for scheme in ["http://", "https://"] {
        if let Some(i) = lower[1..].find(scheme) {
            end = end.min(i + 1);
        }
    }
    rest[..end].trim_end_matches(['\'', ',', ';'])
}

/// Trailing punctuation is not part of an address; a closing bracket is only when it has no opening partner in the address
/// (`/wiki/Rust_(language)` keeps its bracket, `(see http://x/y)` does not).
fn trim_address(mut a: &str) -> &str {
    loop {
        let before = a;
        a = a.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
            if a.ends_with(close) && a.matches(close).count() > a.matches(open).count() {
                a = &a[..a.len() - 1];
            }
        }
        a = a.trim_end_matches('>');
        if a == before {
            return a;
        }
    }
}

/// The one `http(s)` address in a task that the user asks to be opened, if there is exactly one. Trailing punctuation is not part of
/// it. Two different addresses, none, an address the task says not to open (`never open ...`), one that is only quoted
/// (`the mail says "click http://..."`), or one with a user name in it are left to the model. Bare names are never guessed into
/// addresses.
pub(crate) fn single_address(task: &str) -> Option<String> {
    let lower = task.to_ascii_lowercase();
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut from = 0;
    while let Some(i) = ["http://", "https://"].iter().filter_map(|sch| lower[from..].find(sch).map(|j| j + from)).min()
    {
        let candidate = trim_address(address_at(task, i));
        from = i + candidate.len().max(1);
        let Ok(u) = url::Url::parse(candidate) else { continue };
        if u.host_str().is_none() {
            continue;
        }
        if !found.iter().any(|f| f.1 == candidate) {
            found.push((i, candidate.to_owned()));
        }
    }
    let [(at, address)] = found.as_slice() else { return None };
    if url::Url::parse(address).is_ok_and(|u| !u.username().is_empty() || u.password().is_some()) {
        return None;
    }
    // What matters is what stands just before the address, in its own sentence: a word that says not to open it, or no word that
    // asks for it to be opened, looked at or used. What comes after it (`... and tell me whether the item is not in stock`) says
    // nothing about whether to open it.
    let lead_all = &task[..*at];
    let sentence = lead_all.rfind(['.', '!', '?', ';', '\n']).map_or(lead_all, |i| &lead_all[i + 1..]);
    let words: Vec<String> = sentence
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'').to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let near: Vec<&str> = words.iter().rev().take(6).rev().map(String::as_str).collect();
    let window = format!("{} ", near.join(" "));
    if AVOID.iter().any(|w| window.contains(w)) {
        return None;
    }
    // an explicit request, or the address starts the task, or nothing in the sentence talks *about* the address (is it safe, what
    // does it say, a question about it) rather than asking for it
    let after = &task[at + address.len()..];
    let discusses = near.iter().any(|w| TALKS_ABOUT.contains(w)) || after.starts_with('?');
    let asks_to_open = near.is_empty() || near.iter().rev().take(3).any(|w| OPENING.contains(w)) || !discusses;
    if !asks_to_open {
        return None;
    }
    // inside a quotation that has words of its own before the address: somebody else's words, not the user's request
    let lead = &task[..*at];
    for (open, close) in [('"', '"'), ('\u{201c}', '\u{201d}')] {
        let opened = lead.matches(open).count();
        let closed = if open == close { 0 } else { lead.matches(close).count() };
        let unmatched = if open == close { opened % 2 == 1 } else { opened > closed };
        if unmatched
            && let Some(q) = lead.rfind(open)
            && !lead[q + open.len_utf8()..].trim().is_empty()
        {
            return None;
        }
    }
    Some(address.clone())
}

/// Remove saved values that the page shows over several elements: see [`redact_pieces`].
fn redact_across(r: &ibos_vault::Redactor, snap: &mut ibos_ctx::Snapshot) {
    let handles: Vec<u32> = snap.elems.keys().collect();
    let mut pieces: Vec<String> =
        handles.iter().map(|h| snap.elems.get(h).map_or_default(|e| e.text.clone())).collect();
    redact_pieces(r, &mut pieces);
    for (h, text) in handles.iter().zip(pieces) {
        if let Some(e) = snap.elems.get_mut(h)
            && e.text != text
        {
            e.text = text;
        }
    }
}

/// The handle and the text of the lines `[N]<role> text` of a note (what `more` lists).
fn lines_of_note(note: &str) -> Vec<(u32, &str)> {
    note.lines()
        .filter_map(|l| {
            let (h, rest) = l.strip_prefix('[')?.split_once("]<")?;
            Some((h.parse().ok()?, rest.split_once('>')?.1))
        })
        .collect()
}

/// The element an action acts on.
fn target_of(a: &Action) -> Option<u32> {
    match a {
        Action::Click { h } | Action::Type { h, .. } | Action::Select { h, .. } => Some(*h),
        _ => None,
    }
}

fn is_fatal(e: &CdpError) -> bool {
    matches!(e, CdpError::Closed | CdpError::Launch(_) | CdpError::Connect(_))
}

fn report(
    steps: Vec<StepLog>,
    usage: UsageLedger,
    guard: &Guard,
    stop: StopReason,
    answer: &str,
    success: bool,
) -> RunReport {
    RunReport { success, answer: answer.to_owned(), stop, steps, usage, denied: guard.denied() }
}

impl Agent {
    /// `guard` decides which actions need approval; with no one to ask use [`Guard::deny_risky`].
    pub fn new(page: Page, llm: Arc<dyn Llm>, cfg: AgentConfig, guard: Guard) -> Self {
        Self {
            page,
            llm,
            guard,
            cfg,
            vault: None,
            wait_us: std::sync::atomic::AtomicU64::new(0),
            red: Redaction::default(),
        }
    }

    /// Let the model type saved private values by name. It is told which labels exist (never the values); each value is typed
    /// only on a site the entry was saved for, and the page text it sees afterwards has the values removed.
    #[must_use]
    pub fn with_vault(mut self, vault: Arc<std::sync::Mutex<ibos_vault::Vault>>) -> Self {
        self.red.set_vault(Arc::clone(&vault));
        self.vault = Some(vault);
        self
    }

    /// The system prompt, plus the list of private labels (names and sites only) when a vault is attached.
    fn system_prompt(&self) -> String {
        let mut s = if self.cfg.compact_view { SYSTEM_PROMPT_SHORT } else { SYSTEM_PROMPT }.to_owned();
        if self
            .vault
            .as_ref()
            .is_some_and(|v| !v.lock().unwrap_or_else(std::sync::PoisonError::into_inner).labels().is_empty())
        {
            s.push_str("\nPrivate values: when a note under the page lists {{private:label}} names, use one as the text of a type or select action; you never see the value.");
        }
        s
    }

    fn push_step(&self, steps: &mut Vec<StepLog>, log: StepLog) {
        if let Some(cb) = &self.cfg.on_step {
            cb(&log);
        }
        steps.push(log);
    }

    /// Take over what another program saved in the private store since the last look (C138), so that the text made next is cleaned of
    /// it too. Called before every prompt is made, right before it is sent, and when the reply is there. If the store cannot be read
    /// any more, the run ends: it is not known what must not be sent.
    fn refresh_vault(&self) -> Result<(), StopReason> {
        let Some(v) = &self.vault else { return Ok(()) };
        let r = v.lock().unwrap_or_else(std::sync::PoisonError::into_inner).refresh();
        r.map(|_| ()).map_err(|e| StopReason::PrivateData(e.to_string()))
    }

    async fn settle(&self) {
        self.settle_with(self.cfg.settle_grace, self.cfg.settle_cap).await;
    }

    async fn settle_with(&self, grace: Duration, cap: Duration) {
        let t0 = std::time::Instant::now();
        let _ = self.page.settle(self.cfg.settle, grace, cap).await;
        self.wait_us.fetch_add(micros(t0), std::sync::atomic::Ordering::Relaxed);
    }

    /// The next action of a batch, if it may still run. A batch is the rest of one reply: it runs without asking the model again,
    /// and without reading the page again, only while the page is the one the reply was written for. Before every action the
    /// address is read and the dialogs are looked at; the target itself is checked, like the target of the first action of a
    /// reply, by [`Agent::check_target`].
    async fn next_queued(
        &self,
        pending: &mut std::collections::VecDeque<Action>,
        pending_url: &str,
        used: &std::collections::HashSet<String>,
    ) -> Result<Action, String> {
        let left = pending.len();
        // a dialog that opened after the last action (a late `alert`) ends the batch: it says something the model must read
        if self.page.has_dialogs() {
            pending.clear();
            let note = self.dialog_note(used);
            return Err(format!(
                "a dialog opened after the last action{note}; the {left} queued actions were not run. Look at the page again and decide again"
            ));
        }
        let now = self.page.url().await.unwrap_or_default();
        if now != pending_url {
            pending.clear();
            return Err(format!(
                "the page moved on; the {left} queued actions were not run. Look at the page again and decide again"
            ));
        }
        pending.pop_front().ok_or_else(|| "no queued action".into())
    }

    /// Is `action`'s target still the element the model chose? Compares what it is now with what it was when the page was
    /// observed (`baseline`), by the one identity function ([`NodeIdentity::compare`]). `Err` says why the action must not run. A target
    /// that is not what it was is never acted on: the model looks at the page again and decides again (C137). If only numbers changed,
    /// they must be seen to live, there and then ([`Page::proves_live`], C153). `again`: it was refused before because of a number that
    /// changed or of something new beside it.
    async fn check_target(
        &self,
        action: &Action,
        baseline: &Baseline,
        shown: Option<&str>,
        again: bool,
    ) -> Result<Target, Refusal> {
        let Some(h) = &target_of(action) else { return Ok(Target { name: None, now: None }) };
        let then = baseline.was.get(h);
        let failed =
            |e: CdpError| Refusal { why: format!("error: the target could not be checked: {e}"), drift: false };
        let now = self.page.identity_of(i64::from(*h)).await.map_err(failed)?;
        let refuse = |why: &str| Refusal {
            why: format!(
                "the target of `{}` is not what it was when you chose it (changed, disabled, moved or gone): {why}; nothing was done. Look at the page again",
                action.describe()
            ),
            drift: false,
        };
        let other_name =
            |now: NodeIdentity| Target { name: Some(format!("{} {}", now.role, now.name)), now: Some(now) };
        match (then, now) {
            (Some(_), None) => Err(refuse("it is gone")),
            // C129: nothing says that it is still what the prompt showed (past MAX_BASELINE, too slow, or changed before it could be
            // recorded). What it is now is no answer: the page may have been re-sorted while the model was thinking. It is recorded
            // first beside the next reply. (A handle that is on no page is refused by the guard.)
            (None, None) if needs_record(action, shown) => Err(Refusal {
                why: format!("error: element {h} is not on the page any more. Look at the page again"),
                drift: false,
            }),
            (None, Some(_)) if needs_record(action, shown) => Err(Refusal {
                why: format!(
                    "`{}` was not run: it was not yet recorded what that element is, so it could have become another one since; it is recorded now. Look at the page again, and repeat the action if it is still right",
                    action.describe()
                ),
                drift: false,
            }),
            (None, None) => Ok(Target { name: None, now: None }),
            (None, Some(now)) => Ok(other_name(now)),
            (Some(then), Some(now))
                if baseline.was.iter().any(|(o, other)| o != h && now.took_the_place_of(then, other)) =>
            {
                Err(refuse("it stands now where another element of the list stood"))
            }
            (Some(then), Some(now)) => {
                let doubt = baseline.doubt.get(h).map_or(&[][..], Vec::as_slice);
                let same = then.compare(&now, baseline.still.contains(h));
                match same {
                    // the same as when it was recorded; but the guard is also told a name that no prompt has shown (a handle remembered
                    // from an earlier page view)
                    Sameness::Same if doubt.is_empty() => {
                        let new = shown.is_some_and(|s| !words_of(&now.name).is_subset(&words_of(s)));
                        Ok(if new { other_name(now) } else { Target { name: None, now: Some(now) } })
                    }
                    Sameness::Drifted if doubt.is_empty() && then.only_aged(&now) => Ok(other_name(now)),
                    Sameness::Same | Sameness::Drifted => {
                        let others: Vec<(i64, &NodeIdentity)> =
                            baseline.was.iter().filter(|(o, _)| *o != h).map(|(o, i)| (i64::from(*o), i)).collect();
                        let live = self.page.proves_live(i64::from(*h), then, &now, &others, doubt, again);
                        match live.await.map_err(failed)? {
                            Some(now) => Ok(other_name(now)),
                            None => Err(Refusal { drift: true, ..refuse("a number in it or beside it changed") }),
                        }
                    }
                    // typing next to a hint that has appeared does no harm; what a button does can be another thing now (C154)
                    Sameness::Grown if again || !matches!(action, Action::Click { .. }) => Ok(other_name(now)),
                    Sameness::Grown => {
                        Err(Refusal { drift: true, ..refuse("what is around it says something else now") })
                    }
                    Sameness::Renamed => Err(refuse("it has another name now")),
                    Sameness::Different(why) => Err(refuse(&why)),
                }
            }
        }
    }

    /// Clean the lines of the history again, after a value became private, and start the log again. If the dialogs in it, taken together,
    /// spell the value, what they said is taken out (C149); returns whether that is so.
    fn clean_history(&self, ctx: &mut ContextEngine, used: &std::collections::HashSet<String>) -> bool {
        let spelt = self.red.dialogs_spell_a_value(used);
        ctx.redact_history(&|t| {
            let t = self.redact(Layer::History, t, used);
            if spelt { without_dialogs(&t) } else { t }
        });
        spelt
    }

    /// ` (a dialog appeared: alert: ...; alerts are accepted, other dialogs declined)` for the dialogs that opened since the last
    /// call, or nothing. The messages are whole until they have been cleaned (together: a value can be cut over two alerts), and
    /// are cut only afterwards.
    fn dialog_note(&self, used: &std::collections::HashSet<String>) -> String {
        let events = self.page.take_dialog_events();
        if events.is_empty() {
            return String::new();
        }
        let messages: Vec<String> = events.iter().map(|(_, m)| m.clone()).collect();
        let clean = self.red.pieces(Layer::Dialogs, &messages, used, false, Some(200));
        // no line break survives: the text of a dialog is one line of the note, never lines of the prompt
        let listed: Vec<String> =
            events.iter().zip(clean).take(3).map(|((k, _), m)| format!("{k}: {}", one_line(&m))).collect();
        format!(" {DIALOG_NOTE}{}; alerts are accepted, other dialogs declined)", listed.join(" | "))
    }

    /// Run the task the user `typed` to completion, a stop condition, or the step limit.
    pub async fn run(&mut self, typed: &str) -> RunReport {
        // The address is read from what the user typed. The prompt gets the task with sensitive values removed (a token in an address
        // that this run has not used yet) but not with every saved value: the user's own words, a name they typed as the task asks,
        // are what the model needs. Logs get the task with every saved value removed.
        let mut task = self.red.for_prompt(Layer::Task, typed, &std::collections::HashSet::new(), None);
        let tok: Arc<dyn Tokenizer> = self.cfg.tokenizer.clone().unwrap_or_else(|| Arc::new(FittedTokenizer));
        let mut ctx = ContextEngine::new(
            ContextConfig {
                system: self.system_prompt(),
                token_budget: self.cfg.token_budget,
                compact_view: self.cfg.compact_view,
                append_log: self.cfg.append_log,
                cache: self.cfg.cache,
                ..ContextConfig::default()
            },
            Arc::clone(&tok),
        );
        let mut arena = StepArena::with_capacity(64 * 1024);
        let mut shown: HashMap<u32, String> = HashMap::new();
        let mut last_url = String::new();
        // the last page the model was shown; queued actions run against it without reading the page again
        let mut obs: Option<RawObservation> = None;
        // actions from a multi-action reply that still wait their turn, the page they were meant for, and what every element the
        // model was shown was when it was shown (taken beside the model's reply, so it costs no time)
        let mut pending: std::collections::VecDeque<Action> = std::collections::VecDeque::new();
        let mut pending_url = String::new();
        let mut baseline = Baseline::default();
        // the rows that every `more` listed whose list the append-only log still holds, and what each was when it was listed; whether
        // one of them could not be recorded, so that its list cannot be watched
        let mut listed_by_more: HashMap<u32, NodeIdentity> = HashMap::new();
        let mut unwatched_list = false;
        // targets that were refused because nothing was recorded of them, or because the record did not agree with what was shown: the
        // first to be recorded beside the next reply
        let mut record_first: Vec<u32> = Vec::new();
        // targets that were refused because a number changed
        let mut drifted: HashSet<u32> = HashSet::new();
        // handles the agent filled with private values, and the labels used: their values are hidden from the model afterwards
        let mut private_handles: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut used_labels: std::collections::HashSet<String> = std::collections::HashSet::new();
        // a one-off note for the next prompt that is really sent, and the address of the page it describes
        let mut note: Option<String> = None;
        let mut note_url = String::new();
        let (mut invalid, mut steps) = (0u32, Vec::new());
        // routing signals: failed steps in a row, model calls made, the model of the last call, whether its reply was a batch
        let (mut fails, mut model_calls, mut last_model, mut last_batched) = (0u32, 0u32, None::<String>, false);
        // C158: escalation with a cap and a way back down; C157: models the endpoint does not know, which are not asked for again
        let mut route_state = crate::routing::RouteState::default();
        let mut unknown_models: HashSet<String> = HashSet::new();
        // loop breaker: read-only steps in a row on one address, the nudges given, the nudge waiting for the next prompt
        let (mut stall, mut nudges, mut nudge, mut stall_url) = (0u32, 0u32, None::<String>, String::new());
        // With site rules set, every request the page makes (images, scripts, fetch), not only the agent's own navigation, is checked.
        // If that cannot be switched on, stop rather than browse unprotected.
        if let Some(filter) = self.guard.request_filter()
            && let Err(e) = self.page.restrict_requests(filter).await
        {
            let why = StopReason::BrowserError(format!("could not restrict the page's requests: {e}"));
            return report(steps, ctx.usage().clone(), &self.guard, why, "", false);
        }

        // A task that names exactly one address, on a blank tab: open it without asking the model, through the same checks as a
        // `go` the model had chosen. Recorded as step 1.
        let mut first_step = 1;
        if let Some(address) = single_address(typed)
            && matches!(self.page.url().await.as_deref(), Ok("" | "about:blank"))
        {
            let action = Action::Go { url: address };
            // what the user typed may hold a saved value that this run has not used yet
            let description = self.redact_all(Layer::ActionText, &action.describe());
            let outcome = match self.guard.check_action(&action, None) {
                Verdict::Deny(reason) => {
                    self.audit(1, &json!({"action": description, "decision": "denied", "reason": reason}));
                    reason
                }
                Verdict::Allow { approved } => {
                    let outcome = match &action {
                        Action::Go { url } => self.go(url).await,
                        _ => Ok(String::new()),
                    };
                    // a dialog that the page opens while it loads (`alert('Session expired')`) is part of what the model is told
                    let dialogs = self.dialog_note(&std::collections::HashSet::new());
                    let first_note = self.redact_all(Layer::Note, dialogs.trim());
                    if !first_note.is_empty() {
                        // the first prompt carries it, once, like the note of `more`
                        note_url = self.page.url().await.unwrap_or_default();
                        note = Some(first_note);
                    }
                    let note = dialogs;
                    let outcome = outcome.map_or_else(
                        |e| format!("error: {e}"),
                        |o| self.redact(Layer::StepText, &format!("{o}{note}"), &used_labels),
                    );
                    self.audit(
                        1,
                        &json!({"action": description, "decision": if approved { "approved" } else { "allowed" }, "outcome": outcome}),
                    );
                    outcome
                }
            };
            let log = StepLog {
                call: None,
                n: 1,
                action: description.clone(),
                outcome: self.red.for_log(Layer::StepLog, &outcome, Some(300)),
                prompt_tokens: 0,
                prefix_tokens: 0,
                tail_tokens: 0,
                observation_was_delta: false,
                usage: Usage::default(),
                phases: Phases::default(),
            };
            ctx.record_step(StepRecord { n: 1, action: description, outcome: log.outcome.clone() });
            self.push_step(&mut steps, log);
            first_step = 2;
        }

        // opening the address of the task is not one of the model's steps
        let vault_edits =
            || self.vault.as_ref().map_or(0, |v| v.lock().unwrap_or_else(std::sync::PoisonError::into_inner).edits());
        let mut seen_edits = vault_edits();
        let mut n = first_step - 1;
        let mut again = false;
        loop {
            // a prompt that was given up before it was sent is not a step
            n += u32::from(!std::mem::take(&mut again));
            if n >= first_step + self.cfg.max_steps {
                break;
            }
            let mut phases = Phases::default();
            // C119: a value that entered the vault during the run (a new entry, or a new value under a label) may sit in lines
            // that were written before: in the history, in the blocks of the log (which are sent again with every request),
            // in the note waiting for the next prompt and in the names the guard remembers. They are rewritten now, the log starts
            // again, and nothing of it goes out in the next prompt.
            // C138: also one that was saved by another program (another terminal, the web page).
            if let Err(why) = self.refresh_vault() {
                return report(steps, ctx.usage().clone(), &self.guard, why, "", false);
            }
            let edits = vault_edits();
            if edits != seen_edits {
                seen_edits = edits;
                // C131: the task is in every request
                task = self.red.for_prompt(Layer::Task, typed, &std::collections::HashSet::new(), None);
                let spelt = self.clean_history(&mut ctx, &used_labels);
                if let Some(n) = note.as_mut() {
                    if spelt {
                        *n = without_dialogs(n);
                    }
                    *n = self.redact(Layer::Note, n, &used_labels);
                }
                for v in shown.values_mut() {
                    *v = self.redact(Layer::History, v, &used_labels);
                }
            }
            self.wait_us.store(0, std::sync::atomic::Ordering::Relaxed);
            let mut queued: Option<Action> = None;
            if !pending.is_empty() {
                match self.next_queued(&mut pending, &pending_url, &used_labels).await {
                    Ok(a) => queued = Some(a),
                    Err(why) => {
                        fails += 1;
                        route_state.record_outcome(true);
                        let log = StepLog {
                            call: None,
                            n,
                            action: "(queued actions)".into(),
                            outcome: self.red.for_log(Layer::StepLog, &why, Some(300)),
                            prompt_tokens: 0,
                            prefix_tokens: 0,
                            tail_tokens: 0,
                            observation_was_delta: false,
                            usage: Usage::default(),
                            phases,
                        };
                        ctx.record_step(StepRecord { n, action: log.action.clone(), outcome: log.outcome.clone() });
                        self.push_step(&mut steps, log);
                        continue;
                    }
                }
            }
            let (action, usage, prompt_tokens, prefix_tokens, tail_tokens, was_delta);
            let mut call: Option<ModelCall> = None;
            if let Some(a) = queued {
                // no observation, no distilling, no prompt: nothing is asked of the model
                (action, usage, prompt_tokens, prefix_tokens, tail_tokens, was_delta) =
                    (a, Usage::default(), 0, 0, 0, false);
            } else {
                arena.reset();
                let t0 = std::time::Instant::now();
                let fresh = match self.page.observe_raw().await {
                    Ok(fresh) => fresh,
                    Err(e) => {
                        return report(
                            steps,
                            ctx.usage().clone(),
                            &self.guard,
                            StopReason::BrowserError(self.stop_text(&e, &used_labels)),
                            "",
                            false,
                        );
                    }
                };
                phases.observe_us = micros(t0);
                let t0 = std::time::Instant::now();
                let mut opts = self.distill_options(&self.cfg.distill, &used_labels);
                if self.cfg.append_log && self.cfg.compact_view {
                    // what the log has shown stays listed when it is scrolled out of the view
                    opts.known = ctx.known();
                }
                let mut dist = match Self::distil(&fresh, &arena, &opts) {
                    Ok(dist) => dist,
                    Err(e) => {
                        return report(steps, ctx.usage().clone(), &self.guard, StopReason::BrowserError(e), "", false);
                    }
                };
                phases.distil_us = micros(t0);
                let t0 = std::time::Instant::now();
                for h in &private_handles {
                    if let Some(e) = dist.snapshot.elems.get_mut(h) {
                        e.text = hide_value(&e.text);
                    }
                }
                if let Some(v) = self.redactor_for(Layer::Page, &used_labels) {
                    dist.snapshot.title = v.apply(&dist.snapshot.title);
                    // a form submitted with GET puts what was typed into the address
                    dist.snapshot.url = v.apply(&dist.snapshot.url);
                    let keys: Vec<u32> = dist.snapshot.elems.keys().collect();
                    for k in keys {
                        if let Some(e) = dist.snapshot.elems.get_mut(&k) {
                            e.text = v.apply(&e.text);
                        }
                    }
                }
                if let Some(v) = self.redactor_for(Layer::PageAcross, &used_labels) {
                    redact_across(&v, &mut dist.snapshot);
                }
                phases.redact_us = micros(t0);
                if fresh.url != last_url {
                    shown.clear();
                    record_first.clear();
                    drifted.clear();
                    last_url.clone_from(&fresh.url);
                }
                // The name the guard judges: for a line of plain text that got a handle because the page responds to a click on its
                // block (a delegated listener), the text of the whole block, since a click there acts on the whole block.
                let block_text = |block: u32| -> String {
                    let mut t = String::new();
                    for (_, o) in dist.snapshot.elems.iter().filter(|(_, o)| o.block == block) {
                        if t.len() > 400 {
                            break;
                        }
                        t.push(' ');
                        t.push_str(&o.text);
                    }
                    t
                };
                shown.extend(dist.snapshot.elems.iter().map(|(h, e)| {
                    if e.role == "text" && e.click {
                        (h, format!("{}{}", e.role, block_text(e.block)))
                    } else {
                        (h, format!("{} {}", e.role, e.text))
                    }
                }));

                // names (never values) of the private entries that may be used on this very page
                let site_note = self.vault.as_ref().and_then(|v| {
                    let names: Vec<String> = v
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .labels_for(&fresh.url)
                        .iter()
                        .map(|l| format!("{{{{private:{}}}}}", l.label))
                        .collect();
                    (!names.is_empty()).then(|| format!("private values you can type here: {}", names.join(", ")))
                });
                // The note of `more` is consumed only here, when a prompt is really sent; a note about another page is dropped.
                let pending_note = note.take().filter(|_| note_url == fresh.url);
                let kept_note = pending_note.clone();
                let note_now = match (site_note, pending_note) {
                    (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                    (a, b) => a.or(b),
                };
                let note_now = match (note_now, nudge.take()) {
                    (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                    (a, b) => a.or(b),
                };
                let t0 = std::time::Instant::now();
                // the elements the model may act on: what each is now is what it was when it was shown
                // (first those it wanted and could not have, then those on screen: the cap must not be used up by lines the log
                // only remembers)
                let acts = |e: &ibos_ctx::Elem| {
                    e.click
                        || !(matches!(e.role.as_str(), "text" | "+") || (e.role.len() == 2 && e.role.starts_with('h')))
                };
                let elems = &dist.snapshot.elems;
                let mut taken: HashSet<u32> = HashSet::new();
                let mut actionable: Vec<i64> = record_first
                    .iter()
                    .copied()
                    .chain(elems.iter().filter(|(_, e)| !e.off && acts(e)).map(|(h, _)| h))
                    .chain(elems.iter().filter(|(_, e)| e.off && acts(e)).map(|(h, _)| h))
                    .filter(|h| taken.insert(*h))
                    .map(i64::from)
                    .take(MAX_BASELINE)
                    .collect();
                let mut told = Shown { changes: fresh.changes, ..Shown::default() };
                let mut blocks: HashMap<u32, BTreeSet<String>> = HashMap::new();
                for (h, e) in elems.iter().filter(|(_, e)| !matches!(e.role.as_str(), "option" | "+")) {
                    blocks.entry(e.block).or_default().extend(words_of(&e.text));
                    told.block.insert(h, e.block);
                    exact_words(&e.text, told.exact.entry(e.block).or_default());
                }
                told.own.extend(elems.iter().filter(|(_, e)| acts(e)).map(|(h, e)| (h, words_of(&e.text))));
                told.rows.extend(
                    elems.iter().filter(|(_, e)| acts(e)).filter_map(|(h, e)| Some((h, blocks.get(&e.block)?.clone()))),
                );
                let log_on = self.cfg.append_log && self.cfg.compact_view;
                // C121: pieces of a value shown one after the other in the same place sit in different blocks of the log, which the
                // model reads together: a block that would complete one starts the log again
                ctx.set_joint_check(self.redactor_for(Layer::PageAcross, &used_labels).filter(|_| log_on).map(|r| {
                    Arc::new(move |j: &ibos_ctx::Joint<'_>| {
                        let mut copy = j.shown.to_vec();
                        redact_pieces(&r, &mut copy);
                        // C130: with other lines between the pieces
                        copy != j.shown
                            || r.easier_to_put_together(j.grown.iter().copied(), j.restarted.iter().copied())
                    }) as ibos_ctx::JointCheck
                }));
                // C117: the list a `more` returned stays in an append-only log. Once one of its rows is not what it was (renamed,
                // gone), the list is no longer true: the log starts again, and the old list goes with it.
                if log_on && (unwatched_list || !listed_by_more.is_empty()) {
                    let ids: Vec<i64> = listed_by_more.keys().map(|h| i64::from(*h)).collect();
                    let now = self.page.identities(&ids).await;
                    let stale = unwatched_list
                        || listed_by_more.iter().any(|(h, then)| {
                            // a number that changed too: the model would take the row for the one it was
                            now.get(&i64::from(*h))
                                .is_none_or(|n| !matches!(then.compare(n, false), Sameness::Same | Sameness::Grown))
                        });
                    if stale {
                        ctx.restart_log();
                    }
                }
                // the rows this prompt lists through a note are acted on by their handle too: they get a baseline as well
                let note_lines: Vec<(u32, &str)> = note_now.as_deref().map_or_default(lines_of_note);
                let note_handles: Vec<u32> = note_lines.iter().map(|(h, _)| *h).collect();
                for (h, text) in note_lines {
                    told.own.entry(h).or_default().extend(words_of(text));
                }
                actionable.extend(
                    note_handles.iter().map(|h| i64::from(*h)).filter(|h| !actionable.contains(h)).collect::<Vec<_>>(),
                );
                // The vault changed while the page was read: the task, the history and the log were cleaned before that. Nothing of
                // this prompt is sent; the step starts again and cleans them.
                if let Err(why) = self.refresh_vault() {
                    return report(steps, ctx.usage().clone(), &self.guard, why, "", false);
                }
                if vault_edits() != seen_edits {
                    note = kept_note;
                    again = true;
                    continue;
                }
                // The route of this call. A provider's prompt cache belongs to one model: when the model changes, the append-only log
                // starts again, so that nothing is assumed to be cached that the new model has not seen.
                let chosen = self.cfg.routing.as_ref().map(|r| {
                    let sig = crate::StepSignals {
                        task: &task,
                        consecutive_failures: route_state.failures_signal(fails, r),
                        model_calls,
                        elements: dist.snapshot.elems.len(),
                        last_reply_batched: last_batched,
                    };
                    let complex = route_state.complex(sig.elements, r);
                    let (why, mut route) = ibos_llm::route::select(&r.task_with(&sig, complex), &r.table);
                    // a model the endpoint has said it does not know is not asked for again: the default route stands in
                    if unknown_models.contains(&route.model) {
                        route = r.table.default.clone();
                    }
                    route_state.record_call(why);
                    if route_state.cap_just_reached(r) {
                        eprintln!(
                            "warning: {} model calls went to the escalated route; no more will, whatever fails (the run goes on with the other routes)",
                            r.escalated_call_cap
                        );
                        self.audit(n, &json!({"routing": {"escalated_call_cap_reached": r.escalated_call_cap}}));
                    }
                    (why, route)
                });
                let mut model = chosen.as_ref().map_or_else(|| self.cfg.model.clone(), |(_, r)| r.model.clone());
                if last_model.as_ref().is_some_and(|m| *m != model) {
                    ctx.restart_log();
                }
                last_model = Some(model.clone());
                call = Some(ModelCall {
                    model: model.clone(),
                    effort: chosen
                        .as_ref()
                        .filter(|(_, r)| self.llm.sends_effort(&r.model))
                        .map(|(_, r)| r.effort.as_str()),
                    reason: chosen.as_ref().map(|(why, _)| why.as_str()),
                });
                let built = ctx.next(StepInputs { task: &task, snapshot: dist.snapshot, note: note_now });
                if built.prompt.blocks.len() <= 1 {
                    // the log started again: no earlier list is left in it to go stale
                    listed_by_more.clear();
                    unwatched_list = false;
                }
                phases.prompt_us = micros(t0);
                if built.plan.stop {
                    return report(steps, ctx.usage().clone(), &self.guard, StopReason::Budget, "", false);
                }
                let mut req = ChatRequest {
                    model,
                    prompt: built.prompt.clone(),
                    max_tokens: self.cfg.max_output_tokens,
                    temperature: 0.0,
                    effort: chosen
                        .as_ref()
                        .map(|(_, r)| r.effort)
                        .filter(|_| call.as_ref().is_some_and(|c| c.effort.is_some())),
                };
                // with routing, the model and effort of every request (also one that fails), and nothing of the page (without it the
                // model never changes)
                if let Some(c) = call.as_ref().filter(|_| self.cfg.routing.is_some()) {
                    self.audit(
                        n,
                        &json!({"model_call": {"model": c.model, "effort": c.effort, "route": c.reason, "failures_in_a_row": fails}}),
                    );
                }
                // the model thinks, and while it does the identity of every element it may act on is taken
                let (mut reply, seen) = tokio::join!(self.llm.chat(&req), self.page.identities(&actionable));
                // C157: the endpoint does not know this model (a name that was never checked, or one the key may not use). Once, the
                // default route stands in for it, for the rest of the run, and the user is told.
                if let (Some(r), Err(e)) = (self.cfg.routing.as_ref(), &reply)
                    && e.is_model_unavailable()
                    && r.table.default.model != req.model
                    && !unknown_models.contains(&r.table.default.model)
                {
                    eprintln!(
                        "warning: the endpoint does not accept the model {:?}; using {:?} instead for the rest of this run",
                        req.model, r.table.default.model
                    );
                    unknown_models.insert(req.model.clone());
                    req.model.clone_from(&r.table.default.model);
                    req.effort = self.llm.sends_effort(&req.model).then_some(r.table.default.effort);
                    model = req.model.clone();
                    last_model = Some(model.clone());
                    call = Some(ModelCall {
                        model: model.clone(),
                        effort: req.effort.map(ibos_llm::Effort::as_str),
                        reason: Some("model_unavailable"),
                    });
                    if let Some(c) = &call {
                        self.audit(
                            n,
                            &json!({"model_call": {"model": c.model, "effort": c.effort, "route": c.reason, "failures_in_a_row": fails}}),
                        );
                    }
                    reply = self.llm.chat(&req).await;
                }
                let was = seen.into_iter().filter_map(|(h, i)| u32::try_from(h).ok().map(|h| (h, i))).collect();
                let before = std::mem::replace(&mut baseline, Baseline { was, ..Baseline::default() }).was;
                // C128: what this list said each row was, when the model read it. The lists before it are still in the log, and are
                // watched for as long as they are; what a row was when it was first listed is what the oldest list says.
                for h in note_handles.iter().filter(|_| log_on) {
                    match baseline.was.get(h).filter(|i| matches!(told.agrees(*h, i), Agreement::Yes)) {
                        Some(i) => {
                            listed_by_more.entry(*h).or_insert_with(|| i.clone());
                        }
                        None => unwatched_list = true,
                    }
                }
                // what is written of this step (the logs, the history) is cleaned of what was saved while the model was thinking
                if let Err(why) = self.refresh_vault() {
                    return report(steps, ctx.usage().clone(), &self.guard, why, "", false);
                }
                let resp = match reply {
                    Ok(r) => r,
                    Err(e) => {
                        return report(
                            steps,
                            ctx.usage().clone(),
                            &self.guard,
                            StopReason::ModelError(self.stop_text(&e, &used_labels)),
                            "",
                            false,
                        );
                    }
                };
                model_calls += 1;
                ctx.record_usage_for(&req.model, resp.usage);
                // the server refused the effort during this request: the log must say what was sent (C159)
                if let Some(c) = call.as_mut().filter(|c| c.effort.is_some() && !self.llm.sends_effort(&req.model)) {
                    c.effort = None;
                    if self.cfg.routing.is_some() {
                        self.audit(n, &json!({"model_call_effort_not_sent": {"model": c.model}}));
                    }
                }
                // a reply that was cut off or refused is never run, even if the part that arrived parses
                let resp = match resp.complete() {
                    Ok(r) => r,
                    Err(e) => {
                        return report(
                            steps,
                            ctx.usage().clone(),
                            &self.guard,
                            StopReason::ModelError(self.stop_text(&e, &used_labels)),
                            "",
                            false,
                        );
                    }
                };
                // A reply that is not an action is asked for once more, in the same step, with a reminder. A reply that is valid the
                // second time is not a failed step (it does not count towards escalation); one that is not, is. Only with routing:
                // that is where a cheap model at low effort is likely to answer in prose.
                let mut resp = resp;
                if self.cfg.routing.is_some() && parse_actions(&resp.text).is_err() {
                    let mut again = req.clone();
                    again.prompt.tail.push_str(INVALID_REPLY_REMINDER);
                    if let Ok(r2) = self.llm.chat(&again).await {
                        model_calls += 1;
                        ctx.record_usage_for(&again.model, r2.usage);
                        if let Ok(r2) = r2.complete()
                            && parse_actions(&r2.text).is_ok()
                        {
                            resp = r2;
                        }
                    }
                }
                match parse_actions(&resp.text) {
                    Ok(mut list) => {
                        invalid = 0;
                        let first = list.remove(0);
                        // C118, C129: a target is compared with what it was when the page was shown, and with nothing else. One of
                        // which that was not recorded, or whose record is of something else than what was shown (the page changed
                        // between the two), is refused, now or when its turn comes, and is the first to be recorded next time.
                        // A record that is the same as the one beside the reply before is right whatever the page view made of it:
                        // the page was read between the two.
                        for h in std::iter::once(&first).chain(list.iter()).filter_map(target_of) {
                            let agrees = baseline.was.get(&h).map(|i| match told.agrees(h, i) {
                                Agreement::Yes => Agreement::Yes,
                                _ if before.get(&h).is_some_and(|b| b.compare(i, false) == Sameness::Same) => {
                                    Agreement::Yes
                                }
                                no => no,
                            });
                            match agrees {
                                Some(Agreement::No) => {
                                    baseline.was.remove(&h);
                                }
                                Some(Agreement::Numbers(places)) => {
                                    baseline.doubt.insert(h, places);
                                }
                                Some(Agreement::Yes) | None => {}
                            }
                            if !baseline.was.contains_key(&h) && !record_first.contains(&h) {
                                record_first.insert(0, h);
                                record_first.truncate(MAX_BASELINE / 4);
                            }
                        }
                        // What the page did while the model was thinking is not our doing: the targets of the whole batch are looked at
                        // before its first action runs.
                        let queued: Vec<i64> = list.iter().filter_map(target_of).map(i64::from).collect();
                        if !queued.is_empty() {
                            let now = self.page.identities(&queued).await;
                            baseline.still = now
                                .iter()
                                .filter_map(|(h, i)| u32::try_from(*h).ok().map(|h| (h, i)))
                                .filter(|(h, i)| {
                                    baseline.was.get(h).is_some_and(|b| b.compare(i, false) == Sameness::Same)
                                })
                                .map(|(h, _)| h)
                                .collect();
                        }
                        pending = list.into();
                        last_batched = !pending.is_empty();
                        pending_url.clone_from(&fresh.url);
                        (action, usage, prompt_tokens, prefix_tokens, tail_tokens, was_delta) = (
                            first,
                            resp.usage,
                            built.total_tokens(),
                            built.prefix_tokens,
                            built.tail_tokens,
                            built.observation_was_delta,
                        );
                    }
                    Err(e) => {
                        invalid += 1;
                        fails += 1;
                        route_state.record_outcome(true);
                        let log = StepLog {
                            call: call.clone(),
                            n,
                            action: "(invalid reply)".into(),
                            outcome: e,
                            prompt_tokens: built.total_tokens(),
                            prefix_tokens: built.prefix_tokens,
                            tail_tokens: built.tail_tokens,
                            observation_was_delta: built.observation_was_delta,
                            usage: resp.usage,
                            phases,
                        };
                        ctx.record_step(StepRecord { n, action: log.action.clone(), outcome: log.outcome.clone() });
                        self.push_step(&mut steps, log);
                        obs = Some(fresh);
                        if invalid >= self.cfg.max_invalid_replies {
                            return report(
                                steps,
                                ctx.usage().clone(),
                                &self.guard,
                                StopReason::TooManyInvalidReplies,
                                "",
                                false,
                            );
                        }
                        continue;
                    }
                }
                obs = Some(fresh);
            }
            let Some(obs_ref) = obs.as_ref() else { continue };
            let mut log = StepLog {
                call,
                n,
                action: String::new(),
                outcome: String::new(),
                prompt_tokens,
                prefix_tokens,
                tail_tokens,
                observation_was_delta: was_delta,
                usage,
                phases,
            };
            log.action = self.redact_all(Layer::ActionText, &action.describe());

            if let Action::Done { t, ok } = &action {
                self.audit(n, &json!({"action": log.action}));
                self.push_step(&mut steps, log);
                return report(steps, ctx.usage().clone(), &self.guard, StopReason::Done, t, *ok);
            }

            // Name the target from what was shown; if it was not shown (revealed through `more`, say), look it up in the
            // full page. A handle that exists nowhere stays `None`, and the guard refuses it.
            let mut element: Option<String> = match &action {
                Action::Click { h } | Action::Type { h, .. } | Action::Select { h, .. } => {
                    shown.get(h).cloned().or_else(|| self.lookup_full(obs_ref, *h, &arena, &used_labels))
                }
                _ => None,
            };
            // Every action, the first of a reply as much as a queued one, is judged on what its target is *now* as well as on what the
            // model was shown, by the same rules and the same approval: a button that was renamed while the model thought is
            // judged by its new name, and a row that was rewritten (a re-sort) is not acted on.
            let mut refused: Option<String> = None;
            let again = target_of(&action).is_some_and(|h| drifted.contains(&h));
            let found = self.check_target(&action, &baseline, element.as_deref(), again).await;
            let mut found_as = None;
            let found = found.map(|t| {
                found_as = t.now;
                t.name
            });
            match found {
                Ok(Some(now)) => {
                    let now = self.redact(Layer::TargetName, &now, &used_labels);
                    if let Some(e) = element.as_mut()
                        && !e.contains(now.as_str())
                    {
                        e.push(' ');
                        e.push_str(&now);
                    }
                }
                Ok(None) => {}
                Err(r) => {
                    if let Some(h) = target_of(&action).filter(|_| r.drift) {
                        drifted.insert(h);
                    }
                    refused = Some(r.why);
                }
            }
            let checked = std::time::Instant::now();
            let mut was_refused = refused.is_some();
            let verdict = if was_refused { None } else { Some(self.guard.check_action(&action, element.as_deref())) };
            let mut dialog_shown = false;
            let mut step_failed = false;
            let outcome = match verdict {
                None => {
                    let why = self.redact(Layer::Refused, &refused.unwrap_or_default(), &used_labels);
                    self.audit(n, &json!({"action": log.action, "decision": "refused", "reason": why}));
                    why
                }
                Some(Verdict::Deny(reason)) => {
                    step_failed = true;
                    // the reason can quote the name of the element; whatever its source, no saved value leaves with it
                    let reason = self.redact(Layer::Denied, &reason, &used_labels);
                    self.audit(n, &json!({"action": log.action, "decision": "denied", "reason": reason}));
                    reason
                }
                Some(Verdict::Allow { approved }) => 'allow: {
                    let mut prepared = match self.prepare(&action, &obs_ref.url).await {
                        Ok(p) => p,
                        Err(reason) => {
                            step_failed = true;
                            let reason = self.redact(Layer::NotPrepared, &reason, &used_labels);
                            self.audit(n, &json!({"action": log.action, "decision": "denied", "reason": reason}));
                            break 'allow reason;
                        }
                    };
                    // The user took their time to say yes (to the action, or to the value it types): what they said yes to is the target
                    // as it was then, right after the first check.
                    if checked.elapsed() > RECHECK_AFTER
                        && let Err(r) = {
                            if let (Some(h), Some(now)) = (target_of(&action), found_as.take()) {
                                baseline.was.insert(h, now);
                                baseline.doubt.remove(&h);
                                baseline.still.remove(&h);
                            }
                            self.check_target(&action, &baseline, element.as_deref(), again).await
                        }
                    {
                        let why = self.redact(Layer::Refused, &r.why, &used_labels);
                        self.audit(n, &json!({"action": log.action, "decision": "refused", "reason": why}));
                        was_refused = true;
                        break 'allow why;
                    }
                    if let Some(h) = target_of(&action) {
                        drifted.remove(&h);
                    }
                    let t_act = std::time::Instant::now();
                    let outcome = self.execute(&prepared.action, obs_ref, &mut note, &arena, &used_labels).await;
                    if matches!(action, Action::More { .. }) {
                        note_url.clone_from(&obs_ref.url);
                    }
                    log.phases.act_us = micros(t_act);
                    log.phases.wait_us = self.wait_us.load(std::sync::atomic::Ordering::Relaxed);
                    if let Action::Type { t, .. } | Action::Select { t, .. } = &mut prepared.action {
                        zeroize::Zeroize::zeroize(t); // the real value is wiped as soon as it has been typed
                    }
                    if outcome.is_ok() && !prepared.labels.is_empty() {
                        if let Action::Type { h, .. } | Action::Select { h, .. } = &action {
                            private_handles.insert(*h);
                        }
                        let before = used_labels.len();
                        used_labels.extend(prepared.labels.iter().cloned());
                        if used_labels.len() > before {
                            // a value that is now redacted may sit in an earlier line of the history or block of the log:
                            // rewrite the lines and start the log again
                            self.clean_history(&mut ctx, &used_labels);
                        }
                    }
                    // Whatever the step produced (the page title after a `go`, the list `more` returned, the text of a dialog, an error that
                    // quotes the option asked for) is put together first and passes through redaction as a whole, before the audit log,
                    // the history or the next prompt can see it.
                    if let Some(n) = note.as_mut() {
                        *n = self.redact(Layer::Note, n, &used_labels);
                    }
                    let dialog_note = self.dialog_note(&used_labels);
                    dialog_shown = !dialog_note.is_empty();
                    let text = match &outcome {
                        Ok(o) => format!("{o}{dialog_note}"),
                        Err(e) => format!("error: {e}{dialog_note}"),
                    };
                    let text = self.redact(Layer::StepText, &text, &used_labels);
                    self.audit(
                        n,
                        &json!({"action": log.action, "decision": if approved { "approved" } else { "allowed" }, "outcome": text}),
                    );
                    match outcome {
                        Err(e) if is_fatal(&e) => {
                            self.push_step(&mut steps, log);
                            return report(
                                steps,
                                ctx.usage().clone(),
                                &self.guard,
                                StopReason::BrowserError(self.stop_text(&e, &used_labels)),
                                "",
                                false,
                            );
                        }
                        Ok(_) | Err(_) => text,
                    }
                }
            };
            let mut outcome = outcome;
            // a step fails when its action was refused, denied or not prepared, or came back with an error or a block
            let step_bad = step_failed || was_refused || outcome.starts_with("error") || outcome.starts_with("Blocked");
            route_state.record_outcome(step_bad);
            // loop breaker: scrolling or listing on the same address, step after step, without anything else happening
            let url_now = last_url.clone();
            if matches!(action, Action::Scroll { .. } | Action::More { .. }) && !step_bad && stall_url == url_now {
                stall += 1;
            } else {
                stall = 0;
            }
            stall_url = url_now;
            if self.cfg.no_progress_after > 0 && stall >= self.cfg.no_progress_after && nudges < 2 {
                nudges += 1;
                stall = 0;
                nudge = Some(format!(
                    "You have only scrolled or listed hidden items for {} steps and the address has not changed. Do something else now: click a link or button that leads where the task needs, go to an address, or finish with what you have.",
                    self.cfg.no_progress_after
                ));
                if self.cfg.routing.is_some() {
                    route_state.force_escalation();
                }
                self.audit(n, &json!({"no_progress_nudge": nudges}));
            }
            fails = if step_bad { fails + 1 } else { 0 };
            // Clicking a link or a button, a navigation, a refusal or an error ends a batch: what comes next must be decided from
            // the new page. Ticking a checkbox, radio button or switch does not; the address and the next target are checked
            // before every following action.
            let soft_click = matches!(action, Action::Click { .. })
                && element.as_deref().is_some_and(|e| ["chk ", "radio ", "switch "].iter().any(|r| e.starts_with(r)));
            let ends_batch = (matches!(action, Action::Click { .. }) && !soft_click)
                || matches!(action, Action::Go { .. } | Action::Back | Action::Done { .. })
                || outcome.starts_with("Blocked")
                || outcome.starts_with("error")
                || was_refused
                || dialog_shown;
            if ends_batch && !pending.is_empty() {
                let _ = write!(
                    outcome,
                    " (the {} actions queued after it were not run; look at the page again)",
                    pending.len()
                );
                pending.clear();
            }
            // the step log, the history and the progress output keep no saved value at all, used or not
            log.outcome = self.red.for_log(Layer::StepLog, &outcome, Some(300));
            ctx.record_step(StepRecord { n, action: log.action.clone(), outcome: log.outcome.clone() });
            self.push_step(&mut steps, log);
        }
        report(steps, ctx.usage().clone(), &self.guard, StopReason::MaxSteps, "", false)
    }

    /// Turn a `type` or `select` action that names private values into one that carries them. Any other action is returned
    /// unchanged. The page's address is read again *now*, not taken from the start of the step: a page that moved to another site
    /// while the model was thinking must not receive a value approved for the first one. The error text may name labels and
    /// sites, never values.
    async fn prepare(&self, action: &Action, url_at_observation: &str) -> Result<Prepared, String> {
        let (Action::Type { t, .. } | Action::Select { t, .. }) = action else {
            return Ok(Prepared { action: action.clone(), labels: vec![] });
        };
        if !ibos_vault::has_placeholder(t) {
            return Ok(Prepared { action: action.clone(), labels: vec![] });
        }
        let Some(vault) = &self.vault else {
            return Err(
                "Blocked: no private data is attached to this run, so {{private:...}} cannot be typed. Ask the user."
                    .into(),
            );
        };
        let url = match self.page.url().await {
            Ok(u) if !u.is_empty() => u,
            _ => url_at_observation.to_owned(),
        };
        let resolved = vault
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolve(t, &url)
            .map_err(|e| format!("Blocked by guardrail: {e}."))?;
        if resolved.sensitive {
            let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
            let reason = format!("types private data ({}) into a form on {host}", resolved.labels.join(", "));
            if !self.guard.ask(&reason) {
                return Err(format!(
                    "Blocked by guardrail: the agent {reason}. The user did not approve. Choose a different approach or finish."
                ));
            }
        }
        // C162: the answer takes time, and another program may have changed the store meanwhile (removed or replaced a value, or taken
        // its site away). What was approved is the value read before the question: read again, and type only if it is the same.
        let resolved = if resolved.sensitive {
            let changed = || {
                "Blocked by guardrail: the private data changed while the user was asked, so nothing was typed. Try again.".to_owned()
            };
            self.refresh_vault().map_err(|_| changed())?;
            let url_now = match self.page.url().await {
                Ok(u) if !u.is_empty() => u,
                _ => url.clone(),
            };
            let again = vault
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .resolve(t, &url_now)
                .map_err(|_| changed())?;
            if again.text != resolved.text || again.labels != resolved.labels {
                return Err(changed());
            }
            again
        } else {
            resolved
        };
        let carried = match action {
            Action::Select { h, .. } => Action::Select { h: *h, t: (*resolved.text).clone() },
            Action::Type { h, clear, .. } => Action::Type { h: *h, t: (*resolved.text).clone(), clear: *clear },
            other => other.clone(),
        };
        Ok(Prepared { action: carried, labels: resolved.labels })
    }

    /// `text` with the private values typed during this run, and every sensitive saved value, replaced by `[private:label]`.
    fn redact(&self, layer: Layer, text: &str, used: &std::collections::HashSet<String>) -> String {
        self.red.for_prompt(layer, text, used, None)
    }

    /// The text of the error that ends a run: an address the browser was asked for, or what a model provider quotes back.
    fn stop_text(&self, e: &dyn std::error::Error, used: &std::collections::HashSet<String>) -> String {
        self.redact(Layer::StopText, &e.to_string(), used)
    }

    /// `text` with every saved value replaced, whether or not it was typed during this run. For text the user wrote (an address in
    /// the task) and for the audit log, which may hold a value that the run has not used yet.
    fn redact_all(&self, layer: Layer, text: &str) -> String {
        self.red.for_log(layer, text, None)
    }

    /// An audit line, with saved values removed from every string in it.
    fn audit(&self, step: u32, entry: &serde_json::Value) {
        fn walk(v: &serde_json::Value, f: &dyn Fn(&str) -> String) -> serde_json::Value {
            match v {
                serde_json::Value::String(s) => serde_json::Value::String(f(s)),
                serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(|x| walk(x, f)).collect()),
                serde_json::Value::Object(o) => {
                    serde_json::Value::Object(o.iter().map(|(k, x)| (k.clone(), walk(x, f))).collect())
                }
                other => other.clone(),
            }
        }
        self.guard.audit(step, &walk(entry, &|s| self.redact_all(Layer::Audit, s)));
    }

    /// The options for distilling a page: `base` plus a hook that redacts every piece of text before the distiller clips it.
    fn distill_options(&self, base: &DistillOptions, used: &std::collections::HashSet<String>) -> DistillOptions {
        let redact =
            self.redactor_for(Layer::Distiller, used).map(|r| ibos_dom::TextHook(Arc::new(move |s: &str| r.apply(s))));
        // `known` is only for the page the log describes: lookups and `more` see the page as it is
        DistillOptions { redact, known: Arc::default(), ..base.clone() }
    }

    /// The prepared redaction patterns (see [`Redaction::scoped`]).
    fn redactor_for(
        &self,
        layer: Layer,
        used: &std::collections::HashSet<String>,
    ) -> Option<std::sync::Arc<ibos_vault::Redactor>> {
        self.red.scoped(layer, used)
    }

    /// "role text" of element `h` in the full, uncollapsed page, if it exists.
    fn lookup_full(
        &self,
        obs: &RawObservation,
        h: u32,
        arena: &StepArena,
        used: &std::collections::HashSet<String>,
    ) -> Option<String> {
        let opts = self.distill_options(
            &DistillOptions {
                keep_repeat: usize::MAX,
                include_offscreen: true,
                max_elements: usize::MAX,
                ..DistillOptions::default()
            },
            used,
        );
        let mut full = Self::distil(obs, arena, &opts).ok()?;
        if let Some(r) = self.redactor_for(Layer::LookupAcross, used) {
            redact_across(&r, &mut full.snapshot);
        }
        // the name the guard judges and may quote in a question or a refusal never holds a saved value
        full.snapshot
            .elems
            .iter()
            .find(|(eh, _)| *eh == h)
            .map(|(_, e)| self.redact(Layer::Lookup, &format!("{} {}", e.role, e.text), used))
    }

    fn distil(obs: &RawObservation, arena: &StepArena, opts: &DistillOptions) -> Result<Distilled, String> {
        distill(
            &obs.url,
            &obs.title,
            obs.ax.get(),
            Some(obs.dom.get()),
            (obs.viewport.width, obs.viewport.height),
            opts,
            arena,
        )
        .map_err(|e| e.to_string())
    }

    /// After any action that can navigate, make sure the browser is still on an allowed site; if not, reset it to a blank page.
    async fn enforce_origin(&self, outcome: &str) -> String {
        let now = self.page.url().await.unwrap_or_default();
        if !now.is_empty()
            && let Err(reason) = self.guard.check_navigation(&now)
        {
            let _ = self.page.navigate("about:blank").await;
            return format!(
                "Blocked by guardrail: the page moved outside the allowed sites ({reason}); the browser was reset to a blank page."
            );
        }
        outcome.to_owned()
    }

    /// Open `url`; if a redirect leaves the allowed sites, reset the tab to a blank page.
    async fn go(&self, url: &str) -> Result<String, CdpError> {
        self.page.navigate(url).await?;
        // a page that loads its content by fetch once the document is complete
        self.settle_with(Duration::ZERO, self.cfg.settle_cap).await;
        // a redirect can leave the allowed domains: check where we actually are
        let now = self.page.url().await.unwrap_or_default();
        if let Err(reason) = self.guard.check_navigation(&now) {
            let _ = self.page.navigate("about:blank").await;
            return Ok(format!("Blocked by guardrail: the page redirected outside the allowed sites ({reason})."));
        }
        Ok(format!("opened {}", self.page.title().await.unwrap_or_default()))
    }

    async fn execute(
        &self,
        action: &Action,
        obs: &RawObservation,
        note: &mut Option<String>,
        arena: &StepArena,
        used: &std::collections::HashSet<String>,
    ) -> Result<String, CdpError> {
        // requests that are already open (a long poll, say) are not waited for after this action
        self.page.begin_action().await;
        match action {
            Action::Go { url } => self.go(url).await,
            Action::Click { h } => {
                self.page.click(i64::from(*h)).await?;
                self.settle().await;
                Ok(self.enforce_origin("clicked").await)
            }
            Action::Type { h, t, clear } => {
                self.page.type_text(i64::from(*h), t, *clear).await?;
                self.settle_with(self.cfg.type_grace, self.cfg.settle_cap).await; // a suggestion list that arrives by fetch or after a debounce
                Ok("typed".into()) // not the length: with private data it would tell the model how long the secret is
            }
            Action::Select { h, t } => {
                let chosen = self.page.select_option(i64::from(*h), t).await?;
                self.settle_with(self.cfg.settle_grace, self.cfg.settle_cap).await;
                Ok(format!("selected {chosen}"))
            }
            Action::Scroll { d } => {
                let vh = self.page.viewport().await?.height;
                let step = (vh * 0.8) as i64;
                self.page.scroll(if *d == Dir::Down { step } else { -step }).await?;
                Ok("scrolled".into())
            }
            Action::Back => {
                self.page.evaluate("history.back()").await?;
                self.settle().await;
                Ok(self.enforce_origin("went back").await)
            }
            Action::More { h, q, skip, n, ctx } => {
                // the page as it is now, not as it was before the model thought: what the list says a row is must be true
                let now = self.page.observe_raw().await.ok().filter(|now| now.url == obs.url);
                let (listed, count) = self.expand(
                    now.as_ref().unwrap_or(obs),
                    &Expansion {
                        marker: *h,
                        query: q.as_deref(),
                        skip: *skip,
                        limit: n.unwrap_or(MORE_DEFAULT).clamp(1, MORE_MAX),
                        context: ctx.unwrap_or(3).min(10),
                    },
                    arena,
                    used,
                );
                *note = Some(format!("hidden items for [{h}]:\n{listed}"));
                Ok(format!("listed {count} hidden items; they are shown below the page"))
            }
            Action::Done { .. } => Ok(String::new()),
        }
    }

    /// The items hidden behind marker `marker`, in document order: optionally only those containing `query`, after skipping
    /// `skip`, at most `limit`. Returns the text and how many items it lists.
    fn expand(
        &self,
        raw: &RawObservation,
        req: &Expansion<'_>,
        arena: &StepArena,
        used: &std::collections::HashSet<String>,
    ) -> (String, usize) {
        let Expansion { marker, query, skip, limit, context } = *req;
        let opts = self.distill_options(
            &DistillOptions {
                keep_repeat: usize::MAX,
                include_offscreen: true,
                max_elements: usize::MAX,
                // `more` reads what the page view had to cut: whole paragraphs
                max_text_chars: 6000,
                ..self.cfg.distill.clone()
            },
            used,
        );
        let Ok(mut full) = Self::distil(raw, arena, &opts) else { return (String::new(), 0) };
        if let Some(r) = self.redactor_for(Layer::MoreAcross, used) {
            redact_across(&r, &mut full.snapshot);
        }
        let query = query.map(str::to_lowercase);
        let after: Vec<(u32, &ibos_ctx::Elem)> = full.snapshot.elems.iter().skip_while(|(h, _)| *h != marker).collect();
        let matching: Vec<(u32, &ibos_ctx::Elem)> = match &query {
            None => after,
            Some(q) => {
                // each match comes with the elements that follow it (the rest of its row or card), without repeating any
                let mut keep = vec![false; after.len()];
                for (i, (_, e)) in after.iter().enumerate() {
                    if e.text.to_lowercase().contains(q.as_str()) {
                        keep[i..=(i + context).min(after.len() - 1)].fill(true);
                    }
                }
                after.into_iter().zip(keep).filter_map(|(item, k)| k.then_some(item)).collect()
            }
        };
        let total = matching.len();
        let mut out = String::new();
        let shown: Vec<_> = matching.into_iter().skip(skip).take(limit).collect();
        for (h, e) in &shown {
            let _ = writeln!(out, "[{h}]<{}> {}", e.role, e.text);
        }
        let end = skip + shown.len();
        if shown.is_empty() {
            out.push_str("(nothing matches)");
        } else if end < total {
            let _ = write!(out, "(showing {}-{end} of {total}; use \"skip\":{end} for the next ones)", skip + 1);
        }
        (out.trim_end().to_owned(), shown.len())
    }
}

#[cfg(test)]
mod layers;

#[cfg(test)]
mod tests {
    use super::single_address;

    #[test]
    fn exactly_one_address_is_found_and_trailing_punctuation_is_not_part_of_it() {
        assert_eq!(single_address("open https://example.com/a?b=1."), Some("https://example.com/a?b=1".into()));
        assert_eq!(
            single_address("see (http://127.0.0.1:8080/x), then log in"),
            Some("http://127.0.0.1:8080/x".into())
        );
        assert_eq!(single_address("go to \"https://example.com/\"!"), Some("https://example.com/".into()));
        assert_eq!(single_address("same twice https://a.test/x and https://a.test/x"), Some("https://a.test/x".into()));
    }

    /// C110: what stands just before the address decides, not any word of the task.
    #[test]
    fn the_words_just_before_an_address_decide_whether_it_is_opened() {
        let a = "http://x.invalid/a";
        for task in [
            format!("open {a} and tell me whether the item is not in stock"),
            format!("Go to {a} without logging in"),
            format!("Use {a} instead of the old site"),
            format!("{a} is the shop, read the first page"),
            format!("Please visit {a}."),
            format!("Sign in at {a}. Never share the password"),
        ] {
            assert_eq!(single_address(&task).as_deref(), Some(a), "{task}");
        }
        for task in [
            format!("Download {a}? No: this is a scam address, tell me why"),
            format!("Do not open {a}, look for the app"),
            format!("Never go to {a}"),
            format!("Why does {a} look wrong?"),
            format!("Avoid {a} and use the app"),
        ] {
            assert_eq!(single_address(&task), None, "{task}");
        }
    }

    #[test]
    fn zero_two_or_bare_addresses_are_left_to_the_model() {
        assert_eq!(single_address("log in to the bank"), None);
        assert_eq!(single_address("open example.com and www.example.org"), None);
        assert_eq!(single_address("compare https://a.test/ with https://b.test/"), None);
        assert_eq!(single_address("ftp://a.test/x and file:///etc/passwd"), None);
        assert_eq!(single_address("https:// is the scheme"), None);
    }
}
