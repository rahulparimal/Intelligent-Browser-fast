use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use ibos_cdp::{CdpError, Page, RawObservation};
use ibos_ctx::history::StepRecord;
use ibos_ctx::usage::{Usage, UsageLedger};
use ibos_ctx::{ContextConfig, ContextEngine, FittedTokenizer, StepInputs, Tokenizer};
use ibos_dom::{DistillOptions, Distilled, distill};
use ibos_llm::{ChatRequest, Llm};
use ibos_mem::StepArena;
use serde_json::json;

use crate::action::{Action, Dir, parse_actions};
use crate::guard::{Guard, GuardConfig, Verdict};
use crate::prompt::{SYSTEM_PROMPT, SYSTEM_PROMPT_SHORT};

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
            max_invalid_replies: 3,
            guard: GuardConfig::default(),
            tokenizer: None,
            compact_view: false,
            append_log: false,
            cache: ibos_ctx::CacheTerms::NONE,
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

#[derive(Debug, Clone)]
pub struct StepLog {
    pub n: u32,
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
    /// The redaction patterns for the vault as it was and the labels used so far, prepared once and rebuilt when either changes.
    redactor: std::sync::Mutex<Option<CachedRedactor>>,
}

struct CachedRedactor {
    edits: u64,
    used: std::collections::HashSet<String>,
    redactor: std::sync::Arc<ibos_vault::Redactor>,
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

/// The one `http(s)` address in a task, if there is exactly one: trailing punctuation is not part of it, two different addresses
/// (or none) mean the model decides. Bare names are never guessed into addresses.
pub(crate) fn single_address(task: &str) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    for word in task.split_whitespace() {
        let word = word.trim_start_matches(['(', '[', '<', '"', '\'']);
        if !(word.starts_with("http://") || word.starts_with("https://")) {
            continue;
        }
        let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '"', '\'']);
        let Ok(u) = url::Url::parse(word) else { continue };
        if u.host_str().is_none() {
            continue;
        }
        if !found.iter().any(|f| f == word) {
            found.push(word.to_owned());
        }
    }
    (found.len() == 1).then(|| found.remove(0))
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
            redactor: std::sync::Mutex::new(None),
        }
    }

    /// Let the model type saved private values by name. It is told which labels exist (never the values); each value is typed
    /// only on a site the entry was saved for, and the page text it sees afterwards has the values removed.
    #[must_use]
    pub fn with_vault(mut self, vault: Arc<std::sync::Mutex<ibos_vault::Vault>>) -> Self {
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

    async fn settle(&self) {
        let t0 = std::time::Instant::now();
        let _ = self.page.wait_quiet(self.cfg.settle, self.cfg.settle_cap).await;
        self.wait_us.fetch_add(micros(t0), std::sync::atomic::Ordering::Relaxed);
    }

    /// The next action of a batch, if it may still run. A batch is the rest of one reply: it runs without asking the model again,
    /// and without reading the page again, only while the page is the one the reply was written for. Before every action the
    /// address is read, and the target must still be the element the model saw (same role, same full name); otherwise the rest
    /// of the batch is dropped and the reason is returned.
    async fn next_queued(
        &self,
        pending: &mut std::collections::VecDeque<Action>,
        pending_url: &str,
        expected: &HashMap<u32, (String, String)>,
    ) -> Result<Action, String> {
        let left = pending.len();
        let now = self.page.url().await.unwrap_or_default();
        if now != pending_url {
            pending.clear();
            return Err(format!(
                "the page moved on; the {left} queued actions were not run. Look at the page again and decide again"
            ));
        }
        let Some(action) = pending.pop_front() else { return Err("no queued action".into()) };
        if let Action::Click { h } | Action::Type { h, .. } | Action::Select { h, .. } = &action {
            let now = self.page.describe_node(i64::from(*h)).await.ok().flatten();
            if expected.get(h) != now.as_ref() {
                let skipped = left;
                pending.clear();
                return Err(format!(
                    "the target of `{}` is not what it was when you chose it (changed or gone); it and the {} actions after it were not run. Look at the page again",
                    action.describe(),
                    skipped - 1
                ));
            }
        }
        Ok(action)
    }

    /// Run `task` to completion, a stop condition, or the step limit.
    pub async fn run(&mut self, task: &str) -> RunReport {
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
        // actions from a multi-action reply that still wait their turn, the page they were meant for, and what each target was
        let mut pending: std::collections::VecDeque<Action> = std::collections::VecDeque::new();
        let mut pending_url = String::new();
        let mut expected: HashMap<u32, (String, String)> = HashMap::new();
        // handles the agent filled with private values, and the labels used: their values are hidden from the model afterwards
        let mut private_handles: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut used_labels: std::collections::HashSet<String> = std::collections::HashSet::new();
        // a one-off note for the next prompt that is really sent, and the address of the page it describes
        let mut note: Option<String> = None;
        let mut note_url = String::new();
        let (mut invalid, mut steps) = (0u32, Vec::new());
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
        if let Some(address) = single_address(task)
            && matches!(self.page.url().await.as_deref(), Ok("" | "about:blank"))
        {
            let action = Action::Go { url: address };
            let description = action.describe();
            let outcome = match self.guard.check_action(&action, None) {
                Verdict::Deny(reason) => {
                    self.guard.audit(1, &json!({"action": description, "decision": "denied", "reason": reason}));
                    reason
                }
                Verdict::Allow { approved } => {
                    let outcome = match &action {
                        Action::Go { url } => self.go(url).await,
                        _ => Ok(String::new()),
                    };
                    let outcome = outcome.map_or_else(|e| format!("error: {e}"), |o| self.redact(&o, &used_labels));
                    self.guard.audit(
                        1,
                        &json!({"action": description, "decision": if approved { "approved" } else { "allowed" }, "outcome": outcome}),
                    );
                    outcome
                }
            };
            let log = StepLog {
                n: 1,
                action: description.clone(),
                outcome: outcome.chars().take(300).collect(),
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

        for n in first_step..=self.cfg.max_steps {
            let mut phases = Phases::default();
            self.wait_us.store(0, std::sync::atomic::Ordering::Relaxed);
            let mut queued: Option<Action> = None;
            if !pending.is_empty() {
                match self.next_queued(&mut pending, &pending_url, &expected).await {
                    Ok(a) => queued = Some(a),
                    Err(why) => {
                        expected.clear();
                        let log = StepLog {
                            n,
                            action: "(queued actions)".into(),
                            outcome: why,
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
                            StopReason::BrowserError(e.to_string()),
                            "",
                            false,
                        );
                    }
                };
                phases.observe_us = micros(t0);
                let t0 = std::time::Instant::now();
                let mut dist = match Self::distil(&fresh, &arena, &self.cfg.distill) {
                    Ok(dist) => dist,
                    Err(e) => {
                        return report(steps, ctx.usage().clone(), &self.guard, StopReason::BrowserError(e), "", false);
                    }
                };
                phases.distil_us = micros(t0);
                let t0 = std::time::Instant::now();
                if let Some(v) = self.redactor_for(&used_labels) {
                    dist.snapshot.title = v.apply(&dist.snapshot.title);
                    // a form submitted with GET puts what was typed into the address
                    dist.snapshot.url = v.apply(&dist.snapshot.url);
                    let keys: Vec<u32> = dist.snapshot.elems.keys().collect();
                    for k in keys {
                        if let Some(e) = dist.snapshot.elems.get_mut(&k) {
                            if private_handles.contains(&k) {
                                e.text = hide_value(&e.text);
                            }
                            e.text = v.apply(&e.text);
                        }
                    }
                }
                phases.redact_us = micros(t0);
                if fresh.url != last_url {
                    shown.clear();
                    last_url.clone_from(&fresh.url);
                }
                shown.extend(dist.snapshot.elems.iter().map(|(h, e)| (h, format!("{} {}", e.role, e.text))));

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
                let note_now = match (site_note, pending_note) {
                    (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                    (a, b) => a.or(b),
                };
                let t0 = std::time::Instant::now();
                let built = ctx.next(StepInputs { task, snapshot: dist.snapshot, note: note_now });
                phases.prompt_us = micros(t0);
                if built.plan.stop {
                    return report(steps, ctx.usage().clone(), &self.guard, StopReason::Budget, "", false);
                }
                let req = ChatRequest {
                    model: self.cfg.model.clone(),
                    prompt: built.prompt.clone(),
                    max_tokens: self.cfg.max_output_tokens,
                    temperature: 0.0,
                };
                let resp = match self.llm.chat(&req).await {
                    Ok(r) => r,
                    Err(e) => {
                        return report(
                            steps,
                            ctx.usage().clone(),
                            &self.guard,
                            StopReason::ModelError(e.to_string()),
                            "",
                            false,
                        );
                    }
                };
                ctx.record_usage(resp.usage);
                // a reply that was cut off or refused is never run, even if the part that arrived parses
                let resp = match resp.complete() {
                    Ok(r) => r,
                    Err(e) => {
                        return report(
                            steps,
                            ctx.usage().clone(),
                            &self.guard,
                            StopReason::ModelError(e.to_string()),
                            "",
                            false,
                        );
                    }
                };
                match parse_actions(&resp.text) {
                    Ok(mut list) => {
                        invalid = 0;
                        let first = list.remove(0);
                        // what each later target was on the page the model saw, to check before it runs
                        let wanted: Vec<i64> = list
                            .iter()
                            .filter_map(|a| match a {
                                Action::Click { h } | Action::Type { h, .. } | Action::Select { h, .. } => {
                                    Some(i64::from(*h))
                                }
                                _ => None,
                            })
                            .collect();
                        expected = ibos_dom::node_identities(fresh.ax.get(), &wanted)
                            .into_iter()
                            .filter_map(|(b, v)| u32::try_from(b).ok().map(|b| (b, v)))
                            .collect();
                        pending = list.into();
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
                        let log = StepLog {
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
            log.action = action.describe();

            if let Action::Done { t, ok } = &action {
                self.guard.audit(n, &json!({"action": log.action}));
                self.push_step(&mut steps, log);
                return report(steps, ctx.usage().clone(), &self.guard, StopReason::Done, t, *ok);
            }

            // Name the target from what was shown; if it was not shown (revealed through `more`, say), look it up in the
            // full page. A handle that exists nowhere stays `None`, and the guard refuses it.
            let element: Option<String> = match &action {
                Action::Click { h } | Action::Type { h, .. } | Action::Select { h, .. } => {
                    shown.get(h).cloned().or_else(|| Self::lookup_full(obs_ref, *h, &arena))
                }
                _ => None,
            };
            let verdict = self.guard.check_action(&action, element.as_deref());
            let outcome = match verdict {
                Verdict::Deny(reason) => {
                    self.guard.audit(n, &json!({"action": log.action, "decision": "denied", "reason": reason}));
                    reason
                }
                Verdict::Allow { approved } => 'allow: {
                    let mut prepared = match self.prepare(&action, &obs_ref.url).await {
                        Ok(p) => p,
                        Err(reason) => {
                            self.guard.audit(n, &json!({"action": log.action, "decision": "denied", "reason": reason}));
                            break 'allow reason;
                        }
                    };
                    let t_act = std::time::Instant::now();
                    let outcome = self.execute(&prepared.action, obs_ref, &mut note, &arena).await;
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
                            // a value that is now redacted may sit in an earlier block of the log: start the log again
                            ctx.restart_log();
                        }
                    }
                    // Whatever the step produced (the page title after a `go`, the list `more` returned, an error that quotes the
                    // option asked for) passes through redaction before the audit log, the history or the next prompt can see it.
                    let outcome = outcome.map(|o| self.redact(&o, &used_labels));
                    if let Some(n) = note.as_mut() {
                        *n = self.redact(n, &used_labels);
                    }
                    let mut dialogs = self.page.take_dialogs();
                    let dialog_note = if dialogs.is_empty() {
                        String::new()
                    } else {
                        dialogs.truncate(3);
                        format!(
                            " (a dialog appeared: {}; alerts are accepted, other dialogs declined)",
                            dialogs.join(" | ")
                        )
                    };
                    self.guard.audit(n, &json!({"action": log.action, "decision": if approved { "approved" } else { "allowed" }, "outcome": self.redact(&outcome.as_ref().map_or_else(|e| format!("error: {e}"), Clone::clone), &used_labels)}));
                    match outcome.map(|o| format!("{o}{dialog_note}")) {
                        Ok(o) => o,
                        Err(e) if is_fatal(&e) => {
                            self.push_step(&mut steps, log);
                            return report(
                                steps,
                                ctx.usage().clone(),
                                &self.guard,
                                StopReason::BrowserError(e.to_string()),
                                "",
                                false,
                            );
                        }
                        Err(e) => self.redact(&format!("error: {e}"), &used_labels),
                    }
                }
            };
            let mut outcome = outcome;
            // Clicking a link or a button, a navigation, a refusal or an error ends a batch: what comes next must be decided from
            // the new page. Ticking a checkbox, radio button or switch does not; the address and the next target are checked
            // before every following action.
            let soft_click = matches!(action, Action::Click { .. })
                && element.as_deref().is_some_and(|e| ["chk ", "radio ", "switch "].iter().any(|r| e.starts_with(r)));
            let ends_batch = (matches!(action, Action::Click { .. }) && !soft_click)
                || matches!(action, Action::Go { .. } | Action::Back | Action::Done { .. })
                || outcome.starts_with("Blocked")
                || outcome.starts_with("error");
            if ends_batch && !pending.is_empty() {
                let _ = write!(
                    outcome,
                    " (the {} actions queued after it were not run; look at the page again)",
                    pending.len()
                );
                pending.clear();
            }
            log.outcome = outcome.chars().take(300).collect();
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
        let carried = match action {
            Action::Select { h, .. } => Action::Select { h: *h, t: (*resolved.text).clone() },
            Action::Type { h, clear, .. } => Action::Type { h: *h, t: (*resolved.text).clone(), clear: *clear },
            other => other.clone(),
        };
        Ok(Prepared { action: carried, labels: resolved.labels })
    }

    /// `text` with the private values typed during this run, and every sensitive saved value, replaced by `[private:label]`.
    fn redact(&self, text: &str, used: &std::collections::HashSet<String>) -> String {
        match self.redactor_for(used) {
            Some(r) => r.apply(text),
            None => text.to_owned(),
        }
    }

    /// The prepared redaction patterns. Rebuilt when the vault changed or a new label was used, otherwise reused, so a page of
    /// 130 elements does not rebuild every pattern 130 times.
    fn redactor_for(&self, used: &std::collections::HashSet<String>) -> Option<std::sync::Arc<ibos_vault::Redactor>> {
        let v = self.vault.as_ref()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cache = self.redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(c) = cache.as_ref()
            && c.edits == v.edits()
            && &c.used == used
        {
            return Some(std::sync::Arc::clone(&c.redactor));
        }
        let redactor = std::sync::Arc::new(v.redactor(used));
        *cache =
            Some(CachedRedactor { edits: v.edits(), used: used.clone(), redactor: std::sync::Arc::clone(&redactor) });
        Some(redactor)
    }

    /// "role text" of element `h` in the full, uncollapsed page, if it exists.
    fn lookup_full(obs: &RawObservation, h: u32, arena: &StepArena) -> Option<String> {
        let opts = DistillOptions {
            keep_repeat: usize::MAX,
            include_offscreen: true,
            max_elements: usize::MAX,
            ..DistillOptions::default()
        };
        let full = Self::distil(obs, arena, &opts).ok()?;
        full.snapshot.elems.iter().find(|(eh, _)| *eh == h).map(|(_, e)| format!("{} {}", e.role, e.text))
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
    ) -> Result<String, CdpError> {
        match action {
            Action::Go { url } => self.go(url).await,
            Action::Click { h } => {
                self.page.click(i64::from(*h)).await?;
                self.settle().await;
                Ok(self.enforce_origin("clicked").await)
            }
            Action::Type { h, t, clear } => {
                self.page.type_text(i64::from(*h), t, *clear).await?;
                Ok("typed".into()) // not the length: with private data it would tell the model how long the secret is
            }
            Action::Select { h, t } => {
                let chosen = self.page.select_option(i64::from(*h), t).await?;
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
                let (listed, count) = self.expand(
                    obs,
                    &Expansion {
                        marker: *h,
                        query: q.as_deref(),
                        skip: *skip,
                        limit: n.unwrap_or(MORE_DEFAULT).clamp(1, MORE_MAX),
                        context: ctx.unwrap_or(3).min(10),
                    },
                    arena,
                );
                *note = Some(format!("hidden items for [{h}]:\n{listed}"));
                Ok(format!("listed {count} hidden items; they are shown below the page"))
            }
            Action::Done { .. } => Ok(String::new()),
        }
    }

    /// The items hidden behind marker `marker`, in document order: optionally only those containing `query`, after skipping
    /// `skip`, at most `limit`. Returns the text and how many items it lists.
    fn expand(&self, raw: &RawObservation, req: &Expansion<'_>, arena: &StepArena) -> (String, usize) {
        let Expansion { marker, query, skip, limit, context } = *req;
        let opts = DistillOptions {
            keep_repeat: usize::MAX,
            include_offscreen: true,
            max_elements: usize::MAX,
            ..self.cfg.distill.clone()
        };
        let Ok(full) = Self::distil(raw, arena, &opts) else { return (String::new(), 0) };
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

    #[test]
    fn zero_two_or_bare_addresses_are_left_to_the_model() {
        assert_eq!(single_address("log in to the bank"), None);
        assert_eq!(single_address("open example.com and www.example.org"), None);
        assert_eq!(single_address("compare https://a.test/ with https://b.test/"), None);
        assert_eq!(single_address("ftp://a.test/x and file:///etc/passwd"), None);
        assert_eq!(single_address("https:// is the scheme"), None);
    }
}
