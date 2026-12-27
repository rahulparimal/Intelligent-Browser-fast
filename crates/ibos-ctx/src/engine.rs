//! [`ContextEngine`]: per-task orchestration of observation diffing, history, budgets and prompt assembly.

use std::sync::Arc;

use crate::artifact::ArtifactStore;
use crate::governor::{Governor, Level, Plan};
use crate::history::{History, StepRecord};
use crate::log::{CacheTerms, append_is_cheaper, diff};
use crate::observe::{
    Observation, RunEnd, Snapshot, ViewRow, doc_view, observe, on_screen, render_compact, render_full, same_screen,
    screen_rows, write_ranges,
};
use crate::prompt::{CachePlan, Parts, Prompt, assemble};
use crate::tokens::{Tokenizer, truncate_to_tokens};
use crate::usage::{Usage, UsageLedger};

/// Static configuration for one task.
#[derive(Debug, Clone)]
pub struct ContextConfig {
    pub system: String,
    pub tools: String,
    pub skills: String,
    /// Total token budget for the task (prompt + completion across all calls).
    pub token_budget: u64,
    /// Raw history steps kept in the prompt at full level.
    pub raw_history_steps: usize,
    /// Send only what changed since the previous step.
    ///
    /// **Only valid when the model keeps the earlier page in context** (an append-only conversation). Each prompt built here is
    /// stateless, so a delta would reference elements the model can no longer see. The default is `false`: the full distilled
    /// page every step, plus a one-line hint when nothing changed.
    pub deltas: bool,
    /// With `deltas`, force a full page observation every N steps.
    pub full_refresh_every: u32,
    /// Write the page with `render_compact` (no handles on passive text, merged names, folded options) instead of one line per
    /// element. Ignored with `deltas`.
    pub compact_view: bool,
    /// Keep the prompt as an append-only log (one block per step) when the provider's cache makes that cheaper. Needs `compact_view`.
    /// Without a cache discount in `cache` the log restarts at every step, which is the stateless prompt.
    pub append_log: bool,
    /// What cached prompt text costs at the provider.
    pub cache: CacheTerms,
    /// Cap on the observation section.
    pub max_observation_tokens: usize,
    /// Cap on the rolling summary.
    pub max_summary_tokens: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            system: String::new(),
            tools: String::new(),
            skills: String::new(),
            token_budget: 200_000,
            raw_history_steps: 4,
            deltas: false,
            full_refresh_every: 8,
            compact_view: false,
            append_log: false,
            cache: CacheTerms::NONE,
            max_observation_tokens: 3000,
            max_summary_tokens: 400,
        }
    }
}

/// Per-step input.
#[derive(Debug, Clone)]
pub struct StepInputs<'a> {
    pub task: &'a str,
    pub snapshot: Snapshot,
    /// One-off extra context for this step only (for example the result of expanding a collapsed list). It is shown after the
    /// observation, counted against the observation cap, and not remembered.
    pub note: Option<String>,
}

/// A prompt ready to send, with the numbers that explain it.
#[derive(Debug, Clone)]
pub struct Built {
    pub prompt: Prompt,
    pub plan: Plan,
    pub observation_was_delta: bool,
    pub prefix_tokens: usize,
    pub task_tokens: usize,
    pub tail_tokens: usize,
}

impl Built {
    pub fn total_tokens(&self) -> usize {
        self.prefix_tokens + self.task_tokens + self.tail_tokens
    }
}

/// What a [`JointCheck`] compares: the prompt if the log grows by a block, and the prompt if it starts again.
#[derive(Debug)]
pub struct Joint<'a> {
    /// The text of every line of the page the log would hold, in the order the model was sent them.
    pub shown: &'a [String],
    /// Every line of the log with the new block (the history and notes in it too), and the lines of `shown`.
    pub grown: &'a [&'a str],
    /// The same for a log that starts again from the page as it is now.
    pub restarted: &'a [&'a str],
}

/// Says whether the grown log would hold a private value taken together that no single line holds (a value a page shows in pieces),
/// and that a log which starts again would not hold, or not as plainly.
pub type JointCheck = Arc<dyn Fn(&Joint<'_>) -> bool + Send + Sync>;

/// Owns all per-task context state.
pub struct ContextEngine {
    cfg: ContextConfig,
    tok: Arc<dyn Tokenizer>,
    history: History,
    governor: Governor,
    prev: Option<Snapshot>,
    steps_since_full: u32,
    usage: UsageLedger,
    artifacts: ArtifactStore,
    log: Option<LogState>,
    /// The handles of everything the current log has shown the model (on screen or since scrolled past). They are listed again, as
    /// `off`, when they are outside the viewport. Handles only: no text is kept here.
    known: Arc<std::collections::HashSet<u32>>,
    restart_log: bool,
    joint: Option<JointCheck>,
}

/// The blocks the model has been sent, and the page as they leave it.
struct LogState {
    prefix: String,
    task_block: String,
    blocks: Vec<String>,
    block_tokens: Vec<usize>,
    rows: Vec<ViewRow>,
    url: String,
    title: String,
    last_n: u32,
    appended: usize,
    /// The first block was cut at the observation cap: part of `rows` was never sent, so nothing may be appended to it.
    cut: bool,
    /// The first and last handle on screen and how much lies below, as the model was last told.
    screen: Screen,
    /// The notations a block of this log has explained already (`NOTE_*`): each is explained the first time it is used.
    explained: u8,
    /// The text of every line this log has written, in the order the model was sent them (a line that was replaced since is here
    /// too: the model can still read it in an earlier block).
    shown: Vec<String>,
}

/// The words of a line of the view that the page wrote: without the handle and the role of a line the model can act on, and without
/// the mark of a heading, an image or a quoted line.
fn piece(r: &ViewRow) -> String {
    let t = r.text.as_str();
    if r.key.is_some() {
        let mut w = t.splitn(3, ' ');
        return w.nth(2).unwrap_or("").to_owned();
    }
    for mark in ["# ", "- ", "img "] {
        if let Some(rest) = t.strip_prefix(mark) {
            return rest.to_owned();
        }
    }
    t.to_owned()
}

/// Where the viewport is on the cumulative page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Screen {
    /// Every run of lines that is in view (a header, a footer and what lies between them are not one run).
    ranges: Vec<(RunEnd, RunEnd)>,
    below: u32,
}

/// The notations of a block, for the one line that says what each means.
const NOTE_CHANGED: u8 = 1;
const NOTE_REGION: u8 = 2;
const NOTE_ADDED: u8 = 4;
const NOTE_SCREEN: u8 = 8;

/// A log restarts after this many appended blocks, or when its blocks add up to this many tokens.
const MAX_APPENDED_BLOCKS: usize = 24;
const MAX_LOG_TOKENS: usize = 12_000;

impl std::fmt::Debug for ContextEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextEngine")
            .field("tokenizer", &self.tok.name())
            .field("level", &self.governor.level())
            .field("history_len", &self.history.len())
            .finish_non_exhaustive()
    }
}

impl ContextEngine {
    pub fn new(cfg: ContextConfig, tok: Arc<dyn Tokenizer>) -> Self {
        let governor = Governor::new(cfg.token_budget, cfg.raw_history_steps);
        let history = History::new(cfg.raw_history_steps.max(1) * 8);
        Self {
            cfg,
            tok,
            history,
            governor,
            prev: None,
            steps_since_full: 0,
            usage: UsageLedger::default(),
            artifacts: ArtifactStore::new(),
            log: None,
            known: Arc::default(),
            restart_log: false,
            joint: None,
        }
    }

    /// Everything the model has been shown in the current log. The distiller lists these when they are outside the viewport.
    pub fn known(&self) -> Arc<std::collections::HashSet<u32>> {
        Arc::clone(&self.known)
    }

    /// Build the prompt for the next model call. The snapshot becomes the baseline for the next delta.
    pub fn next(&mut self, input: StepInputs<'_>) -> Built {
        let plan = self.governor.plan();
        let obs = if self.cfg.deltas {
            let force_full = self.steps_since_full >= self.cfg.full_refresh_every;
            if force_full {
                Observation::Full(render_full(&input.snapshot))
            } else {
                observe(self.prev.as_ref(), &input.snapshot)
            }
        } else {
            let unchanged = self.prev.as_ref().is_some_and(|p| same_screen(p, &input.snapshot));
            let full =
                if self.cfg.compact_view { render_compact(&input.snapshot) } else { render_full(&input.snapshot) };
            Observation::Full(if unchanged { format!("page unchanged since your last action\n{full}") } else { full })
        };
        self.steps_since_full = if obs.is_delta() { self.steps_since_full + 1 } else { 0 };
        let mut observation = obs.text().to_owned();
        if let Some(note) = input.note.as_deref().filter(|n| !n.is_empty()) {
            observation.push('\n');
            observation.push_str(note);
        }
        let full_observation = observation;
        let observation = truncate_to_tokens(&full_observation, self.cfg.max_observation_tokens, self.tok.as_ref());
        // a page cut at the cap leaves rows the model never saw: a log built on it could point at them
        let cut = observation != full_observation;
        let history = self.history.render(
            plan.raw_history_steps,
            plan.include_summary,
            self.cfg.max_summary_tokens,
            self.tok.as_ref(),
        );
        let ledger = self.history.ledger.render();
        let mut prompt = assemble(&Parts {
            system: &self.cfg.system,
            tools: &self.cfg.tools,
            skills: &self.cfg.skills,
            task: input.task,
            ledger: &ledger,
            history: &history,
            observation: &observation,
        });
        let mut was_delta = obs.is_delta();
        if self.cfg.append_log && self.cfg.compact_view && !self.cfg.deltas {
            // the log grows by one block (everything before it is what the model was sent last time), or starts again
            was_delta = self.append_or_restart(&input, &prompt, cut);
            if let Some(log) = &self.log {
                prompt.tail = log.blocks.join("\n");
                prompt.blocks.clone_from(&log.blocks);
            }
        }
        let prefix_tokens = self.tok.count(&prompt.prefix);
        let task_tokens = self.tok.count(&prompt.task_block);
        if let Some(log) =
            self.log.as_mut().filter(|_| self.cfg.append_log && self.cfg.compact_view && !self.cfg.deltas)
        {
            while log.block_tokens.len() < log.blocks.len() {
                log.block_tokens.push(self.tok.count(&log.blocks[log.block_tokens.len()]));
            }
            prompt.cache = CachePlan {
                marked_blocks: 2,
                min_prefix_tokens: self.cfg.cache.min_prefix.unwrap_or(0),
                prefix_tokens,
                task_tokens,
                block_tokens: log.block_tokens.clone(),
            };
        }
        self.prev = Some(input.snapshot);
        Built {
            plan,
            observation_was_delta: was_delta,
            prefix_tokens,
            task_tokens,
            tail_tokens: self.tok.count(&prompt.tail),
            prompt,
        }
    }

    /// From now on the log starts again rather than append a block whose lines, read after the lines it has written already, hold a
    /// value that no single line holds. `None` switches the check off.
    pub fn set_joint_check(&mut self, check: Option<JointCheck>) {
        self.joint = check;
    }

    /// Ask for the next prompt to start a new log (a new private label was used, so no earlier block may be sent again).
    pub fn restart_log(&mut self) {
        self.restart_log = true;
    }

    /// Decide between appending a block and starting a new log (whose first block is the stateless tail in `prompt`). `true` if a
    /// block was appended.
    ///
    /// The log describes a cumulative page: every line shown since the log started that is still in the document, in document
    /// order, whether it is on screen or not. Scrolling adds lines and says where the viewport is; it removes none.
    fn append_or_restart(&mut self, input: &StepInputs<'_>, prompt: &Prompt, cut: bool) -> bool {
        let snap = &input.snapshot;
        let (rows, seen) = doc_view(snap);
        let screen = Screen { ranges: on_screen(&rows, &seen), below: snap.more_below };
        let restart_block = |this: &mut Self| {
            this.restart_log = false;
            // a new log starts from what is on screen
            let rows = screen_rows(snap);
            let shown: Vec<String> = rows.iter().map(piece).collect();
            this.known = Arc::new(snap.elems.iter().filter(|(_, e)| !e.off).map(|(h, _)| h).collect());
            let block = prompt.tail.clone();
            let tokens = this.tok.count(&block);
            this.log = Some(LogState {
                prefix: prompt.prefix.clone(),
                task_block: prompt.task_block.clone(),
                blocks: vec![block],
                block_tokens: vec![tokens],
                rows,
                url: snap.url.clone(),
                title: snap.title.clone(),
                last_n: this.history.last_n(),
                appended: 0,
                cut,
                screen: screen.clone(),
                explained: 0,
                shown,
            });
            false
        };
        let Some(log) = self.log.as_ref().filter(|_| !self.restart_log) else { return restart_block(self) };
        if log.url != snap.url
            || log.title != snap.title
            || log.prefix != prompt.prefix
            || log.task_block != prompt.task_block
            || log.cut
            || cut
            || log.appended >= MAX_APPENDED_BLOCKS
            || log.block_tokens.iter().sum::<usize>() >= MAX_LOG_TOKENS
        {
            return restart_block(self);
        }
        let Some(delta) = diff(&log.rows, &rows) else { return restart_block(self) };
        let fresh: Vec<String> = delta
            .changed
            .iter()
            .chain(delta.regions.iter().flat_map(|r| r.lines.iter()))
            .chain(delta.added.iter())
            .map(piece)
            .collect();
        let mut block = self.history.lines_after(log.last_n).join("\n");
        if !block.is_empty() {
            block.push('\n');
        }
        let moved = screen != log.screen;
        let mut explained_now = 0;
        if delta.is_empty() && !moved {
            block.push_str("page unchanged since your last action");
        } else {
            // each notation is explained when it is first used in this log (a small page pays for the one it needs)
            let used = (u8::from(!delta.changed.is_empty()) * NOTE_CHANGED)
                | (u8::from(!delta.regions.is_empty()) * NOTE_REGION)
                | (u8::from(!delta.added.is_empty()) * NOTE_ADDED)
                | (u8::from(moved) * NOTE_SCREEN);
            let new = used & !log.explained;
            let mut words: Vec<&str> = Vec::new();
            for (bit, text) in [
                (NOTE_CHANGED, "@=: these lines changed where they stand"),
                (NOTE_REGION, "@A..B: the lines between handle A and handle B are now these"),
                (NOTE_ADDED, "@+: added after the last line"),
                (NOTE_SCREEN, "on screen: first..last line of each part in view; lines scrolled off stay valid"),
            ] {
                if new & bit != 0 {
                    words.push(text);
                }
            }
            block.push_str("page changed");
            if !words.is_empty() {
                block.push_str(" (");
                block.push_str(&words.join("; "));
                block.push(')');
            }
            block.push('\n');
            explained_now = used;
            block.push_str(&delta.render());
            if moved {
                use std::fmt::Write as _;
                let _ = write!(block, "on screen: {}", write_ranges(&screen.ranges));
                let _ = write!(block, " (+{} more below)", screen.below);
            }
        }
        let block = block.trim_end().to_owned();
        let note = input.note.as_deref().filter(|n| !n.is_empty());
        let block = match note {
            Some(n) => format!("{block}\n{n}"),
            None => block,
        };
        let (fixed, logged) =
            (self.tok.count(&log.prefix) + self.tok.count(&log.task_block), log.block_tokens.iter().sum::<usize>());
        let (delta_tokens, full_tokens) = (self.tok.count(&block), self.tok.count(&prompt.tail));
        if !append_is_cheaper(&self.cfg.cache, fixed, logged, delta_tokens, full_tokens) {
            return restart_block(self);
        }
        if let Some(joint) = &self.joint {
            let shown = [log.shown.as_slice(), fresh.as_slice()].concat();
            let grown: Vec<&str> = log
                .blocks
                .iter()
                .chain([&block])
                .flat_map(|b| b.lines())
                .chain(shown.iter().map(String::as_str))
                .collect();
            let now: Vec<String> = screen_rows(snap).iter().map(piece).collect();
            let restarted: Vec<&str> = prompt.tail.lines().chain(now.iter().map(String::as_str)).collect();
            if joint(&Joint { shown: &shown, grown: &grown, restarted: &restarted }) {
                return restart_block(self);
            }
        }
        let last_n = self.history.last_n();
        if let Some(log) = self.log.as_mut() {
            log.explained |= explained_now;
            log.block_tokens.push(delta_tokens);
            log.blocks.push(block);
            log.shown.extend(fresh);
            log.rows = rows;
            log.screen = screen;
            self.known = Arc::new(snap.elems.keys().collect());
            log.appended += 1;
            log.last_n = last_n;
        }
        true
    }

    /// Rewrite the history lines already kept (and start a new log): a value that became private after they were written is removed
    /// from them. The next prompt is built from the rewritten lines.
    pub fn redact_history(&mut self, f: &dyn Fn(&str) -> String) {
        self.history.map_text(f);
        // the page of the log was written before the value was used: drop it, and what it remembered, now
        self.log = None;
        self.known = Arc::default();
        self.restart_log = true;
    }

    pub fn record_step(&mut self, step: StepRecord) {
        self.history.push(step);
    }

    pub fn ledger_mut(&mut self) -> &mut crate::history::FactsLedger {
        &mut self.history.ledger
    }

    /// Record provider-reported usage; it counts against the task budget.
    pub fn record_usage(&mut self, u: Usage) {
        self.usage.add(u);
        self.governor.record(u.weighted(&self.cfg.cache));
    }

    /// As [`ContextEngine::record_usage`], and the usage is also kept under the name of the model that was called.
    pub fn record_usage_for(&mut self, model: &str, u: Usage) {
        self.usage.add_for(model, u);
        self.governor.record(u.weighted(&self.cfg.cache));
    }

    pub fn level(&self) -> Level {
        self.governor.level()
    }

    pub fn usage(&self) -> &UsageLedger {
        &self.usage
    }

    pub fn artifacts_mut(&mut self) -> &mut ArtifactStore {
        &mut self.artifacts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Elem;
    use crate::tokens::ApproxTokenizer;

    fn snap(url: &str, n: u32, extra: Option<&str>) -> Snapshot {
        let mut s = Snapshot { url: url.into(), title: "T".into(), ..Snapshot::default() };
        for i in 1..=n {
            s.elems.insert(i, Elem::new("a", format!("link number {i} to some destination page")));
        }
        if let Some(x) = extra {
            s.elems.insert(n + 1, Elem::new("div", x));
        }
        s
    }

    fn engine(budget: u64) -> ContextEngine {
        ContextEngine::new(
            ContextConfig {
                system: "SYSTEM ".repeat(200),
                tools: "TOOLS".into(),
                token_budget: budget,
                ..ContextConfig::default()
            },
            Arc::new(ApproxTokenizer),
        )
    }

    #[test]
    fn full_then_deltas_then_full_after_navigation_and_periodic_refresh() {
        let mut e = ContextEngine::new(
            ContextConfig { deltas: true, full_refresh_every: 3, ..ContextConfig::default() },
            Arc::new(ApproxTokenizer),
        );
        let kinds: Vec<bool> = [
            snap("u1", 30, None),
            snap("u1", 30, Some("Welcome")),
            snap("u1", 30, Some("Welcome")),
            snap("u1", 30, Some("Welcome")),
            snap("u1", 30, Some("Welcome")),
            snap("u2", 5, None),
        ]
        .into_iter()
        .map(|s| e.next(StepInputs { task: "t", snapshot: s, note: None }).observation_was_delta)
        .collect();
        // full, delta, delta, delta, then forced full (3 deltas since the last full), then full (navigation)
        assert_eq!(kinds, [false, true, true, true, false, false]);
    }

    #[test]
    fn prefix_and_task_block_never_change_and_tail_shrinks_with_deltas() {
        let mut e = ContextEngine::new(
            ContextConfig {
                system: "SYSTEM ".repeat(200),
                tools: "TOOLS".into(),
                token_budget: 1_000_000,
                deltas: true,
                ..ContextConfig::default()
            },
            Arc::new(ApproxTokenizer),
        );
        let a = e.next(StepInputs { task: "log in", snapshot: snap("u", 60, None), note: None });
        e.record_step(StepRecord { n: 1, action: "click 1".into(), outcome: "ok".into() });
        let b = e.next(StepInputs { task: "log in", snapshot: snap("u", 60, Some("Welcome")), note: None });
        assert_eq!(a.prompt.prefix, b.prompt.prefix);
        assert_eq!(a.prompt.task_block, b.prompt.task_block);
        assert!(
            b.observation_was_delta && b.tail_tokens < a.tail_tokens / 4,
            "delta tail {} vs full {}",
            b.tail_tokens,
            a.tail_tokens
        );
        assert!(a.prefix_tokens > 300 && a.total_tokens() == a.prefix_tokens + a.task_tokens + a.tail_tokens);
    }

    #[test]
    fn default_mode_sends_the_full_page_every_step_with_an_unchanged_hint() {
        let mut e = engine(1_000_000);
        let a = e.next(StepInputs { task: "t", snapshot: snap("u", 20, None), note: None });
        let b = e.next(StepInputs { task: "t", snapshot: snap("u", 20, None), note: None });
        let c = e.next(StepInputs { task: "t", snapshot: snap("u", 20, Some("Welcome")), note: None });
        assert!(
            !a.observation_was_delta && !b.observation_was_delta && !c.observation_was_delta,
            "a stateless prompt never gets a delta"
        );
        assert!(!a.prompt.tail.contains("unchanged"));
        assert!(
            b.prompt.tail.contains("page unchanged since your last action") && b.prompt.tail.contains("link number 20"),
            "the hint comes with the whole page"
        );
        assert!(
            c.prompt.tail.contains("Welcome")
                && c.prompt.tail.contains("link number 1 ")
                && !c.prompt.tail.contains("unchanged")
        );
    }

    #[test]
    fn budget_pressure_degrades_the_plan_and_finally_stops() {
        let mut e = engine(1000);
        assert_eq!(e.next(StepInputs { task: "t", snapshot: snap("u", 3, None), note: None }).plan.level, Level::Full);
        e.record_usage(Usage { prompt: 500, completion: 10, cached_prompt: 0, cache_write: 0 });
        assert_eq!(e.level(), Level::NoScreenshots);
        e.record_usage(Usage { prompt: 200, completion: 10, cached_prompt: 100, cache_write: 0 });
        assert_eq!(
            e.next(StepInputs { task: "t", snapshot: snap("u", 3, None), note: None }).plan.level,
            Level::CompactHistory
        );
        e.record_usage(Usage { prompt: 400, completion: 0, cached_prompt: 0, cache_write: 0 });
        assert!(e.next(StepInputs { task: "t", snapshot: snap("u", 3, None), note: None }).plan.stop);
        assert!(e.usage().cache_hit_rate() > 0.0 && e.usage().calls() == 3);
    }

    #[test]
    fn observation_is_capped_by_tokens() {
        let mut e = ContextEngine::new(
            ContextConfig { max_observation_tokens: 50, ..ContextConfig::default() },
            Arc::new(ApproxTokenizer),
        );
        let b = e.next(StepInputs { task: "t", snapshot: snap("u", 500, None), note: None });
        assert!(b.tail_tokens < 120 && b.prompt.tail.contains("tokens omitted"));
    }

    #[test]
    fn a_note_is_shown_once_and_not_remembered() {
        let mut e = engine(1_000_000);
        let with =
            e.next(StepInputs { task: "t", snapshot: snap("u", 3, None), note: Some("EXPANDED: items 7-9".into()) });
        assert!(with.prompt.tail.contains("EXPANDED: items 7-9"));
        let without = e.next(StepInputs { task: "t", snapshot: snap("u", 3, None), note: None });
        assert!(
            !without.prompt.tail.contains("EXPANDED")
                && !without.prompt.task_block.contains("EXPANDED")
                && !without.prompt.prefix.contains("EXPANDED")
        );
    }

    #[test]
    fn debug_does_not_dump_state() {
        assert!(format!("{:?}", engine(10)).contains("ContextEngine"));
    }

    fn log_engine(cache: CacheTerms) -> ContextEngine {
        ContextEngine::new(
            ContextConfig {
                system: "SYSTEM ".repeat(200),
                token_budget: 1_000_000,
                compact_view: true,
                append_log: true,
                cache,
                ..ContextConfig::default()
            },
            Arc::new(ApproxTokenizer),
        )
    }

    const CLAUDE: CacheTerms = CacheTerms { min_prefix: Some(512), read: 0.05, write: 1.25 };

    fn step(e: &mut ContextEngine, n: u32, s: Snapshot) -> Built {
        let b = e.next(StepInputs { task: "t", snapshot: s, note: None });
        e.record_step(StepRecord { n, action: format!("click {n}"), outcome: "clicked".into() });
        b
    }

    #[test]
    fn without_a_cache_discount_the_log_restarts_every_step_and_is_the_stateless_prompt() {
        let mut log = log_engine(CacheTerms::NONE);
        let mut plain = ContextEngine::new(
            ContextConfig {
                system: "SYSTEM ".repeat(200),
                token_budget: 1_000_000,
                compact_view: true,
                ..ContextConfig::default()
            },
            Arc::new(ApproxTokenizer),
        );
        for n in 1..=4 {
            let s = snap("u", 60, (n % 2 == 0).then_some("changed"));
            let (a, b) = (step(&mut log, n, s.clone()), step(&mut plain, n, s));
            assert_eq!(a.prompt.tail, b.prompt.tail, "step {n}");
            assert_eq!(a.total_tokens(), b.total_tokens());
            assert_eq!(a.prompt.blocks.len(), 1, "one block: the whole stateless tail");
        }
    }

    #[test]
    fn with_a_discount_blocks_are_appended_and_earlier_ones_never_change() {
        let mut e = log_engine(CLAUDE);
        let a = step(&mut e, 1, snap("u", 60, None));
        let b = step(&mut e, 2, snap("u", 60, Some("Welcome")));
        let c = step(&mut e, 3, snap("u", 60, Some("Welcome back")));
        assert_eq!(a.prompt.blocks.len(), 1);
        assert_eq!((b.prompt.blocks.len(), c.prompt.blocks.len()), (2, 3));
        assert_eq!(b.prompt.blocks[0], a.prompt.blocks[0], "the first block is byte-identical");
        assert_eq!(c.prompt.blocks[..2], b.prompt.blocks[..], "so are all earlier blocks");
        assert!(b.prompt.blocks[1].starts_with("1. click 1 -> clicked\n"), "{}", b.prompt.blocks[1]);
        assert!(b.prompt.blocks[1].contains("Welcome"));
        assert!(
            b.tail_tokens > a.tail_tokens,
            "appending sends more raw tokens, and pays only because they are cached"
        );
        assert_eq!(c.prompt.tail, c.prompt.blocks.join("\n"));
        assert_eq!(c.prompt.cache.marked_blocks, 2);
    }

    #[test]
    fn the_log_restarts_on_a_new_address_a_new_private_label_and_after_24_blocks() {
        let mut e = log_engine(CLAUDE);
        step(&mut e, 1, snap("u", 60, None));
        assert_eq!(step(&mut e, 2, snap("u2", 60, None)).prompt.blocks.len(), 1, "new address");
        assert_eq!(step(&mut e, 3, snap("u2", 60, Some("a"))).prompt.blocks.len(), 2);
        e.restart_log();
        let b = step(&mut e, 4, snap("u2", 60, Some("b")));
        assert_eq!(b.prompt.blocks.len(), 1, "a private label was used: no earlier block is sent again");
        assert!(!b.prompt.tail.contains("page changed"));
        for n in 5..=28 {
            let want = (n - 4) as usize + 1;
            let got = step(&mut e, n, snap("u2", 60, Some(&format!("v{n}")))).prompt.blocks.len();
            assert_eq!(got, want, "step {n}");
        }
        assert_eq!(step(&mut e, 29, snap("u2", 60, Some("v29"))).prompt.blocks.len(), 1, "after 24 appended blocks");
    }

    #[test]
    fn a_block_that_completes_a_value_with_the_lines_the_log_has_written_starts_the_log_again() {
        let both = |j: &Joint<'_>| j.shown.iter().any(|x| x == "piece one") && j.shown.iter().any(|x| x == "piece two");
        let mut e = log_engine(CLAUDE);
        e.set_joint_check(Some(Arc::new(both)));
        step(&mut e, 1, snap("u", 60, Some("piece one")));
        let b = step(&mut e, 2, snap("u", 60, Some("piece two")));
        assert_eq!(b.prompt.blocks.len(), 1, "the second piece would sit in a block next to the first");
        assert!(!b.prompt.tail.contains("piece one"));
        // without the check the same two steps append
        let mut e = log_engine(CLAUDE);
        step(&mut e, 1, snap("u", 60, Some("piece one")));
        assert_eq!(step(&mut e, 2, snap("u", 60, Some("piece two"))).prompt.blocks.len(), 2);
    }

    #[test]
    fn a_changed_page_without_a_handle_to_hold_on_to_is_still_rebuilt_exactly() {
        // the plain text between two links changed: the region around it is written out
        let mut e = log_engine(CLAUDE);
        let mut s = snap("u", 60, None);
        s.elems.insert(900, Elem::new("text", "price 5"));
        step(&mut e, 1, s.clone());
        s.elems.get_mut(&900).unwrap().text = "price 6".into();
        let b = step(&mut e, 2, s);
        assert!(
            b.prompt.blocks[1].contains("price 6") && !b.prompt.blocks[1].contains("price 5"),
            "{}",
            b.prompt.blocks[1]
        );
    }

    /// `total` links; those from `lo` to `hi` are on screen, the others are listed (as `off`) only if the log knows them.
    fn scrolled(known: &std::collections::HashSet<u32>, total: u32, lo: u32, hi: u32) -> Snapshot {
        let mut s = Snapshot { url: "u".into(), title: "T".into(), more_below: total - hi, ..Snapshot::default() };
        for i in 1..=total {
            let on = (lo..=hi).contains(&i);
            if on || known.contains(&i) {
                let mut e = Elem::new("a", format!("link number {i} to some destination page"));
                e.off = !on;
                s.elems.insert(i, e);
            }
        }
        s
    }

    fn scroll(e: &mut ContextEngine, n: u32, lo: u32, hi: u32) -> Built {
        let page = scrolled(&e.known(), 60, lo, hi);
        step(e, n, page)
    }

    #[test]
    fn scrolling_adds_lines_and_says_where_the_viewport_is_without_writing_a_line_twice() {
        let mut e = log_engine(CLAUDE);
        let a = scroll(&mut e, 1, 1, 30);
        assert!(e.known().contains(&1) && !e.known().contains(&31));
        let b = scroll(&mut e, 2, 16, 45);
        let (blk, known) = (&b.prompt.blocks[1], e.known());
        assert_eq!(b.prompt.blocks.len(), 2, "appended: {blk}");
        assert!(blk.contains("link number 31 ") && blk.contains("link number 45 "), "{blk}");
        assert!(!blk.contains("link number 20 "), "a line the model has is not written again: {blk}");
        assert!(blk.contains("on screen: 16..45 (+15 more below)"), "{blk}");
        assert!((1..=45).all(|h| known.contains(&h)), "the log remembers all it has shown");
        // back to the top: every line is known, so only the viewport moves
        let c = scroll(&mut e, 3, 1, 30);
        let blk = &c.prompt.blocks[2];
        assert!(!blk.contains("link number"), "{blk}");
        assert!(blk.contains("on screen: 1..30 (+30 more below)"), "{blk}");
        assert_eq!(c.prompt.blocks[..2], b.prompt.blocks[..], "earlier blocks never change");
        // the stateless tail of the same page has no remembered line
        assert_eq!(a.prompt.blocks[0].matches("link number").count(), 30);
    }

    /// C120: a header and a footer stay in view; what lies between them and scrolled away is not in view.
    #[test]
    fn on_screen_names_every_run_so_that_lines_between_a_sticky_header_and_a_footer_are_not_in_view() {
        let page = |known: &std::collections::HashSet<u32>, lo: u32, hi: u32| {
            let mut s = Snapshot { url: "u".into(), title: "T".into(), more_below: 5, ..Snapshot::default() };
            for i in 1..=60 {
                let on = i == 1 || i == 60 || (lo..=hi).contains(&i);
                if on || known.contains(&i) {
                    let mut e = Elem::new("a", format!("link number {i} to some destination page"));
                    e.off = !on;
                    s.elems.insert(i, e);
                }
            }
            s
        };
        let mut e = log_engine(CLAUDE);
        let all: std::collections::HashSet<u32> = (1..=60).collect();
        step(&mut e, 1, page(&all, 1, 60));
        let snap = page(&all, 25, 40);
        let b = step(&mut e, 2, snap);
        let blk = &b.prompt.blocks[1];
        assert!(blk.contains("on screen: 1, 25..40, 60 (+5 more below)"), "{blk}");
        let snap = page(&all, 2, 15);
        let c = step(&mut e, 3, snap);
        assert!(c.prompt.blocks[2].contains("on screen: 1..15, 60 (+5 more below)"), "{}", c.prompt.blocks[2]);
    }

    #[test]
    fn what_is_only_remembered_is_not_in_a_stateless_view_and_does_not_change_it() {
        let known: std::collections::HashSet<u32> = (1..=60).collect();
        let (with, without) =
            (scrolled(&known, 60, 31, 50), scrolled(&std::collections::HashSet::default(), 60, 31, 50));
        assert_eq!(render_compact(&with), render_compact(&without));
        assert_eq!(render_full(&with), render_full(&without));
        assert!(same_screen(&with, &without));
        // and with no discount the prompts are the stateless ones, whatever the snapshot remembers
        let mut log = log_engine(CacheTerms::NONE);
        let mut plain = ContextEngine::new(
            ContextConfig {
                system: "SYSTEM ".repeat(200),
                token_budget: 1_000_000,
                compact_view: true,
                ..ContextConfig::default()
            },
            Arc::new(ApproxTokenizer),
        );
        for (n, (lo, hi)) in [(1, 30), (16, 45), (1, 30), (31, 60)].into_iter().enumerate() {
            let n = n as u32 + 1;
            let a = step(&mut log, n, scrolled(&known, 60, lo, hi));
            let b = step(&mut plain, n, scrolled(&std::collections::HashSet::default(), 60, lo, hi));
            assert_eq!(a.prompt.tail, b.prompt.tail, "step {n}");
            assert_eq!(a.prompt.blocks.len(), 1);
        }
    }

    #[test]
    fn a_page_redacted_after_it_was_shown_is_dropped_with_what_the_log_remembers() {
        let mut e = log_engine(CLAUDE);
        scroll(&mut e, 1, 1, 30);
        assert!(!e.known().is_empty());
        e.redact_history(&|t| t.to_owned());
        assert!(e.known().is_empty(), "nothing is remembered across a value that became private");
        let b = scroll(&mut e, 2, 1, 30);
        assert_eq!(b.prompt.blocks.len(), 1, "a new log");
    }

    #[test]
    fn the_budget_counts_price_weighted_tokens_and_the_ledger_keeps_the_raw_count() {
        let mut e = log_engine(CLAUDE);
        e.record_usage(Usage { prompt: 1000, completion: 10, cached_prompt: 800, cache_write: 100 });
        assert_eq!(e.usage().total().prompt, 1000);
        // 100 fresh + 800 * 0.05 + 100 * 1.25 + 10 completion
        assert_eq!(e.governor.spent(), 275);
    }
}
