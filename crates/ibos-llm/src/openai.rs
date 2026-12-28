use std::time::Duration;

use async_trait::async_trait;
use ibos_ctx::usage::Usage;
use serde_json::{Value, json};

use crate::retry::RetryPolicy;
use crate::{ChatRequest, ChatResponse, Llm, LlmError, clip};

/// Any OpenAI-compatible `/chat/completions` endpoint.
pub struct OpenAiCompat {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    retry: RetryPolicy,
    /// Models whose server refused `reasoning_effort`: it is not sent to them again in this run (C159).
    no_effort: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl std::fmt::Debug for OpenAiCompat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompat")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl OpenAiCompat {
    /// # Errors
    /// If the HTTP client cannot be constructed.
    pub fn new(base_url: &str, api_key: Option<String>, timeout: Duration) -> Result<Self, LlmError> {
        let http = crate::net::harden(reqwest::Client::builder().timeout(timeout), base_url)
            .build()
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: api_key.filter(|k| !k.is_empty()),
            retry: RetryPolicy::default(),
            no_effort: std::sync::Mutex::default(),
        })
    }

    #[must_use]
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// For a task that must not leave this computer: ask the endpoint (`GET /models`, no key, no task text) and refuse it if the
    /// answer carries the marks of a gateway that passes requests on (a `Via` header, `LiteLLM`, Helicone, Portkey, this repository's
    /// `record_proxy.py`). Only a mark that is there can be seen: a relay that adds none is not found, and an endpoint that does not
    /// answer is not refused.
    ///
    /// # Errors
    /// A sentence naming the mark.
    pub async fn refuse_if_relay(&self) -> Result<(), String> {
        let Ok(resp) = self.http.get(format!("{}/models", self.base_url)).send().await else { return Ok(()) };
        match relay_mark(resp.headers()) {
            Some(h) => Err(format!(
                "the server on {} passes requests on (its answer carries the header {h:?}); a confidential task is not given to it",
                self.base_url
            )),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn body(req: &ChatRequest) -> Value {
        Self::body_for(req, reasoning_model(&req.model), true, 1)
    }

    /// The request body. A reasoning model (o-series, gpt-5) takes `max_completion_tokens`, which also covers the tokens it thinks
    /// with, and refuses `temperature`; every other server gets `max_tokens` and `temperature`, which all of them accept.
    ///
    /// `reasoning_effort` is added only when the request has an effort, the form is the reasoning one (so the model name is one that
    /// reasons) and `with_effort` is set; a server that refuses it is asked again without it.
    fn body_for(req: &ChatRequest, reasoning: bool, with_effort: bool, boost: u32) -> Value {
        let messages = req.prompt.to_openai();
        if reasoning {
            let mut b = json!({"model": req.model, "messages": messages, "max_completion_tokens": reasoning_budget(req, boost)});
            if let Some(e) = req.effort.filter(|_| with_effort) {
                b["reasoning_effort"] = json!(e.as_str());
            }
            b
        } else {
            json!({"model": req.model, "messages": messages, "max_tokens": req.max_tokens, "temperature": req.temperature})
        }
    }

    pub(crate) fn parse(v: &Value) -> Result<ChatResponse, LlmError> {
        let text = v["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| LlmError::Format("missing choices[0].message.content".into()))?;
        let u = &v["usage"];
        Ok(ChatResponse {
            text: text.to_owned(),
            usage: Usage {
                prompt: u["prompt_tokens"].as_u64().unwrap_or(0),
                completion: u["completion_tokens"].as_u64().unwrap_or(0),
                cached_prompt: u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                cache_write: 0,
            },
            stop: match v["choices"][0]["finish_reason"].as_str() {
                Some("stop") | None => crate::StopReason::End,
                Some("length") => crate::StopReason::MaxTokens,
                Some("content_filter") => crate::StopReason::Refusal,
                Some(other) => crate::StopReason::Other(other.to_owned()),
            },
        })
    }
}

#[async_trait]
impl Llm for OpenAiCompat {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let reasoning = reasoning_model(&req.model);
        let mut with_effort = req.effort.is_some() && reasoning && self.effort_allowed(&req.model);
        let (mut flipped, mut boost, mut spent) = (false, 1u32, Usage::default());
        loop {
            match self.chat_with(req, reasoning != flipped, with_effort, boost).await {
                // C156: thinking used up the limit. Ask once more with more room (and count what the cut-off reply cost).
                Ok(mut r) if r.stop == crate::StopReason::MaxTokens && reasoning != flipped && boost == 1 => {
                    if reasoning_budget(req, 1) >= MAX_REASONING_BUDGET {
                        r.usage = add_usage(spent, r.usage);
                        return r.complete();
                    }
                    spent = add_usage(spent, r.usage);
                    boost = TRUNCATION_BOOST;
                }
                Ok(mut r) => {
                    r.usage = add_usage(spent, r.usage);
                    return r.complete();
                }
                // the server does not take `reasoning_effort` (a model that does not reason, a proxy): once more without it, and
                // not asked again for this model (C159)
                Err(LlmError::Http { status, body }) if with_effort && effort_refused(status, &body) => {
                    with_effort = false;
                    self.no_effort.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(req.model.clone());
                }
                // a server that does not know the form chosen for this model name (a new model, a proxy that renames models) is
                // asked once more with the other form
                Err(LlmError::Http { status, body }) if !flipped && parameter_refused(status, &body, reasoning) => {
                    flipped = true;
                    with_effort = false;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn sends_effort(&self, model: &str) -> bool {
        reasoning_model(model) && self.effort_allowed(model)
    }
}

impl OpenAiCompat {
    fn effort_allowed(&self, model: &str) -> bool {
        !self.no_effort.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(model)
    }

    /// One request (with the retry policy for transient trouble). The reply is returned as it came: whether a cut-off reply may be
    /// used is decided by the caller.
    async fn chat_with(
        &self,
        req: &ChatRequest,
        reasoning: bool,
        with_effort: bool,
        boost: u32,
    ) -> Result<ChatResponse, LlmError> {
        let body = Self::body_for(req, reasoning, with_effort, boost);
        self.retry
            .run(|| async {
                let mut r = self.http.post(format!("{}/chat/completions", self.base_url)).json(&body);
                if let Some(k) = &self.api_key {
                    r = r.bearer_auth(k);
                }
                let resp = r
                    .send()
                    .await
                    .map_err(|e| (LlmError::Transport(redact(&e.to_string(), self.api_key.as_deref())), None))?;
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
                        LlmError::Http { status: status.as_u16(), body: clip(&redact(&text, self.api_key.as_deref())) },
                        retry_after,
                    ));
                }
                let v: Value = serde_json::from_str(&text).map_err(|e| (LlmError::Format(e.to_string()), None))?;
                Self::parse(&v).map_err(|e| (e, None))
            })
            .await
    }
}

/// The name of a response header that says the answer came through a gateway, if there is one.
pub(crate) fn relay_mark(h: &reqwest::header::HeaderMap) -> Option<String> {
    h.keys().map(|k| k.as_str().to_owned()).find(|k| {
        matches!(k.as_str(), "via" | "forwarded" | "x-intelli-relay")
            || ["x-litellm-", "helicone-", "x-portkey-", "x-forwarded-"].iter().any(|p| k.starts_with(p))
    })
}

/// Models that only take the newer parameter set: `o1`, `o3`, `o4-mini`, `gpt-5` and what follows them (`gpt-6...`), with or
/// without a vendor prefix (`openai/o3`). Only these are sent `reasoning_effort`.
pub(crate) fn reasoning_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    let gpt_generation = m
        .strip_prefix("gpt-")
        .map(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>())
        .and_then(|d| d.parse::<u32>().ok());
    gpt_generation.is_some_and(|g| g >= 5)
        || m.strip_prefix('o').is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// The most `max_completion_tokens` that is ever asked for.
const MAX_REASONING_BUDGET: u32 = 32_768;
/// How many times larger the limit is when a reply was cut off.
const TRUNCATION_BOOST: u32 = 4;

/// `max_completion_tokens` for a reasoning model: thinking counts towards it, so the more effort is asked, the more room it gets
/// (x1 low or none, x2 medium, x4 high, on a floor of 2048). `boost` multiplies it again after a cut-off reply.
fn reasoning_budget(req: &ChatRequest, boost: u32) -> u32 {
    let scale = match req.effort {
        Some(crate::Effort::Medium) => 2,
        Some(crate::Effort::High) => 4,
        _ => 1,
    };
    req.max_tokens.max(2048).saturating_mul(scale).saturating_mul(boost).min(MAX_REASONING_BUDGET)
}

fn add_usage(a: Usage, b: Usage) -> Usage {
    Usage {
        prompt: a.prompt + b.prompt,
        completion: a.completion + b.completion,
        cached_prompt: a.cached_prompt + b.cached_prompt,
        cache_write: a.cache_write + b.cache_write,
    }
}

/// Whether a refusal says that the server does not take `reasoning_effort` (status 400 or 422, either spelling).
fn effort_refused(status: u16, body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    matches!(status, 400 | 422)
        && (b.contains("reasoning_effort") || b.contains("reasoning.effort") || b.contains("reasoning"))
}

/// Whether a refusal says that the request has a parameter this server does not take, and which of the two forms to try instead.
fn parameter_refused(status: u16, body: &str, tried_reasoning: bool) -> bool {
    if status != 400 {
        return false;
    }
    let b = body.to_ascii_lowercase();
    if tried_reasoning {
        b.contains("max_completion_tokens")
    } else {
        b.contains("max_tokens") || b.contains("temperature")
    }
}

/// Remove the API key from text that may be shown to the user or logged.
pub(crate) fn redact(text: &str, key: Option<&str>) -> String {
    match key {
        Some(k) if k.len() >= 8 => text.replace(k, "<redacted>"),
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_headers_are_recognised() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("content-type", "application/json".parse().unwrap());
        assert_eq!(relay_mark(&h), None);
        for name in ["via", "x-intelli-relay", "x-litellm-call-id", "helicone-id", "x-portkey-trace-id"] {
            let mut h = h.clone();
            h.insert(reqwest::header::HeaderName::from_static(name), "1".parse().unwrap());
            assert_eq!(relay_mark(&h).as_deref(), Some(name));
        }
    }

    #[test]
    fn parses_usage_including_cached_tokens() {
        let v = json!({"choices": [{"message": {"content": "hi"}}], "usage": {"prompt_tokens": 1000, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 900}}});
        let r = OpenAiCompat::parse(&v).unwrap();
        assert_eq!(
            (r.text.as_str(), r.usage),
            ("hi", Usage { prompt: 1000, completion: 20, cached_prompt: 900, cache_write: 0 })
        );
        assert_eq!(
            OpenAiCompat::parse(&json!({"choices": [{"message": {"content": "x"}}]})).unwrap().usage,
            Usage::default()
        );
        assert!(matches!(OpenAiCompat::parse(&json!({"choices": []})), Err(LlmError::Format(_))));
    }

    #[test]
    fn a_reasoning_model_gets_max_completion_tokens_and_no_temperature_and_others_the_old_form() {
        let req = |model: &str| ChatRequest {
            model: model.into(),
            prompt: crate::Prompt { tail: "x".into(), ..crate::Prompt::default() },
            max_tokens: 300,
            temperature: 0.2,
            effort: None,
        };
        for m in [
            "o1",
            "o3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5-mini",
            "openai/o3",
            "gpt-6-luna",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
        ] {
            let b = OpenAiCompat::body(&req(m));
            assert!(b.get("temperature").is_none() && b.get("max_tokens").is_none(), "{m}: {b}");
            assert_eq!(b["max_completion_tokens"], 2048, "{m}");
        }
        for m in ["gpt-4o", "gpt-4.1", "gpt-", "gpt-x", "llama3", "mistral-large", "ollama/orca", "omni-1"] {
            let b = OpenAiCompat::body(&req(m));
            assert_eq!(b["max_tokens"].as_u64(), Some(300), "{m}");
            assert!((b["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6, "{m}");
            assert!(b.get("max_completion_tokens").is_none(), "{m}");
        }
        assert!(
            effort_refused(400, "Unrecognized request argument: reasoning_effort")
                && !effort_refused(500, "reasoning_effort")
        );
        assert!(parameter_refused(400, "Unsupported parameter: 'max_tokens' is not supported", false));
        assert!(parameter_refused(400, "Unsupported value: 'temperature'", false));
        assert!(parameter_refused(400, "unknown field max_completion_tokens", true));
        assert!(!parameter_refused(401, "max_tokens", false) && !parameter_refused(400, "bad key", false));
    }

    #[test]
    fn reasoning_effort_is_sent_only_to_reasoning_models_and_only_when_asked() {
        let req = |model: &str, effort| ChatRequest {
            model: model.into(),
            prompt: crate::Prompt { tail: "x".into(), ..crate::Prompt::default() },
            max_tokens: 300,
            temperature: 0.0,
            effort,
        };
        for e in [crate::Effort::Low, crate::Effort::Medium, crate::Effort::High] {
            let b = OpenAiCompat::body(&req("gpt-6.2-sol", Some(e)));
            assert_eq!(b["reasoning_effort"], e.as_str());
            assert!(OpenAiCompat::body(&req("gpt-4o", Some(e))).get("reasoning_effort").is_none());
        }
        assert!(OpenAiCompat::body(&req("gpt-6-luna", None)).get("reasoning_effort").is_none());
        // the retry body: same request, parameter dropped
        let b = OpenAiCompat::body_for(&req("gpt-6-luna", Some(crate::Effort::High)), true, false, 1);
        assert!(b.get("reasoning_effort").is_none() && b["max_completion_tokens"] == 8192);
    }

    #[test]
    fn a_length_stop_is_a_truncated_reply() {
        let v = json!({"choices": [{"message": {"content": "{\"a\":"}, "finish_reason": "length"}]});
        assert!(matches!(OpenAiCompat::parse(&v).unwrap().complete(), Err(LlmError::Truncated)));
        let body = OpenAiCompat::body(&crate::ChatRequest {
            model: "m".into(),
            prompt: ibos_ctx::Prompt::default(),
            max_tokens: 5,
            temperature: 0.0,
            effort: None,
        });
        assert_eq!(body["temperature"].as_f64(), Some(0.0), "OpenAI-compatible endpoints keep the old body");
    }

    #[test]
    fn redaction_and_debug_never_leak_the_key() {
        assert_eq!(redact("bad key sk-abcdefgh1234", Some("sk-abcdefgh1234")), "bad key <redacted>");
        let c = OpenAiCompat::new("http://x/v1/", Some("sk-abcdefgh1234".into()), Duration::from_secs(5)).unwrap();
        assert!(!format!("{c:?}").contains("sk-abcdefgh1234") && c.base_url == "http://x/v1");
    }
}
