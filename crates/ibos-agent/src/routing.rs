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
}

impl AgentRouting {
    #[must_use]
    pub fn new(table: RoutingTable) -> Self {
        Self { table, plan_first: false, complex_dom_elements: 150, long_task_words: 40 }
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

/// Three or more steps are listed in the task text (two or more markers between them).
#[must_use]
pub fn looks_multi_step(task: &str) -> bool {
    markers(task) >= 2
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
        BrowserTask {
            consecutive_failures: s.consecutive_failures,
            requires_advanced_planning: self.plan_first
                || (s.model_calls == 0 && is_long_task(s.task, self.long_task_words)),
            requires_vision: false,
            complex_dom: s.elements >= self.complex_dom_elements,
            multi_step: s.last_reply_batched || looks_multi_step(s.task),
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
    fn multi_step_text() {
        for t in [
            "open the site, then search for shoes, then add the first one to the basket",
            "log in; open settings; change the language",
            "1. open the page\n2. click login\n3. read the title",
            "- open the page\n- click login\n- read the title",
            "Open the page. Click login. Read the title.",
            "open it and after that click login and afterwards read the title",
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
