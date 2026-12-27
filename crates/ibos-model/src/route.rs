//! Which model may see a task.
//!
//! **Invariant:** a confidential task is only ever sent to the local model. If there is no local model, or it fails, the task
//! fails; it is never retried on a hosted model. A task that the user has marked as allowed for hosted models may use either, with
//! the hosted one preferred.
//!
//! "Confidential" is [`Sensitivity::Confidential`], the same label the document index uses, and it is the default: anything not
//! explicitly marked hosted-allowed is confidential.

use std::sync::Arc;

use async_trait::async_trait;
use ibos_llm::{ChatRequest, ChatResponse, Llm, LlmError};
use ibos_search::sensitivity::Sensitivity;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RouteError {
    #[error(
        "this task is confidential and no local model is available. It will not be sent to a hosted model. Install the local model with `intelli-rust model install --yes`, or mark the data as allowed for hosted models"
    )]
    NoLocalModel,
    #[error("no model is configured")]
    NoModel,
}

#[derive(Clone, Default)]
pub struct Router {
    local: Option<Arc<dyn Llm>>,
    hosted: Option<Arc<dyn Llm>>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router").field("local", &self.local.is_some()).field("hosted", &self.hosted.is_some()).finish()
    }
}

impl Router {
    pub fn new(local: Option<Arc<dyn Llm>>, hosted: Option<Arc<dyn Llm>>) -> Self {
        Self { local, hosted }
    }

    /// The model for a task of this sensitivity.
    ///
    /// # Errors
    /// [`RouteError::NoLocalModel`] for a confidential task without a local model; [`RouteError::NoModel`] when nothing is set.
    pub fn pick(&self, s: Sensitivity) -> Result<Arc<dyn Llm>, RouteError> {
        match s {
            Sensitivity::Confidential => self.local.clone().ok_or(RouteError::NoLocalModel),
            Sensitivity::HostedAllowed => self.hosted.clone().or_else(|| self.local.clone()).ok_or(RouteError::NoModel),
        }
    }

    /// An [`Llm`] fixed to one sensitivity, for handing to the agent.
    ///
    /// # Errors
    /// As [`Router::pick`].
    pub fn for_task(&self, s: Sensitivity) -> Result<Routed, RouteError> {
        Ok(Routed { inner: self.pick(s)?, sensitivity: s })
    }
}

/// The model chosen for one task. It holds only that one model, so nothing it does can reach the other.
#[derive(Clone)]
pub struct Routed {
    inner: Arc<dyn Llm>,
    sensitivity: Sensitivity,
}

impl std::fmt::Debug for Routed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routed").field("sensitivity", &self.sensitivity).finish_non_exhaustive()
    }
}

#[async_trait]
impl Llm for Routed {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.inner.chat(req).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ibos_ctx::Prompt;
    use ibos_ctx::usage::Usage;
    use ibos_llm::StopReason;

    use super::*;

    struct Counting {
        calls: AtomicUsize,
        fail: bool,
    }

    #[async_trait]
    impl Llm for Counting {
        async fn chat(&self, _: &ChatRequest) -> Result<ChatResponse, LlmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(LlmError::Transport("down".into()));
            }
            Ok(ChatResponse { text: "ok".into(), usage: Usage::default(), stop: StopReason::End })
        }
    }

    fn req() -> ChatRequest {
        ChatRequest { model: "m".into(), prompt: Prompt::default(), max_tokens: 10, temperature: 0.0, effort: None }
    }

    fn mk(fail: bool) -> Arc<Counting> {
        Arc::new(Counting { calls: AtomicUsize::new(0), fail })
    }

    #[tokio::test]
    async fn confidential_goes_to_the_local_model_only() {
        let (local, hosted) = (mk(false), mk(false));
        let r = Router::new(Some(local.clone()), Some(hosted.clone()));
        r.for_task(Sensitivity::Confidential).unwrap().chat(&req()).await.unwrap();
        assert_eq!((local.calls.load(Ordering::SeqCst), hosted.calls.load(Ordering::SeqCst)), (1, 0));
    }

    #[tokio::test]
    async fn hosted_allowed_prefers_hosted() {
        let (local, hosted) = (mk(false), mk(false));
        let r = Router::new(Some(local.clone()), Some(hosted.clone()));
        r.for_task(Sensitivity::HostedAllowed).unwrap().chat(&req()).await.unwrap();
        assert_eq!((local.calls.load(Ordering::SeqCst), hosted.calls.load(Ordering::SeqCst)), (0, 1));
        // with only a local model, a non-confidential task may use it
        let only_local = Router::new(Some(local.clone()), None);
        only_local.for_task(Sensitivity::HostedAllowed).unwrap().chat(&req()).await.unwrap();
        assert_eq!(local.calls.load(Ordering::SeqCst), 1);
    }

    /// The invariant: no local model means no answer, never a hosted answer.
    #[tokio::test]
    async fn confidential_without_a_local_model_is_refused_not_rerouted() {
        let hosted = mk(false);
        let r = Router::new(None, Some(hosted.clone()));
        assert!(matches!(r.for_task(Sensitivity::Confidential), Err(RouteError::NoLocalModel)));
        assert_eq!(hosted.calls.load(Ordering::SeqCst), 0);
        assert!(matches!(Router::default().pick(Sensitivity::HostedAllowed), Err(RouteError::NoModel)));
    }

    /// The invariant at run time: a local model that fails fails the task; the hosted model is not tried.
    #[tokio::test]
    async fn a_failing_local_model_never_falls_back_to_hosted() {
        let (local, hosted) = (mk(true), mk(false));
        let r = Router::new(Some(local.clone()), Some(hosted.clone()));
        let task = r.for_task(Sensitivity::Confidential).unwrap();
        for _ in 0..3 {
            assert!(task.chat(&req()).await.is_err());
        }
        assert_eq!((local.calls.load(Ordering::SeqCst), hosted.calls.load(Ordering::SeqCst)), (3, 0));
    }

    /// Every combination of what is configured and how the task is labelled: a hosted model never sees a confidential task.
    #[tokio::test]
    async fn exhaustive_no_confidential_task_reaches_hosted() {
        for has_local in [false, true] {
            for local_fails in [false, true] {
                for has_hosted in [false, true] {
                    let (local, hosted) = (mk(local_fails), mk(false));
                    let r = Router::new(
                        has_local.then(|| local.clone() as Arc<dyn Llm>),
                        has_hosted.then(|| hosted.clone() as Arc<dyn Llm>),
                    );
                    if let Ok(t) = r.for_task(Sensitivity::Confidential) {
                        let _ = t.chat(&req()).await;
                    }
                    assert_eq!(
                        hosted.calls.load(Ordering::SeqCst),
                        0,
                        "local={has_local} fails={local_fails} hosted={has_hosted}"
                    );
                }
            }
        }
    }

    #[test]
    fn unlabelled_is_confidential() {
        assert_eq!(Sensitivity::default(), Sensitivity::Confidential);
    }
}
