use std::time::Duration;

use async_trait::async_trait;
use ibos_ctx::usage::Usage;
use serde_json::{Value, json};

use crate::openai::redact;
use crate::retry::RetryPolicy;
use crate::{ChatRequest, ChatResponse, Llm, LlmError, ModelProfile, Provider, StopReason, clip};

const VERSION: &str = "2023-06-01";

/// The Anthropic Messages API. The prompt's stable prefix and task block carry `cache_control` breakpoints, so later steps
/// read them from the provider's cache.
pub struct Anthropic {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    retry: RetryPolicy,
}

impl std::fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Anthropic")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Anthropic {
    /// # Errors
    /// If the HTTP client cannot be constructed.
    pub fn new(api_key: &str, timeout: Duration) -> Result<Self, LlmError> {
        Self::with_base_url("https://api.anthropic.com", api_key, timeout)
    }

    /// # Errors
    /// If the HTTP client cannot be constructed.
    pub fn with_base_url(base_url: &str, api_key: &str, timeout: Duration) -> Result<Self, LlmError> {
        let http = crate::net::harden(reqwest::Client::builder().timeout(timeout), base_url)
            .build()
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: api_key.to_owned(),
            retry: RetryPolicy::default(),
        })
    }

    #[must_use]
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub(crate) fn body(req: &ChatRequest) -> Value {
        let (system, messages) = req.prompt.to_anthropic();
        let p = ModelProfile::for_model(Provider::Anthropic, &req.model);
        let mut body = json!({"model": req.model, "max_tokens": req.max_tokens.max(p.min_output_tokens), "system": system, "messages": messages});
        if p.send_temperature {
            body["temperature"] = json!(req.temperature);
        }
        if let Some(effort) = p.effort {
            body["output_config"] = json!({"effort": effort});
        }
        body
    }

    pub(crate) fn parse(v: &Value) -> Result<ChatResponse, LlmError> {
        let text: String = v["content"]
            .as_array()
            .ok_or_else(|| LlmError::Format("missing content".into()))?
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let u = &v["usage"];
        let (fresh, read, created) = (
            u["input_tokens"].as_u64().unwrap_or(0),
            u["cache_read_input_tokens"].as_u64().unwrap_or(0),
            u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        );
        // Anthropic reports uncached, cache-read and cache-write input separately; the prompt is all three.
        let stop = match v["stop_reason"].as_str() {
            Some("end_turn" | "stop_sequence") | None => StopReason::End,
            Some("max_tokens") => StopReason::MaxTokens,
            Some("refusal") => StopReason::Refusal,
            Some(other) => StopReason::Other(other.to_owned()),
        };
        Ok(ChatResponse {
            text,
            usage: Usage {
                prompt: fresh + read + created,
                completion: u["output_tokens"].as_u64().unwrap_or(0),
                cached_prompt: read,
                cache_write: created,
            },
            stop,
        })
    }
}

#[async_trait]
impl Llm for Anthropic {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let body = Self::body(req);
        self.retry
            .run(|| async {
                let resp = self
                    .http
                    .post(format!("{}/v1/messages", self.base_url))
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", VERSION)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| (LlmError::Transport(redact(&e.to_string(), Some(&self.api_key))), None))?;
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);
                let text = resp.text().await.map_err(|e| (LlmError::Transport(e.to_string()), None))?;
                if !status.is_success() {
                    return Err((
                        LlmError::Http { status: status.as_u16(), body: clip(&redact(&text, Some(&self.api_key))) },
                        retry_after,
                    ));
                }
                let v: Value = serde_json::from_str(&text).map_err(|e| (LlmError::Format(e.to_string()), None))?;
                Self::parse(&v).and_then(ChatResponse::complete).map_err(|e| (e, None))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use ibos_ctx::prompt::{Parts, assemble};

    use super::*;

    fn req() -> ChatRequest {
        let prompt = assemble(&Parts {
            system: "SYS",
            tools: "T",
            skills: "",
            task: "t",
            ledger: "",
            history: "h",
            observation: "o",
        });
        ChatRequest { model: "m".into(), prompt, max_tokens: 100, temperature: 0.0, effort: None }
    }

    #[test]
    fn request_carries_cache_breakpoints() {
        let b = Anthropic::body(&req());
        assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(b["messages"][0]["content"][1].get("cache_control").is_none());
        assert_eq!(b["max_tokens"], 100);
    }

    fn with_model(model: &str, max_tokens: u32) -> ChatRequest {
        ChatRequest { model: model.into(), max_tokens, ..req() }
    }

    #[test]
    fn golden_body_for_a_current_claude_model() {
        let b = Anthropic::body(&with_model("claude-sonnet-5-5", 256));
        assert!(b.get("temperature").is_none(), "current Claude models reject sampling parameters");
        assert_eq!(b["output_config"], json!({"effort": "low"}));
        assert_eq!(b["max_tokens"], 2048, "thinking counts towards the limit: never below 2,048");
        assert_eq!(Anthropic::body(&with_model("claude-opus-5-6", 8000))["max_tokens"], 8000);
        let mut keys: Vec<_> = b.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["max_tokens", "messages", "model", "output_config", "system"]);
    }

    #[test]
    fn golden_body_for_older_and_unknown_models_keeps_temperature_and_adds_nothing() {
        for m in ["claude-sonnet-4-6", "mystery-model"] {
            let b = Anthropic::body(&with_model(m, 256));
            assert_eq!((b["temperature"].as_f64(), b["max_tokens"].as_u64()), (Some(0.0), Some(256)), "{m}");
            assert!(b.get("output_config").is_none(), "{m}");
        }
    }

    #[test]
    fn a_cut_off_or_refused_reply_is_never_handed_on() {
        let cut = json!({"content": [{"type": "text", "text": "{\"a\":\"back\"}"}], "stop_reason": "max_tokens", "usage": {}});
        let r = Anthropic::parse(&cut).unwrap();
        assert!(matches!(r.complete(), Err(LlmError::Truncated)), "text that parses is still not used");
        let no = json!({"content": [], "stop_reason": "refusal", "usage": {}});
        assert!(matches!(Anthropic::parse(&no).unwrap().complete(), Err(LlmError::Refused(_))));
        let ok = json!({"content": [{"type": "text", "text": "x"}], "stop_reason": "end_turn", "usage": {}});
        assert!(Anthropic::parse(&ok).unwrap().complete().is_ok());
    }

    #[test]
    fn usage_sums_fresh_read_and_written_input() {
        let v = json!({"content": [{"type": "text", "text": "he"}, {"type": "text", "text": "llo"}], "usage": {"input_tokens": 50, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 100, "output_tokens": 7}});
        let r = Anthropic::parse(&v).unwrap();
        assert_eq!(
            (r.text.as_str(), r.usage),
            ("hello", Usage { prompt: 1050, completion: 7, cached_prompt: 900, cache_write: 100 })
        );
        assert!(Anthropic::parse(&json!({})).is_err());
    }
}
