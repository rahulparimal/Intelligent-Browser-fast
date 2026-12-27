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
                // Claude 5 family (Fable, Mythos, Opus 5.x, Sonnet 5.x, Haiku 5.x) and Opus 4.7 and later: no sampling parameters,
                // thinking on by default, 512-token cache minimum, cached reads at 5% and writes at 125%.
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
                if current {
                    Self {
                        send_temperature: false,
                        effort: Some("low"),
                        min_output_tokens: 2048,
                        cache_min_prefix: Some(512),
                        cache_read: 0.05,
                        cache_write: 1.25,
                    }
                } else if m.starts_with("claude-") {
                    // older Claude: sampling parameters still accepted; the smallest cacheable prefix is 1,024 to 4,096 tokens
                    // depending on the model, so assume the largest; reads at 10%
                    Self { cache_min_prefix: Some(4096), cache_read: 0.1, cache_write: 1.25, ..Self::CONSERVATIVE }
                } else {
                    Self::CONSERVATIVE
                }
            }
        }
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
            assert!(p.caches(600) && !p.caches(400), "{m}");
        }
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
        assert!(old.send_temperature && old.effort.is_none() && !old.caches(2000) && old.caches(5000));
    }
}
