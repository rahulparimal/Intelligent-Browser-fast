//! Signals for per-step model routing (see `ibos_llm::route`). Everything here is a count or a flag taken from the task text, the
//! number of elements on the page and the outcomes of earlier steps. None of it is page text, and none of it leaves the process
//! except as the model name and effort that were chosen.

use ibos_llm::route::{BrowserTask, RoutingTable};

/// Turns routing on for an agent and says how its signals are read. Without it the agent uses `AgentConfig::model` for every step.
#[derive(Debug, Clone)]
pub struct AgentRouting {
    pub table: RoutingTable,
    /// The user asked for the planning route on every step (`--plan`).
    pub plan_first: bool,
    /// A page whose distilled view has at least this many elements is a complex DOM. The distilled view is already capped, so this
    /// is a count of what the model would be shown, not of the raw page.
    pub complex_dom_elements: usize,
    /// A task of at least this many words is long: its first model call uses the planning route.
    pub long_task_words: usize,
    /// At most this many model calls of a run go to the escalated route (C158). After that the run goes on with the route its page and
    /// task choose, however many steps fail: more of the dearest model is not going to help one that has been tried this often.
    pub escalated_call_cap: u32,
    /// A run that has escalated stays there until this many steps in a row have worked.
    pub step_down_after: u32,
    /// A page that was complex stays so until its view is down to this many elements (the other threshold is
    /// `complex_dom_elements`), so a page that gains and loses a few controls does not swing between two models.
    pub complex_dom_down: usize,
    /// A run that has made this many model calls is no single-step task, whatever its text says (C-live: the text of a task is
    /// often not a list).
    pub multi_step_after_calls: u32,
}

/// What a run remembers between steps about its routing: whether it is on the escalated route, how many calls went there, and
/// whether the page counts as complex (C158).
#[derive(Debug, Default, Clone)]
pub(crate) struct RouteState {
    escalated: bool,
    successes: u32,
    escalated_calls: u32,
    complex: bool,
    capped_said: bool,
}

impl RouteState {
    /// The failure count to give the router: the real one, held at the escalation threshold while the run is on the escalated route
    /// and has not had `step_down_after` good steps, and zero once the cap on escalated calls is used up.
    pub(crate) fn failures_signal(&mut self, fails: u32, cfg: &AgentRouting) -> u32 {
        if self.escalated_calls >= cfg.escalated_call_cap {
            return 0;
        }
        if fails >= ibos_llm::route::ESCALATE_AFTER {
            self.escalated = true;
            self.successes = 0;
        } else if self.escalated && self.successes >= cfg.step_down_after {
            self.escalated = false;
        }
        if self.escalated { fails.max(ibos_llm::route::ESCALATE_AFTER) } else { fails }
    }

    /// Whether the page is complex: at `up` elements or more, and once so, until it is below `down`.
    pub(crate) fn complex(&mut self, elements: usize, cfg: &AgentRouting) -> bool {
        self.complex = elements >= cfg.complex_dom_elements || (self.complex && elements >= cfg.complex_dom_down);
        self.complex
    }

    /// A model call was made on `route`.
    pub(crate) fn record_call(&mut self, reason: ibos_llm::route::Reason) {
        if reason == ibos_llm::route::Reason::Failures {
            self.escalated_calls += 1;
        }
    }

    /// True once, when the cap is reached: the caller says so.
    pub(crate) fn cap_just_reached(&mut self, cfg: &AgentRouting) -> bool {
        let hit = self.escalated_calls >= cfg.escalated_call_cap && !self.capped_said;
        self.capped_said |= hit;
        hit
    }

    /// Move to the escalated route as if two steps had failed (the loop breaker's one escalation; the cap still applies).
    pub(crate) fn force_escalation(&mut self) {
        self.escalated = true;
        self.successes = 0;
    }

    /// The outcome of a step.
    pub(crate) fn record_outcome(&mut self, failed: bool) {
        self.successes = if failed { 0 } else { self.successes.saturating_add(1) };
    }
}

impl AgentRouting {
    #[must_use]
    pub fn new(table: RoutingTable) -> Self {
        Self {
            table,
            plan_first: false,
            complex_dom_elements: 150,
            long_task_words: 40,
            escalated_call_cap: 10,
            step_down_after: 2,
            complex_dom_down: 120,
            multi_step_after_calls: 6,
        }
    }
}

impl Default for AgentRouting {
    fn default() -> Self {
        Self::new(RoutingTable::default())
    }
}

/// How many separate steps the task text lists, less one: `then`, `after that`, `afterwards`, `finally`, `;`, list items
/// (`1.`, `1)`, `-`, `*` at the start of a line) and sentence ends followed by more text.
fn markers(task: &str) -> usize {
    let t = task.to_lowercase();
    let words = [" then ", " after that", " afterwards", " finally", " next,"];
    let mut n: usize = words.iter().map(|w| t.matches(w).count()).sum();
    n += t.matches(';').count();
    n += task
        .lines()
        .map(str::trim_start)
        .filter(|l| {
            let digits = l.chars().take_while(char::is_ascii_digit).count();
            (digits > 0 && l[digits..].starts_with(['.', ')'])) || l.starts_with("- ") || l.starts_with("* ")
        })
        .count()
        .saturating_sub(1);
    let chars: Vec<char> = task.chars().collect();
    n += chars.windows(3).filter(|w| matches!(w[0], '.' | '!' | '?') && w[1] == ' ' && w[2].is_alphanumeric()).count();
    n
}

/// Words that start a separate piece of work. Three of them in one task are three parts, however they are joined (`open x, find y
/// and tell me z`).
const TASK_VERBS: [&str; 24] = [
    "open",
    "go",
    "visit",
    "navigate",
    "find",
    "search",
    "look",
    "click",
    "tell",
    "read",
    "fill",
    "log",
    "sign",
    "add",
    "buy",
    "compare",
    "list",
    "extract",
    "check",
    "select",
    "submit",
    "download",
    "summarize",
    "get",
];

fn verbs(task: &str) -> usize {
    task.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| TASK_VERBS.contains(w)).count()
}

/// Three or more steps are listed in the task text: two or more markers between them, or three action verbs.
#[must_use]
pub fn looks_multi_step(task: &str) -> bool {
    markers(task) >= 2 || verbs(task) >= 3
}

/// The task text has at least `words` words.
#[must_use]
pub fn is_long_task(task: &str, words: usize) -> bool {
    task.split_whitespace().count() >= words
}

/// What is known when a model call is about to be made.
#[derive(Debug, Clone, Copy)]
pub struct StepSignals<'a> {
    pub task: &'a str,
    /// Steps in a row that failed (refused, denied, errored, or an invalid reply).
    pub consecutive_failures: u32,
    /// Model calls made so far in this run.
    pub model_calls: u32,
    /// Elements in the distilled page that the model is about to be shown.
    pub elements: usize,
    /// The previous reply held several actions.
    pub last_reply_batched: bool,
}

impl AgentRouting {
    /// The task description for this step. `requires_vision` is always false: the agent shows the model text only and takes no
    /// screenshot, so there is nothing that needs a vision model.
    #[must_use]
    pub fn task_for(&self, s: &StepSignals<'_>) -> BrowserTask {
        self.task_with(s, s.elements >= self.complex_dom_elements)
    }

    /// As [`Self::task_for`], with the complex-page verdict given (from [`RouteState::complex`]).
    #[must_use]
    pub fn task_with(&self, s: &StepSignals<'_>, complex_dom: bool) -> BrowserTask {
        BrowserTask {
            consecutive_failures: s.consecutive_failures,
            requires_advanced_planning: self.plan_first
                || (s.model_calls == 0 && is_long_task(s.task, self.long_task_words)),
            requires_vision: false,
            complex_dom,
            multi_step: s.last_reply_batched
                || looks_multi_step(s.task)
                || s.model_calls >= self.multi_step_after_calls,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(task: &str) -> StepSignals<'_> {
        StepSignals { task, consecutive_failures: 0, model_calls: 1, elements: 10, last_reply_batched: false }
    }

    #[test]
    fn escalation_is_capped_and_steps_down_after_good_steps() {
        let cfg = AgentRouting { escalated_call_cap: 3, ..AgentRouting::default() };
        let mut st = RouteState::default();
        assert_eq!(st.failures_signal(1, &cfg), 1);
        assert_eq!(st.failures_signal(2, &cfg), 2, "escalated");
        // one good step does not step down; the run stays on the escalated route
        st.record_outcome(false);
        assert_eq!(st.failures_signal(0, &cfg), 2);
        // a failure resets the count of good steps
        st.record_outcome(true);
        st.record_outcome(false);
        assert_eq!(st.failures_signal(0, &cfg), 2);
        st.record_outcome(false);
        assert_eq!(st.failures_signal(0, &cfg), 0, "two good steps in a row: down");
        // the cap
        let mut st = RouteState::default();
        for _ in 0..3 {
            assert_eq!(st.failures_signal(9, &cfg), 9);
            st.record_call(ibos_llm::route::Reason::Failures);
        }
        assert_eq!(st.failures_signal(9, &cfg), 0, "cap reached: no more escalated calls");
        assert!(st.cap_just_reached(&cfg) && !st.cap_just_reached(&cfg));
    }

    #[test]
    fn complex_dom_has_two_thresholds() {
        let cfg = AgentRouting::default();
        let mut st = RouteState::default();
        let seen: Vec<bool> = [100, 149, 150, 140, 125, 119, 130, 150].iter().map(|n| st.complex(*n, &cfg)).collect();
        assert_eq!(seen, [false, false, true, true, true, false, false, true]);
    }

    #[test]
    fn multi_step_text() {
        for t in [
            "open the site, then search for shoes, then add the first one to the basket",
            "log in; open settings; change the language",
            "1. open the page\n2. click login\n3. read the title",
            "- open the page\n- click login\n- read the title",
            "Open the page. Click login. Read the title.",
            "open it and after that click login and afterwards read the title",
            "open acely.com, find the pricing page and tell me the plan names",
        ] {
            assert!(looks_multi_step(t), "{t:?}");
        }
        for t in [
            "read the title of the page",
            "- open the page\n- click login",
            "open example.com and read the title",
            "open example.com, then read the title",
            "Read the title. Thanks",
            "price is 3.50 usd, find the cheapest",
            "",
        ] {
            assert!(!looks_multi_step(t), "{t:?}");
        }
    }

    #[test]
    fn a_run_that_has_gone_on_is_multi_step_whatever_its_text_says() {
        let r = AgentRouting::default();
        let at = |calls| StepSignals { model_calls: calls, ..sig("read the title") };
        assert!(!r.task_for(&at(5)).multi_step && r.task_for(&at(6)).multi_step);
    }

    #[test]
    fn long_task_is_a_word_count() {
        let t = "word ".repeat(40);
        assert!(is_long_task(&t, 40) && !is_long_task(&t, 41) && !is_long_task("a b", 40));
    }

    #[test]
    fn signals_map_to_the_task() {
        let r = AgentRouting::default();
        assert_eq!(r.task_for(&sig("read the title")), BrowserTask::default());
        let s = StepSignals { consecutive_failures: 2, ..sig("x") };
        assert_eq!(r.task_for(&s).consecutive_failures, 2);
        // complex DOM at the threshold, not below it
        assert!(!r.task_for(&StepSignals { elements: 149, ..sig("x") }).complex_dom);
        assert!(r.task_for(&StepSignals { elements: 150, ..sig("x") }).complex_dom);
        // a batch in the last reply
        assert!(r.task_for(&StepSignals { last_reply_batched: true, ..sig("x") }).multi_step);
        // never vision
        assert!(!r.task_for(&StepSignals { elements: 10_000, ..sig("x") }).requires_vision);
    }

    #[test]
    fn planning_is_the_flag_or_the_first_call_of_a_long_task() {
        let long = "word ".repeat(60);
        let r = AgentRouting::default();
        assert!(r.task_for(&StepSignals { model_calls: 0, ..sig(&long) }).requires_advanced_planning);
        assert!(
            !r.task_for(&StepSignals { model_calls: 1, ..sig(&long) }).requires_advanced_planning,
            "only the first call"
        );
        assert!(!r.task_for(&StepSignals { model_calls: 0, ..sig("short") }).requires_advanced_planning);
        let flagged = AgentRouting { plan_first: true, ..AgentRouting::default() };
        assert!(flagged.task_for(&sig("short")).requires_advanced_planning);
    }
}
