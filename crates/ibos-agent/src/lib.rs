//! The browser agent.
//!
//! One step: observe the page, distil it, let the context engine build the smallest useful prompt, ask the model for one
//! action, check it against the guardrails, perform it. Large tool results never bloat the prompt: expansions arrive as a
//! one-off note, history is compacted, and the whole task runs under a token budget.

// the fixtures under tests/ name this crate by its name; the unit tests that need a browser use them too
#[cfg(test)]
extern crate self as ibos_agent;

mod action;
mod agent;
mod guard;
mod prompt;
mod redact;
mod routing;

pub use action::{Action, parse_action};
pub use agent::{Agent, AgentConfig, ModelCall, Phases, RunReport, StepCallback, StepLog, StopReason};
pub use guard::{ConfirmMode, Guard, GuardConfig, Verdict, has_card_number, host_allowed, request_allowed};
pub use prompt::{SYSTEM_PROMPT, SYSTEM_PROMPT_SHORT};
pub use routing::{AgentRouting, StepSignals, is_long_task, looks_multi_step};
