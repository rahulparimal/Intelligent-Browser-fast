//! What differs between providers and models: which request parameters are accepted, the smallest output limit that does not cut
//! replies off, and whether (and how cheaply) a repeated prompt prefix is served from the provider's cache.
//!
//! Prices are in units of the normal input price. They come from the providers' documentation as of the build date and are checked
//! by the golden request tests; a model this table does not know gets conservative defaults and **no assumed discount**, so the
//! agent never counts on a cache saving it may not get.

/// The wire format a profile applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAiCompat,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelProfile {
    /// Send `temperature`. Current Claude models reject non-default values with HTTP 400, so it is left out.
    pub send_temperature: bool,
    /// `output_config.effort` for models that think by default; thinking counts towards the output limit.
    pub effort: Option<&'static str>,
    /// The output limit is never lower than this: a reply cut off by the limit is never executed, so a low limit only wastes calls.
    pub min_output_tokens: u32,
    /// Smallest prompt prefix, in tokens, that the provider will cache. `None`: no cache is assumed.
    pub cache_min_prefix: Option<usize>,
    /// Price of a cached read, in units of the normal input price.
    pub cache_read: f64,
    /// Price of writing the cache.
    pub cache_write: f64,
}

/// `(model name, smallest cacheable prefix in tokens, price of a cached read)` per Claude model, from the provider's documentation.
/// Names are matched as prefixes that end at a `-` (so a dated name matches, and `claude-fable-5-20260101` is not `claude-fable-5-2`) and the longest match wins: `claude-opus-5-6` before `claude-opus-5`.
const CLAUDE_CACHE: &[(&str, usize, f64)] = &[
    ("claude-fable-5-1", 512, 0.025),
    ("claude-fable-5-2", 512, 0.025),
    ("claude-mythos-5-1", 512, 0.025),
    ("claude-mythos-5-2", 512, 0.025),
    ("claude-opus-5-5", 512, 0.05),
    ("claude-opus-5-6", 512, 0.05),
    ("claude-sonnet-5-5", 512, 0.05),
    ("claude-sonnet-5-6", 512, 0.05),
    ("claude-opus-5", 512, 0.1),
    ("claude-fable-5", 512, 0.1),
    ("claude-mythos-5", 512, 0.1),
    ("claude-haiku-5", 512, 0.1),
    ("claude-sonnet-5", 1024, 0.1),
    ("claude-sonnet-4-6", 1024, 0.1),
    ("claude-opus-4-8", 1024, 0.1),
    ("claude-opus-4-7", 2048, 0.1),
    ("claude-opus-4-6", 4096, 0.1),
    ("claude-opus-4-5", 4096, 0.1),
    ("claude-haiku-4-5", 4096, 0.1),
];

impl ModelProfile {
    /// No assumed discount; the parameters every provider accepts.
    pub const CONSERVATIVE: Self = Self {
        send_temperature: true,
        effort: None,
        min_output_tokens: 0,
        cache_min_prefix: None,
        cache_read: 1.0,
        cache_write: 1.0,
    };

    pub fn for_model(provider: Provider, model: &str) -> Self {
        match provider {
            Provider::OpenAiCompat => Self::CONSERVATIVE,
            Provider::Anthropic => {
                let m = model.to_ascii_lowercase();
                if !m.starts_with("claude-") {
                    return Self::CONSERVATIVE;
                }
                // Claude 5 family (Fable, Mythos, Opus 5.x, Sonnet 5.x, Haiku 5.x) and Opus 4.7 and later: no sampling parameters,
                // thinking on by default.
                let current = [
                    "claude-fable",
                    "claude-mythos",
                    "claude-opus-5",
                    "claude-sonnet-5",
                    "claude-haiku-5",
                    "claude-opus-4-7",
                    "claude-opus-4-8",
                ]
                .iter()
                .any(|p| m.starts_with(p));
                let (cache_min_prefix, cache_read) = Self::claude_cache(&m);
                let base = Self {
                    cache_min_prefix: Some(cache_min_prefix),
                    cache_read,
                    cache_write: 1.25,
                    ..Self::CONSERVATIVE
                };
                if current {
                    Self { send_temperature: false, effort: Some("low"), min_output_tokens: 2048, ..base }
                } else {
                    // older Claude: sampling parameters still accepted
                    base
                }
            }
        }
    }

    /// The smallest cacheable prefix (tokens) and the price of a cached read for a Claude model, by the longest name in
    /// [`CLAUDE_CACHE`] that the model starts with. A Claude model that is not listed gets the largest minimum and the usual 10%:
    /// the agent never counts on a saving it may not get.
    fn claude_cache(model: &str) -> (usize, f64) {
        CLAUDE_CACHE
            .iter()
            .filter(|(name, _, _)| {
                model.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '@', ':', '.']))
            })
            .max_by_key(|(name, _, _)| name.len())
            .map_or((4096, 0.1), |&(_, min, read)| (min, read))
    }

    /// Whether a prefix of `tokens` tokens is cached at all.
    pub fn caches(&self, tokens: usize) -> bool {
        self.cache_min_prefix.is_some_and(|m| tokens >= m) && self.cache_read < 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_claude_models_omit_temperature_and_get_room_to_think() {
        for m in ["claude-sonnet-5-5", "claude-opus-5-6", "claude-fable-5-2", "claude-haiku-5-5", "claude-opus-4-8"] {
            let p = ModelProfile::for_model(Provider::Anthropic, m);
            assert!(!p.send_temperature && p.effort == Some("low") && p.min_output_tokens >= 2048, "{m}");
            assert!(p.caches(5000), "{m}");
        }
    }

    /// C77: every row of the table, by its own numbers; dated names match their model; the longest name wins.
    #[test]
    fn every_claude_model_has_its_own_cache_minimum_and_price() {
        let rows: &[(&str, usize, f64)] = &[
            ("claude-fable-5-1", 512, 0.025),
            ("claude-fable-5-2", 512, 0.025),
            ("claude-mythos-5-1", 512, 0.025),
            ("claude-mythos-5-2", 512, 0.025),
            ("claude-opus-5-5", 512, 0.05),
            ("claude-opus-5-6", 512, 0.05),
            ("claude-sonnet-5-5", 512, 0.05),
            ("claude-sonnet-5-6", 512, 0.05),
            ("claude-opus-5", 512, 0.1),
            ("claude-fable-5", 512, 0.1),
            ("claude-mythos-5", 512, 0.1),
            ("claude-haiku-5-5", 512, 0.1),
            ("claude-haiku-5", 512, 0.1),
            ("claude-sonnet-5", 1024, 0.1),
            ("claude-sonnet-4-6", 1024, 0.1),
            ("claude-opus-4-8", 1024, 0.1),
            ("claude-opus-4-7", 2048, 0.1),
            ("claude-opus-4-6", 4096, 0.1),
            ("claude-opus-4-5", 4096, 0.1),
            ("claude-haiku-4-5", 4096, 0.1),
            // not listed: the largest minimum and the usual 10%
            ("claude-sonnet-3-7", 4096, 0.1),
            ("claude-future-9", 4096, 0.1),
        ];
        for &(m, min, read) in rows {
            for name in [m.to_owned(), format!("{m}-20260101"), m.to_uppercase()] {
                let p = ModelProfile::for_model(Provider::Anthropic, &name);
                assert_eq!(p.cache_min_prefix, Some(min), "{name}");
                assert!((p.cache_read - read).abs() < 1e-9, "{name}: {}", p.cache_read);
                assert!((p.cache_write - 1.25).abs() < 1e-9, "{name}");
                assert!(p.caches(min) && !p.caches(min - 1), "{name}");
            }
        }
        // the longest name wins: 5.6 is not "Opus 5"
        let a = ModelProfile::for_model(Provider::Anthropic, "claude-opus-5-6");
        let b = ModelProfile::for_model(Provider::Anthropic, "claude-opus-5");
        assert!(a.cache_read < b.cache_read);
        // OpenAI keeps the conservative profile whatever the name says
        assert_eq!(ModelProfile::for_model(Provider::OpenAiCompat, "claude-opus-5-6"), ModelProfile::CONSERVATIVE);
    }

    #[test]
    fn unknown_models_get_no_assumed_discount() {
        for (prov, m) in [
            (Provider::Anthropic, "some-new-model"),
            (Provider::OpenAiCompat, "gpt-x"),
            (Provider::OpenAiCompat, "llama3"),
        ] {
            let p = ModelProfile::for_model(prov, m);
            assert_eq!(p, ModelProfile::CONSERVATIVE);
            assert!(!p.caches(1_000_000));
        }
        let old = ModelProfile::for_model(Provider::Anthropic, "claude-sonnet-4-6");
        assert!(old.send_temperature && old.effort.is_none() && old.caches(2000) && !old.caches(900));
    }
}
