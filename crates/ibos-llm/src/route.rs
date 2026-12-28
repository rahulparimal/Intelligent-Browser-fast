//! Per-step model routing for the hosted `openai` provider.
//!
//! Each step of a browsing task describes itself with a [`BrowserTask`] (counts and flags, never page text), and
//! [`select_model`] turns that into a [`Route`]: a model name and a reasoning effort. The first rule that matches wins:
//!
//! 1. `consecutive_failures >= 2` -> the *escalated* route (default `gpt-6.2-sol`, effort `high`)
//! 2. `requires_advanced_planning` -> the *planning* route (default `gpt-6.2-sol`, `medium`)
//! 3. `requires_vision || complex_dom` -> the *vision* route (default `gpt-6.1-terra`, `medium`)
//! 4. `multi_step` -> the *multi-step* route (default `gpt-6-luna`, `high`)
//! 5. otherwise -> the *default* route (default `gpt-6-luna`, `low`)
//!
//! **The default model names were supplied by the user and are not verified against the OpenAI API.** They live in a
//! [`RoutingTable`] that can be replaced without a rebuild: by environment variables (`INTELLI_ROUTE_ESCALATED`,
//! `INTELLI_ROUTE_PLANNING`, `INTELLI_ROUTE_VISION`, `INTELLI_ROUTE_MULTISTEP`, `INTELLI_ROUTE_DEFAULT`, each `model` or
//! `model:effort`) or by a JSON file (see [`RoutingTable::from_json`]). The environment wins over the file, the file over the
//! defaults. A name that does not exist is reported by the API at the first request; nothing here checks it.

use serde::Deserialize;

use crate::Effort;

/// Failures in a row at which a step moves to the escalated route.
pub const ESCALATE_AFTER: u32 = 2;

/// What one step knows about itself. Counts and flags only: it carries no page text, so it is safe to log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // independent signals
pub struct BrowserTask {
    /// Steps in a row whose action was refused, denied, failed, or whose reply was not a valid action.
    pub consecutive_failures: u32,
    pub requires_advanced_planning: bool,
    pub requires_vision: bool,
    pub complex_dom: bool,
    pub multi_step: bool,
}

/// A model name and the reasoning effort to ask of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub model: String,
    pub effort: Effort,
}

impl Route {
    #[must_use]
    pub fn new(model: &str, effort: Effort) -> Self {
        Self { model: model.to_owned(), effort }
    }

    /// `model:effort` (or just `model`, which keeps `fallback` as the effort). The effort is the part after the last `:` when it
    /// is `low`, `medium` or `high`; any other `:` stays in the model name.
    ///
    /// # Errors
    /// An empty model name.
    pub fn parse(s: &str, fallback: Effort) -> Result<Self, String> {
        let s = s.trim();
        if s.chars().any(char::is_control) {
            return Err(format!("{} is not a model name (it holds a control character)", s.escape_debug()));
        }
        let (model, effort) = match s.rsplit_once(':') {
            Some((m, e)) if Effort::parse(e).is_some() => (m, Effort::parse(e).unwrap_or(fallback)),
            // `gpt-5:medum`: a hosted model name has no colon, so the word after it can only be a misspelt effort (C160)
            Some((m, e)) if is_hosted_name(m) => {
                return Err(format!("{s:?}: {e:?} is not an effort (low, medium or high)"));
            }
            _ => (s, fallback),
        };
        if model.trim().is_empty() || model.chars().any(char::is_whitespace) {
            return Err(format!("{s:?} is not a model name"));
        }
        Ok(Self { model: model.trim().to_owned(), effort })
    }
}

/// A plain OpenAI name (`gpt-...`, `o3`, with or without a vendor prefix): these never hold a colon, unlike `ft:gpt-...`.
fn is_hosted_name(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    !m.contains(':')
        && (m.starts_with("gpt-") || m.strip_prefix('o').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit())))
}

/// The names of `INTELLI_ROUTE_*` variables that are none of the five slots (and `INTELLI_ROUTE_FILE`): each is ignored, so the
/// caller should say so (a misspelt variable would otherwise leave the default in place without a word).
#[must_use]
pub fn unknown_route_vars(names: impl IntoIterator<Item = String>) -> Vec<String> {
    const KNOWN: [&str; 6] = ["ESCALATED", "PLANNING", "VISION", "MULTISTEP", "DEFAULT", "FILE"];
    let mut v: Vec<String> = names
        .into_iter()
        .filter(|n| n.strip_prefix("INTELLI_ROUTE_").is_some_and(|rest| !KNOWN.contains(&rest)))
        .collect();
    v.sort();
    v
}

/// The five routes. [`RoutingTable::default`] holds the names the user supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingTable {
    pub escalated: Route,
    pub planning: Route,
    pub vision: Route,
    pub multi_step: Route,
    pub default: Route,
}

impl Default for RoutingTable {
    fn default() -> Self {
        Self {
            escalated: Route::new("gpt-6.2-sol", Effort::High),
            planning: Route::new("gpt-6.2-sol", Effort::Medium),
            vision: Route::new("gpt-6.1-terra", Effort::Medium),
            multi_step: Route::new("gpt-6-luna", Effort::High),
            default: Route::new("gpt-6-luna", Effort::Low),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRoutes {
    escalated: Option<String>,
    planning: Option<String>,
    vision: Option<String>,
    multi_step: Option<String>,
    default: Option<String>,
}

impl RoutingTable {
    fn slots(&mut self) -> [(&'static str, &mut Route); 5] {
        [
            ("escalated", &mut self.escalated),
            ("planning", &mut self.planning),
            ("vision", &mut self.vision),
            ("multi_step", &mut self.multi_step),
            ("default", &mut self.default),
        ]
    }

    /// Replace routes from a JSON object such as `{"escalated": "my-big-model:high", "default": "my-small-model:low"}`. Keys:
    /// `escalated`, `planning`, `vision`, `multi_step`, `default`; each value is `model` or `model:effort`. A route that is not
    /// named keeps its value; an unknown key is an error (a typo must not silently leave the default in place).
    ///
    /// # Errors
    /// Invalid JSON, an unknown key or a bad route.
    pub fn from_json(mut self, json: &str) -> Result<Self, String> {
        let f: FileRoutes = serde_json::from_str(json).map_err(|e| format!("routing file: {e}"))?;
        // `"default": null` parses as "not given"; it is a mistake like any other
        if let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(json)
            && let Some((k, _)) = m.iter().find(|(_, v)| v.is_null())
        {
            return Err(format!("routing file, {k}: null is not a route"));
        }
        let given = [f.escalated, f.planning, f.vision, f.multi_step, f.default];
        for ((name, slot), v) in self.slots().into_iter().zip(given) {
            if let Some(v) = v {
                *slot = Route::parse(&v, slot.effort).map_err(|e| format!("routing file, {name}: {e}"))?;
            }
        }
        Ok(self)
    }

    /// Replace routes from `INTELLI_ROUTE_<SLOT>` variables (`ESCALATED`, `PLANNING`, `VISION`, `MULTISTEP`, `DEFAULT`).
    /// Empty variables are ignored.
    ///
    /// # Errors
    /// A bad route, naming the variable.
    pub fn from_env(mut self, env: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let vars = ["ESCALATED", "PLANNING", "VISION", "MULTISTEP", "DEFAULT"];
        for ((_, slot), var) in self.slots().into_iter().zip(vars) {
            let key = format!("INTELLI_ROUTE_{var}");
            if let Some(v) = env(&key).filter(|v| !v.trim().is_empty()) {
                *slot = Route::parse(&v, slot.effort).map_err(|e| format!("{key}: {e}"))?;
            }
        }
        Ok(self)
    }

    /// The five routes as `slot -> model:effort`, for the start-up message.
    #[must_use]
    pub fn describe(&self) -> String {
        let r = |n: &str, r: &Route| format!("{n}={}:{}", r.model, r.effort.as_str());
        [
            r("escalated", &self.escalated),
            r("planning", &self.planning),
            r("vision", &self.vision),
            r("multi_step", &self.multi_step),
            r("default", &self.default),
        ]
        .join(" ")
    }
}

/// Which rule picked the route. Logged beside the model name; carries no page text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Failures,
    Planning,
    Vision,
    MultiStep,
    Default,
}

impl Reason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failures => "failures",
            Self::Planning => "planning",
            Self::Vision => "vision",
            Self::MultiStep => "multi_step",
            Self::Default => "default",
        }
    }
}

/// The reason and the route for `task`. First match wins, in the order of the module documentation.
#[must_use]
pub fn select(task: &BrowserTask, table: &RoutingTable) -> (Reason, Route) {
    let (reason, route) = if task.consecutive_failures >= ESCALATE_AFTER {
        (Reason::Failures, &table.escalated)
    } else if task.requires_advanced_planning {
        (Reason::Planning, &table.planning)
    } else if task.requires_vision || task.complex_dom {
        (Reason::Vision, &table.vision)
    } else if task.multi_step {
        (Reason::MultiStep, &table.multi_step)
    } else {
        (Reason::Default, &table.default)
    };
    (reason, route.clone())
}

/// The route for `task`.
#[must_use]
pub fn select_model(task: &BrowserTask, table: &RoutingTable) -> Route {
    select(task, table).1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> BrowserTask {
        BrowserTask::default()
    }

    fn pick(task: BrowserTask) -> (String, &'static str) {
        let r = select_model(&task, &RoutingTable::default());
        (r.model, r.effort.as_str())
    }

    fn is(task: BrowserTask, model: &str, effort: &str) {
        assert_eq!(pick(task), (model.to_owned(), effort), "{task:?}");
    }

    #[test]
    fn every_branch_of_the_specified_function() {
        is(BrowserTask { consecutive_failures: 2, ..t() }, "gpt-6.2-sol", "high");
        is(BrowserTask { requires_advanced_planning: true, ..t() }, "gpt-6.2-sol", "medium");
        is(BrowserTask { requires_vision: true, ..t() }, "gpt-6.1-terra", "medium");
        is(BrowserTask { complex_dom: true, ..t() }, "gpt-6.1-terra", "medium");
        is(BrowserTask { multi_step: true, ..t() }, "gpt-6-luna", "high");
        is(t(), "gpt-6-luna", "low");
    }

    #[test]
    fn the_failure_threshold_is_two() {
        is(BrowserTask { consecutive_failures: 0, ..t() }, "gpt-6-luna", "low");
        is(BrowserTask { consecutive_failures: 1, ..t() }, "gpt-6-luna", "low");
        is(BrowserTask { consecutive_failures: 2, ..t() }, "gpt-6.2-sol", "high");
        is(BrowserTask { consecutive_failures: 3, ..t() }, "gpt-6.2-sol", "high");
        is(BrowserTask { consecutive_failures: u32::MAX, ..t() }, "gpt-6.2-sol", "high");
    }

    /// Every combination of the flags and three failure counts, against the function as the user wrote it.
    #[test]
    fn precedence_over_all_combinations() {
        #[allow(clippy::trivially_copy_pass_by_ref)] // the signature of the specification
        fn spec(t: &BrowserTask) -> (&'static str, &'static str) {
            if t.consecutive_failures >= 2 {
                return ("gpt-6.2-sol", "high");
            }
            if t.requires_advanced_planning {
                return ("gpt-6.2-sol", "medium");
            }
            if t.requires_vision || t.complex_dom {
                return ("gpt-6.1-terra", "medium");
            }
            if t.multi_step {
                return ("gpt-6-luna", "high");
            }
            ("gpt-6-luna", "low")
        }
        for bits in 0u8..16 {
            for consecutive_failures in [0, 1, 2] {
                let task = BrowserTask {
                    consecutive_failures,
                    requires_advanced_planning: bits & 1 != 0,
                    requires_vision: bits & 2 != 0,
                    complex_dom: bits & 4 != 0,
                    multi_step: bits & 8 != 0,
                };
                let (m, e) = spec(&task);
                is(task, m, e);
            }
        }
    }

    #[test]
    fn each_higher_rule_beats_each_lower_one() {
        let all = BrowserTask {
            consecutive_failures: 5,
            requires_advanced_planning: true,
            requires_vision: true,
            complex_dom: true,
            multi_step: true,
        };
        assert_eq!(select(&all, &RoutingTable::default()).0, Reason::Failures);
        let no_fail = BrowserTask { consecutive_failures: 1, ..all };
        assert_eq!(select(&no_fail, &RoutingTable::default()).0, Reason::Planning);
        let no_plan = BrowserTask { requires_advanced_planning: false, ..no_fail };
        assert_eq!(select(&no_plan, &RoutingTable::default()).0, Reason::Vision);
        let no_vis = BrowserTask { requires_vision: false, complex_dom: false, ..no_plan };
        assert_eq!(select(&no_vis, &RoutingTable::default()).0, Reason::MultiStep);
        assert_eq!(select(&BrowserTask::default(), &RoutingTable::default()).0, Reason::Default);
    }

    #[test]
    fn a_custom_table_replaces_the_names_not_the_rules() {
        let table = RoutingTable {
            escalated: Route::new("big", Effort::High),
            default: Route::new("small", Effort::Low),
            ..RoutingTable::default()
        };
        assert_eq!(
            select_model(&BrowserTask { consecutive_failures: 2, ..t() }, &table),
            Route::new("big", Effort::High)
        );
        assert_eq!(select_model(&t(), &table), Route::new("small", Effort::Low));
    }

    #[test]
    fn routes_parse_with_and_without_effort() {
        assert_eq!(Route::parse("m", Effort::Low).unwrap(), Route::new("m", Effort::Low));
        assert_eq!(Route::parse("m:HIGH", Effort::Low).unwrap(), Route::new("m", Effort::High));
        assert_eq!(
            Route::parse(" ft:gpt-x:abc:medium ", Effort::Low).unwrap(),
            Route::new("ft:gpt-x:abc", Effort::Medium)
        );
        assert_eq!(Route::parse("ft:gpt-x:abc", Effort::High).unwrap(), Route::new("ft:gpt-x:abc", Effort::High));
        assert!(Route::parse("", Effort::Low).is_err() && Route::parse(":high", Effort::Low).is_err());
        assert!(Route::parse("two words", Effort::Low).is_err());
    }

    #[test]
    fn misspelt_efforts_control_characters_and_unknown_variables_are_found() {
        for bad in
            ["gpt-5:medum", "gpt-5:xhigh", "gpt-5:none", "o3:hgih", "openai/gpt-6:x", "gpt-5:", "m\u{1b}[31m", "a\nb"]
        {
            assert!(Route::parse(bad, Effort::Low).is_err(), "{bad:?}");
        }
        assert_eq!(Route::parse("ft:gpt-x:abc", Effort::Low).unwrap().model, "ft:gpt-x:abc");
        assert_eq!(Route::parse("my-model:v2", Effort::Low).unwrap().model, "my-model:v2");
        let names = [
            "INTELLI_ROUTE_MULTI_STEP",
            "INTELLI_ROUTE_ESCALATE",
            "INTELLI_ROUTE_DEFAULT",
            "INTELLI_ROUTE_FILE",
            "PATH",
        ];
        assert_eq!(
            unknown_route_vars(names.map(String::from)),
            ["INTELLI_ROUTE_ESCALATE".to_owned(), "INTELLI_ROUTE_MULTI_STEP".to_owned()]
        );
        assert!(RoutingTable::default().from_json(r#"{"default": null}"#).unwrap_err().contains("null"));
    }

    #[test]
    fn env_overrides_file_overrides_defaults() {
        let file = r#"{"escalated": "file-big:medium", "default": "file-small"}"#;
        let t = RoutingTable::default().from_json(file).unwrap();
        assert_eq!(t.escalated, Route::new("file-big", Effort::Medium));
        assert_eq!(t.default, Route::new("file-small", Effort::Low), "no effort given: the default effort stays");
        assert_eq!(t.planning, RoutingTable::default().planning);
        let env = |k: &str| match k {
            "INTELLI_ROUTE_ESCALATED" => Some("env-big:high".to_owned()),
            "INTELLI_ROUTE_VISION" => Some("  ".to_owned()),
            "INTELLI_ROUTE_MULTISTEP" => Some("env-mid".to_owned()),
            _ => None,
        };
        let t = t.from_env(&env).unwrap();
        assert_eq!(t.escalated, Route::new("env-big", Effort::High));
        assert_eq!(t.multi_step, Route::new("env-mid", Effort::High), "effort of the slot is kept");
        assert_eq!(t.vision, RoutingTable::default().vision, "an empty variable is ignored");
        assert_eq!(t.default, Route::new("file-small", Effort::Low));
    }

    #[test]
    fn bad_configuration_is_an_error_that_names_where() {
        assert!(RoutingTable::default().from_json("{").is_err());
        assert!(RoutingTable::default().from_json(r#"{"escalate": "x"}"#).unwrap_err().contains("unknown field"));
        assert!(RoutingTable::default().from_json(r#"{"vision": ""}"#).unwrap_err().contains("vision"));
        let env = |k: &str| (k == "INTELLI_ROUTE_PLANNING").then(|| "a b".to_owned());
        assert!(RoutingTable::default().from_env(&env).unwrap_err().contains("INTELLI_ROUTE_PLANNING"));
    }

    #[test]
    fn describe_lists_every_slot() {
        let d = RoutingTable::default().describe();
        for s in [
            "escalated=gpt-6.2-sol:high",
            "planning=gpt-6.2-sol:medium",
            "vision=gpt-6.1-terra:medium",
            "multi_step=gpt-6-luna:high",
            "default=gpt-6-luna:low",
        ] {
            assert!(d.contains(s), "{d}");
        }
    }
}
