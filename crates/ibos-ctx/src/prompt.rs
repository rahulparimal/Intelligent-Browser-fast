//! Cache-aware prompt layout.
//!
//! A prompt has three tiers, ordered from least to most volatile:
//!
//! 1. **prefix**: system prompt, tool schema, skills. Byte-identical across every step of every task.
//! 2. **task block**: the goal and facts ledger. Identical across the steps of one task.
//! 3. **tail**: history window and the current observation. Changes every step.
//!
//! Providers cache by exact prefix, so anything volatile must never leak into an earlier tier.

use serde_json::{Value, json};

/// Where the provider's prompt cache should be told to cut, for a prompt kept as an append-only log.
///
/// All zero (the default) means the stateless layout: markers after the prefix and after the task block, none in the tail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePlan {
    /// How many of the last `blocks` get a marker at their end (the newest two once a log has started).
    pub marked_blocks: usize,
    /// The provider's smallest cacheable prefix; a marker whose prefix is shorter is left out. `0`: not known.
    pub min_prefix_tokens: usize,
    pub prefix_tokens: usize,
    pub task_tokens: usize,
    /// Tokens of each block of `blocks`.
    pub block_tokens: Vec<usize>,
}

/// An assembled prompt, split at the cache boundaries.
///
/// `tail` is what comes after the task block, as one string. When `blocks` is not empty it is the same text cut into the pieces
/// of an append-only log (`tail` is `blocks` joined with a line break): earlier blocks never change between two requests unless
/// the log restarts, so a provider can serve them from cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    pub prefix: String,
    pub task_block: String,
    pub tail: String,
    pub blocks: Vec<String>,
    pub cache: CachePlan,
}

impl Prompt {
    /// Byte offset at which a provider cache breakpoint belongs (end of the stable prefix).
    pub fn prefix_len(&self) -> usize {
        self.prefix.len()
    }

    /// Everything, in order. Useful for token counting and logging.
    pub fn flatten(&self) -> String {
        format!("{}\n{}\n{}", self.prefix, self.task_block, self.tail)
    }

    /// OpenAI-compatible chat messages. Providers with automatic prefix caching reuse the longest identical prefix, so the
    /// system message (prefix) comes first and nothing volatile precedes the user turn.
    pub fn to_openai(&self) -> Vec<Value> {
        let user = [self.task_block.as_str(), self.tail.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n\n");
        vec![json!({"role": "system", "content": self.prefix}), json!({"role": "user", "content": user})]
    }

    /// Anthropic Messages API payload parts: `(system, messages)` with `cache_control` breakpoints after the prefix and after
    /// the task block, so both tiers are served from cache on later steps.
    pub fn to_anthropic(&self) -> (Value, Vec<Value>) {
        let c = &self.cache;
        let known = c.min_prefix_tokens > 0;
        // a marker is worth placing only when everything before it is long enough to be cached
        let long_enough = |tokens: usize| !known || tokens >= c.min_prefix_tokens;
        let mut system = json!({"type": "text", "text": self.prefix});
        if long_enough(c.prefix_tokens) {
            system["cache_control"] = json!({"type": "ephemeral"});
        }
        let mut task = json!({"type": "text", "text": self.task_block});
        if long_enough(c.prefix_tokens + c.task_tokens) {
            task["cache_control"] = json!({"type": "ephemeral"});
        }
        let mut content = vec![task];
        if self.blocks.is_empty() {
            content.push(json!({"type": "text", "text": self.tail}));
        } else {
            let first_marked = self.blocks.len().saturating_sub(c.marked_blocks);
            let mut so_far = c.prefix_tokens + c.task_tokens;
            for (i, b) in self.blocks.iter().enumerate() {
                so_far += c.block_tokens.get(i).copied().unwrap_or(0);
                let mut part = json!({"type": "text", "text": b});
                if c.marked_blocks > 0 && i >= first_marked && long_enough(so_far) {
                    part["cache_control"] = json!({"type": "ephemeral"});
                }
                content.push(part);
            }
        }
        (json!([system]), vec![json!({"role": "user", "content": content})])
    }
}

/// Inputs for [`assemble`].
#[derive(Debug, Clone, Copy)]
pub struct Parts<'a> {
    pub system: &'a str,
    pub tools: &'a str,
    pub skills: &'a str,
    pub task: &'a str,
    pub ledger: &'a str,
    pub history: &'a str,
    pub observation: &'a str,
}

/// Build a [`Prompt`]. The prefix depends only on `system`, `tools` and `skills`.
pub fn assemble(p: &Parts<'_>) -> Prompt {
    let prefix =
        [p.system, p.tools, p.skills].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("\n\n");
    let task_block = format!("task: {}\n{}", p.task, p.ledger).trim_end().to_owned();
    let tail = [p.history, p.observation].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("\n");
    Prompt {
        prefix,
        task_block,
        tail: tail.clone(),
        blocks: if tail.is_empty() { Vec::new() } else { vec![tail] },
        cache: CachePlan::default(),
    }
}

/// Cost over `steps` calls in full-price token equivalents, when cached prefix reads cost `read_ratio` of normal.
///
/// With caching, the first call pays full price for the prefix and every later call pays `read_ratio`. The tail is always
/// full price. `read_ratio` is provider specific; measure it rather than assuming.
pub fn effective_tokens(prefix: u64, tail_per_step: u64, steps: u64, read_ratio: f64, cached: bool) -> f64 {
    if steps == 0 {
        return 0.0;
    }
    if !cached {
        return (prefix + tail_per_step) as f64 * steps as f64;
    }
    prefix as f64 * (1.0 + steps.saturating_sub(1) as f64 * read_ratio) + (tail_per_step * steps) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts<'a>(history: &'a str, obs: &'a str) -> Parts<'a> {
        Parts {
            system: "SYS",
            tools: "TOOLS",
            skills: "",
            task: "log in",
            ledger: "facts: none",
            history,
            observation: obs,
        }
    }

    #[test]
    fn prefix_and_task_block_are_byte_stable_across_steps() {
        let a = assemble(&parts("step 1", "page A"));
        let b = assemble(&parts("step 1; step 2", "page B, much longer than A"));
        assert_eq!(a.prefix, b.prefix);
        assert_eq!(a.task_block, b.task_block);
        assert_ne!(a.tail, b.tail);
        assert_eq!(a.prefix_len(), b.prefix_len());
    }

    #[test]
    fn nothing_volatile_leaks_into_the_prefix() {
        let p = assemble(&parts("HISTORY-MARKER", "OBS-MARKER"));
        assert!(!p.prefix.contains("HISTORY-MARKER") && !p.prefix.contains("OBS-MARKER"));
        assert!(!p.task_block.contains("OBS-MARKER"));
        assert!(p.flatten().contains("OBS-MARKER"));
    }

    #[test]
    fn openai_shape_puts_prefix_first() {
        let m = assemble(&parts("h", "o")).to_openai();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[0]["content"], "SYS\n\nTOOLS");
        assert_eq!(m[1]["role"], "user");
        assert!(m[1]["content"].as_str().unwrap().ends_with("h\no"));
    }

    #[test]
    fn anthropic_shape_has_two_cache_breakpoints_and_an_uncached_tail() {
        let (system, msgs) = assemble(&parts("h", "o")).to_anthropic();
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
        let content = &msgs[0]["content"];
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
        assert!(content[1].get("cache_control").is_none(), "the volatile tail must not be a cache breakpoint");
    }

    #[test]
    fn caching_arithmetic_matches_the_design_document() {
        // Measured baseline prefix ~6,000 tokens; illustrative 1,500-token tail, 10 steps, cached reads at 10%.
        let plain = effective_tokens(6000, 1500, 10, 0.1, false);
        let cached = effective_tokens(6000, 1500, 10, 0.1, true);
        assert!((plain - 75_000.0).abs() < 1e-9 && (cached - 26_400.0).abs() < 1e-9);
        assert!((effective_tokens(6000, 1500, 1, 0.1, true) - 7500.0).abs() < 1e-9, "one step: caching cannot help");
        assert!(effective_tokens(1, 1, 0, 0.1, true).abs() < 1e-9);
    }

    fn log_prompt(min: usize) -> Prompt {
        Prompt {
            prefix: "SYS".into(),
            task_block: "task".into(),
            tail: "b0\nb1\nb2\nb3".into(),
            blocks: vec!["b0".into(), "b1".into(), "b2".into(), "b3".into()],
            cache: CachePlan {
                marked_blocks: 2,
                min_prefix_tokens: min,
                prefix_tokens: 200,
                task_tokens: 100,
                block_tokens: vec![300, 100, 100, 100],
            },
        }
    }

    #[test]
    fn the_last_two_blocks_of_a_log_are_marked_for_caching() {
        let (system, msgs) = log_prompt(0).to_anthropic();
        assert!(system[0].get("cache_control").is_some());
        let c = msgs[0]["content"].as_array().unwrap();
        let marked: Vec<bool> = c.iter().map(|p| p.get("cache_control").is_some()).collect();
        assert_eq!(marked, [true, false, false, true, true], "task block, then blocks b0..b3");
        assert_eq!(msgs.len(), 1, "one user message holds the whole log");
    }

    #[test]
    fn markers_below_the_smallest_cacheable_prefix_are_left_out() {
        // prefix 200, task block ends at 300, blocks end at 600, 700, 800, 900
        let (system, msgs) = log_prompt(512).to_anthropic();
        assert!(system[0].get("cache_control").is_none(), "200 tokens are not cached");
        let c = msgs[0]["content"].as_array().unwrap();
        assert!(c[0].get("cache_control").is_none(), "300 tokens are not cached");
        assert!(c[3].get("cache_control").is_some() && c[4].get("cache_control").is_some());
        // the stateless layout is unchanged when no minimum is known
        let (system, _) = assemble(&parts("h", "o")).to_anthropic();
        assert!(system[0].get("cache_control").is_some());
    }
}
