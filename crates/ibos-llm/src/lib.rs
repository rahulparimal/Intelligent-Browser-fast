//! Model gateway.
//!
//! One trait, [`Llm`], and three implementations: [`OpenAiCompat`] (OpenAI, Ollama, LM Studio, vLLM, ...),
//! [`Anthropic`] (with prompt-cache breakpoints from the context engine's layout) and [`ScriptedLlm`] for tests.
//!
//! Every request has a timeout. Transient failures (429, 5xx, timeouts, connection errors) are retried with exponential
//! backoff and `Retry-After` is honoured. API keys never appear in errors or logs.

mod anthropic;
pub mod net;
mod openai;
mod profile;
mod retry;
pub mod route;
mod scripted;

use async_trait::async_trait;
use ibos_ctx::Prompt;
use ibos_ctx::usage::Usage;

pub use anthropic::Anthropic;
pub use openai::OpenAiCompat;
pub use profile::{ModelProfile, Provider};
pub use retry::RetryPolicy;
pub use scripted::{FnLlm, ScriptedLlm};

/// What to send.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub prompt: Prompt,
    pub max_tokens: u32,
    pub temperature: f32,
    /// Reasoning effort, for providers that take one. `None` sends nothing. The OpenAI client sends it only to model names that
    /// are known to reason, and drops it once if the server refuses it.
    pub effort: Option<Effort>,
}

/// How hard a reasoning model is asked to think (`reasoning_effort` in the OpenAI API).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// `low`, `medium` or `high`, in any letter case.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// What came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatResponse {
    pub text: String,
    pub usage: Usage,
    pub stop: StopReason,
}

/// Why the model stopped. Only [`StopReason::End`] is a complete reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    End,
    /// Cut off by the output limit (thinking counts towards it).
    MaxTokens,
    /// Declined by the provider's safety systems.
    Refusal,
    /// Anything else the provider reported.
    Other(String),
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("the endpoint returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("could not reach the endpoint: {0}")]
    Transport(String),
    #[error("unexpected response from the endpoint: {0}")]
    Format(String),
    #[error("the reply was cut off by the output limit; it was not used")]
    Truncated,
    #[error("the model declined to answer (stop reason: {0})")]
    Refused(String),
    #[error("no scripted reply left")]
    ScriptExhausted,
}

impl LlmError {
    /// The endpoint says it does not know the model, or the key may not use it (404, or 400/403 naming the model).
    #[must_use]
    pub fn is_model_unavailable(&self) -> bool {
        let Self::Http { status, body } = self else { return false };
        let b = body.to_ascii_lowercase();
        match status {
            404 => true,
            400 | 403 => {
                b.contains("model_not_found")
                    || (b.contains("model")
                        && [
                            "does not exist",
                            "not found",
                            "do not have access",
                            "does not have access",
                            "invalid model",
                            "unknown model",
                        ]
                        .iter()
                        .any(|w| b.contains(w)))
            }
            _ => false,
        }
    }

    /// Worth retrying: rate limits, server errors and network trouble.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Http { status, .. } => *status == 429 || *status >= 500,
            Self::Transport(_) => true,
            Self::Format(_) | Self::ScriptExhausted | Self::Truncated | Self::Refused(_) => false,
        }
    }
}

#[async_trait]
pub trait Llm: Send + Sync {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError>;

    /// Whether a request for `model` carries the reasoning effort. `false` for a model the endpoint does not take it for (a model
    /// that does not reason, or one whose server refused it): the effort in a log must be the one that was sent.
    fn sends_effort(&self, _model: &str) -> bool {
        true
    }
}

impl ChatResponse {
    /// The reply, or the reason it must not be used: a reply that was cut off, or refused, is never handed on, even if its text
    /// happens to parse.
    ///
    /// # Errors
    /// [`LlmError::Truncated`] or [`LlmError::Refused`].
    pub fn complete(self) -> Result<Self, LlmError> {
        match &self.stop {
            StopReason::End => Ok(self),
            StopReason::MaxTokens => Err(LlmError::Truncated),
            StopReason::Refusal => Err(LlmError::Refused("refusal".into())),
            StopReason::Other(s) => Err(LlmError::Refused(s.clone())),
        }
    }
}

/// Trim a response body for inclusion in an error message.
pub(crate) fn clip(body: &str) -> String {
    let mut s: String = body.chars().take(300).collect();
    if body.chars().count() > 300 {
        s.push_str("...");
    }
    s
}
