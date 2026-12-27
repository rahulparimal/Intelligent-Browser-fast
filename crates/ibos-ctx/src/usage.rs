//! Token usage accounting, including prompt-cache hits as reported by the provider.

use serde::{Deserialize, Serialize};

/// Usage for one model call, as reported by the provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
    /// Prompt tokens served from the provider's cache (a subset of `prompt`).
    pub cached_prompt: u64,
    /// Prompt tokens written to the provider's cache (a subset of `prompt`, billed at the write price).
    #[serde(default)]
    pub cache_write: u64,
}

impl Usage {
    /// What the call costs in ordinary-input tokens under `terms`: cached reads and cache writes at their prices, the rest at 1.0,
    /// plus the completion. Under [`CacheTerms::NONE`] this is `prompt + completion`.
    pub fn weighted(&self, terms: &crate::log::CacheTerms) -> u64 {
        let cached = self.cached_prompt.min(self.prompt);
        let written = self.cache_write.min(self.prompt - cached);
        let fresh = self.prompt - cached - written;
        let w = fresh as f64 + cached as f64 * terms.read + written as f64 * terms.write + self.completion as f64;
        w.round() as u64
    }
}

/// Calls and usage of one model within a task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelUsage {
    pub calls: u64,
    pub usage: Usage,
}

/// Accumulates usage over a task, in total and per model (a provider's cache belongs to one model, so the numbers of two models
/// are never added into one hit rate).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageLedger {
    calls: u64,
    total: Usage,
    by_model: std::collections::BTreeMap<String, ModelUsage>,
}

impl UsageLedger {
    pub fn add(&mut self, u: Usage) {
        self.calls += 1;
        self.total.prompt += u.prompt;
        self.total.completion += u.completion;
        self.total.cached_prompt += u.cached_prompt.min(u.prompt);
        self.total.cache_write += u.cache_write.min(u.prompt.saturating_sub(u.cached_prompt));
    }

    /// As [`UsageLedger::add`], and also under `model`.
    pub fn add_for(&mut self, model: &str, u: Usage) {
        let mut one = UsageLedger::default();
        one.add(u);
        let e = self.by_model.entry(model.to_owned()).or_default();
        e.calls += 1;
        e.usage.prompt += one.total.prompt;
        e.usage.completion += one.total.completion;
        e.usage.cached_prompt += one.total.cached_prompt;
        e.usage.cache_write += one.total.cache_write;
        self.add(u);
    }

    /// Usage by model name, for the calls recorded with [`UsageLedger::add_for`].
    pub fn by_model(&self) -> &std::collections::BTreeMap<String, ModelUsage> {
        &self.by_model
    }

    pub fn calls(&self) -> u64 {
        self.calls
    }

    pub fn total(&self) -> Usage {
        self.total
    }

    /// Fraction of prompt tokens served from cache, `0.0` before any call.
    pub fn cache_hit_rate(&self) -> f64 {
        if self.total.prompt == 0 { 0.0 } else { self.total.cached_prompt as f64 / self.total.prompt as f64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_rate_and_clamping() {
        let mut l = UsageLedger::default();
        assert!(l.cache_hit_rate().abs() < f64::EPSILON);
        l.add(Usage { prompt: 1000, completion: 50, cached_prompt: 0, cache_write: 0 });
        l.add(Usage { prompt: 1000, completion: 50, cached_prompt: 900, cache_write: 0 });
        l.add(Usage { prompt: 100, completion: 5, cached_prompt: 5000, cache_write: 0 });
        assert_eq!(l.calls(), 3);
        assert_eq!(l.total().cached_prompt, 1000, "cached tokens can never exceed the prompt");
        assert!((l.cache_hit_rate() - 1000.0 / 2100.0).abs() < 1e-12);
    }

    #[test]
    fn usage_is_kept_per_model_and_sums_to_the_total() {
        let mut l = UsageLedger::default();
        l.add_for("a", Usage { prompt: 100, completion: 5, cached_prompt: 80, cache_write: 0 });
        l.add_for("b", Usage { prompt: 200, completion: 7, cached_prompt: 0, cache_write: 0 });
        l.add_for("a", Usage { prompt: 100, completion: 5, cached_prompt: 90, cache_write: 0 });
        let m = l.by_model();
        assert_eq!((m["a"].calls, m["a"].usage.prompt, m["a"].usage.cached_prompt), (2, 200, 170));
        assert_eq!((m["b"].calls, m["b"].usage.cached_prompt), (1, 0), "b's cache is not credited with a's hits");
        assert_eq!((l.calls(), l.total().prompt, l.total().completion), (3, 400, 17));
    }
}
