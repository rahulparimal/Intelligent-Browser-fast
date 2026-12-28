//! Per-step model routing in a real run: escalation after two failed steps, de-escalation after a success, what is logged.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines, clippy::many_single_char_names)]

mod common;

use std::sync::Arc;

use common::*;
use ibos_agent::{Agent, AgentConfig, AgentRouting, Guard, GuardConfig};
use ibos_llm::Effort::{self, High, Low};
use ibos_llm::ScriptedLlm;
use serde_json::json;

async fn run(
    routing: Option<AgentRouting>,
    task: &str,
    replies: Vec<String>,
    audit: &std::path::Path,
    base: &str,
) -> (ibos_agent::RunReport, Arc<ScriptedLlm>) {
    let (_b, p) = browser().await.expect("browser");
    let llm = Arc::new(ScriptedLlm::new(replies));
    let cfg = AgentConfig { model: "plain-model".into(), routing, ..cfg(MODES[0]) };
    let guard = Guard::new(
        GuardConfig {
            allowed_domains: vec!["127.0.0.1".into()],
            audit_path: Some(audit.to_path_buf()),
            ..GuardConfig::default()
        },
        Box::new(|_| false),
    );
    let r = Agent::new(p, llm.clone(), cfg, guard).run(task).await;
    let _ = base;
    (r, llm)
}

fn calls(llm: &ScriptedLlm) -> Vec<(String, Option<Effort>)> {
    llm.requests().iter().map(|r| (r.model.clone(), r.effort)).collect()
}

#[tokio::test]
async fn two_failures_escalate_to_the_high_route_and_a_success_steps_back_down() {
    let (base, _) = serve(vec![("/ok", page("Ok page", "<p>SECRET-PAGE-TEXT-7731</p>"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let audit = dir.path().join("a.jsonl");
    // the first two `go`s name a site the guard does not allow: refused steps. The third works; the fourth ends the run.
    let replies =
        vec![go("http://blocked.example/a"), go("http://blocked.example/b"), go(&format!("{base}/ok")), done()];
    let (r, llm) = run(Some(AgentRouting::default()), "check the pages", replies, &audit, &base).await;
    assert!(r.success, "{:?}", steps(&r));
    assert_eq!(
        calls(&llm),
        vec![
            ("gpt-6-luna".to_owned(), Some(Low)),
            ("gpt-6-luna".to_owned(), Some(Low)),
            ("gpt-6.2-sol".to_owned(), Some(High)), // after two failed steps in a row
            ("gpt-6.2-sol".to_owned(), Some(High)), // one good step is not enough to step down (C158)
        ]
    );
    let why: Vec<_> = r.steps.iter().map(|s| s.call.as_ref().map(|c| c.reason.unwrap())).collect();
    assert_eq!(why, [Some("default"), Some("default"), Some("failures"), Some("failures")]);
    // the summary and the ledger keep the models apart
    assert_eq!(
        r.routes(),
        vec![("gpt-6-luna".to_owned(), Some("low"), 2), ("gpt-6.2-sol".to_owned(), Some("high"), 2),]
    );
    let by = r.usage.by_model();
    assert_eq!((by["gpt-6-luna"].calls, by["gpt-6.2-sol"].calls), (2, 2));
    assert_eq!(by.values().map(|m| m.usage.prompt).sum::<u64>(), r.usage.total().prompt);
    // the audit log names the model and effort of every request, and holds no page text
    let log = std::fs::read_to_string(&audit).unwrap();
    let lines: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let mc: Vec<_> = lines.iter().filter_map(|l| l.get("entry").unwrap_or(l).get("model_call")).collect();
    assert_eq!(mc.len(), 4, "{log}");
    assert_eq!(
        (mc[2]["model"].as_str(), mc[2]["effort"].as_str(), mc[2]["route"].as_str()),
        (Some("gpt-6.2-sol"), Some("high"), Some("failures"))
    );
    assert_eq!(mc[2]["failures_in_a_row"], 2);
    assert!(!log.contains("SECRET-PAGE-TEXT-7731"));
}

#[tokio::test]
async fn without_routing_every_step_uses_the_configured_model_and_sends_no_effort() {
    let dir = tempfile::tempdir().unwrap();
    let (r, llm) =
        run(None, "check the pages", vec![go("http://blocked.example/a"), done()], &dir.path().join("a"), "").await;
    assert!(r.success);
    assert_eq!(calls(&llm), vec![("plain-model".to_owned(), None), ("plain-model".to_owned(), None)]);
    assert!(r.steps.iter().all(|s| s.call.as_ref().is_none_or(|c| c.effort.is_none() && c.reason.is_none())));
}

#[tokio::test]
async fn a_planning_flag_and_a_multi_step_task_choose_their_routes() {
    let dir = tempfile::tempdir().unwrap();
    let flagged = AgentRouting { plan_first: true, ..AgentRouting::default() };
    let (_, llm) = run(Some(flagged), "check the pages", vec![done()], &dir.path().join("a"), "").await;
    assert_eq!(calls(&llm), vec![("gpt-6.2-sol".to_owned(), Some(Effort::Medium))]);
    let (_, llm) = run(
        Some(AgentRouting::default()),
        "open the list, then pick the cheapest, then read its title",
        vec![done()],
        &dir.path().join("b"),
        "",
    )
    .await;
    assert_eq!(calls(&llm), vec![("gpt-6-luna".to_owned(), Some(Effort::High))]);
}

// ---- critic round 7 --------------------------------------------------------------------------------------------------------

use ibos_agent::StopReason;
use ibos_llm::{ChatRequest, ChatResponse, FnLlm, Llm, LlmError};

type Reply = Box<dyn Fn(&ChatRequest, usize) -> Result<String, LlmError> + Send + Sync>;
/// A model that can fail with an error, and that says whether it sends the effort.
struct Fake {
    f: Reply,
    seen: std::sync::Mutex<Vec<ChatRequest>>,
    sends: std::sync::atomic::AtomicBool,
    /// stops sending the effort once it has answered this many requests (a server that refused it)
    drop_effort_after: usize,
}
impl Fake {
    fn new(f: Reply) -> Arc<Self> {
        Arc::new(Self { f, seen: std::sync::Mutex::default(), sends: true.into(), drop_effort_after: usize::MAX })
    }
}
#[async_trait::async_trait]
impl Llm for Fake {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let n = {
            let mut s = self.seen.lock().unwrap();
            s.push(req.clone());
            s.len() - 1
        };
        if n + 1 >= self.drop_effort_after {
            self.sends.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        (self.f)(req, n).map(|text| ChatResponse {
            text,
            usage: ibos_ctx::usage::Usage { prompt: 10, completion: 2, cached_prompt: 0, cache_write: 0 },
            stop: ibos_llm::StopReason::End,
        })
    }
    fn sends_effort(&self, _model: &str) -> bool {
        self.sends.load(std::sync::atomic::Ordering::SeqCst)
    }
}

async fn run_with(
    llm: Arc<dyn Llm>,
    routing: AgentRouting,
    max_steps: u32,
    audit: &std::path::Path,
    task: &str,
) -> ibos_agent::RunReport {
    let (_b, p) = browser().await.expect("browser");
    let cfg = AgentConfig { routing: Some(routing), max_steps, ..cfg(MODES[0]) };
    let guard = Guard::new(
        GuardConfig {
            allowed_domains: vec!["127.0.0.1".into()],
            audit_path: Some(audit.to_path_buf()),
            ..GuardConfig::default()
        },
        Box::new(|_| false),
    );
    Agent::new(p, llm, cfg, guard).run(task).await
}

fn count(q: &[ChatRequest], model: &str) -> usize {
    q.iter().filter(|r| r.model == model).count()
}

/// C158: always refused: the escalated route is used for a bounded number of calls, not to the step limit.
#[tokio::test]
async fn c158_escalation_has_a_cap() {
    let d = tempfile::tempdir().unwrap();
    let llm = Arc::new(FnLlm::new(|_, _| go("http://blocked.example/")));
    let r = run_with(llm.clone(), AgentRouting::default(), 30, &d.path().join("a"), "x").await;
    let q = llm.requests();
    assert_eq!(q.len(), 30, "{:?}", r.stop);
    assert_eq!(count(&q, "gpt-6.2-sol"), 10, "the cap, not 28");
}

/// C158: two good steps in a row step the run down; a failure in between starts the count again.
#[tokio::test]
async fn c158_a_run_steps_down_after_two_good_steps() {
    let (base, _) = serve(vec![("/ok", page("Ok page", "<p>x</p>"))]).await;
    let ok = format!("{base}/ok");
    let d = tempfile::tempdir().unwrap();
    let ok2 = ok.clone();
    let llm = Arc::new(FnLlm::new(move |_, n| match n {
        0 | 1 => go("http://blocked.example/"),
        2 | 3 => go(&ok2),
        _ => done(),
    }));
    let r = run_with(llm.clone(), AgentRouting::default(), 10, &d.path().join("a"), "x").await;
    assert!(r.success);
    let seq: String = llm.requests().iter().map(|r| if r.model.contains("sol") { 'S' } else { 'l' }).collect();
    assert_eq!(seq, "llSSl");
}

/// C157: the endpoint does not know the escalated model: the run goes on with the default route, says so, asks for the unknown
/// name once only, and the failed request is in the audit log.
#[tokio::test]
async fn c157_an_unknown_model_falls_back_to_the_default_route() {
    let d = tempfile::tempdir().unwrap();
    let audit = d.path().join("a");
    let llm = Fake::new(Box::new(|r, n| {
        if r.model == "gpt-6.2-sol" {
            return Err(LlmError::Http { status: 404, body: "The model `gpt-6.2-sol` does not exist".into() });
        }
        Ok(match n {
            0 | 1 | 3 | 4 => go("http://blocked.example/"),
            _ => done(),
        })
    }));
    let r = run_with(llm.clone(), AgentRouting::default(), 12, &audit, "x").await;
    assert!(r.success, "{:?}", r.stop);
    let q = llm.seen.lock().unwrap().clone();
    assert_eq!(
        count(&q, "gpt-6.2-sol"),
        1,
        "asked for once, then remembered: {:?}",
        q.iter().map(|r| &r.model).collect::<Vec<_>>()
    );
    let log = std::fs::read_to_string(&audit).unwrap();
    assert!(log.contains("model_unavailable") && log.matches("gpt-6.2-sol").count() >= 1, "{log}");
}

/// C157: when the default model is the one that is unknown, there is nothing to fall back to: the run ends with the error.
#[tokio::test]
async fn c157_nothing_to_fall_back_to_ends_the_run() {
    let d = tempfile::tempdir().unwrap();
    let llm = Fake::new(Box::new(|_, _| Err(LlmError::Http { status: 404, body: "no such model".into() })));
    let r = run_with(llm.clone(), AgentRouting::default(), 5, &d.path().join("a"), "x").await;
    assert!(matches!(r.stop, StopReason::ModelError(_)));
}

/// C159: the effort in the log is the one that was sent: none for a model that does not take it, and none once a server has
/// refused it.
#[tokio::test]
async fn c159_the_effort_in_the_log_is_the_one_that_was_sent() {
    let d = tempfile::tempdir().unwrap();
    let audit = d.path().join("a");
    let llm = Arc::new(Fake {
        f: Box::new(|_, n| Ok(if n < 2 { go("http://blocked.example/") } else { done() })),
        seen: std::sync::Mutex::default(),
        sends: true.into(),
        drop_effort_after: 2,
    });
    let r = run_with(llm.clone(), AgentRouting::default(), 6, &audit, "x").await;
    let efforts: Vec<_> = r.steps.iter().filter_map(|s| s.call.as_ref().map(|c| c.effort)).collect();
    assert_eq!(efforts, [Some("low"), None, None], "the second request was refused its effort, the third not sent it");
    let log = std::fs::read_to_string(&audit).unwrap();
    assert!(log.contains("model_call_effort_not_sent"), "{log}");
}

/// A reply that is not an action is asked for once more with a reminder; valid the second time, it is not a failed step.
#[tokio::test]
async fn an_invalid_reply_is_retried_once_in_the_step() {
    let d = tempfile::tempdir().unwrap();
    let llm = Arc::new(ScriptedLlm::new(vec!["I will look at the page.".into(), done()]));
    let r = run_with(llm.clone(), AgentRouting::default(), 5, &d.path().join("a"), "x").await;
    assert!(r.success, "{:?}", steps(&r));
    let q = llm.requests();
    assert_eq!(q.len(), 2);
    assert!(q[1].prompt.tail.contains("not a JSON action") && !q[0].prompt.tail.contains("not a JSON action"));
    assert_eq!(r.steps.len(), 1, "one step, no invalid-reply step: {:?}", steps(&r));
    // twice in a row is a failure
    let llm = Arc::new(ScriptedLlm::new(vec!["prose".into(), "more prose".into(), done()]));
    let r = run_with(llm, AgentRouting::default(), 5, &d.path().join("b"), "x").await;
    assert!(steps(&r).iter().any(|s| s.contains("invalid reply")), "{:?}", steps(&r));
}

/// Scrolling for ever on one address: the prompt says so, once the run escalates once, and it happens at most twice.
#[tokio::test]
async fn a_loop_of_scrolls_is_nudged_and_escalated_with_a_cap() {
    let d = tempfile::tempdir().unwrap();
    let llm = Arc::new(FnLlm::new(|_, _| json!({"a":"scroll","d":"down"}).to_string()));
    let (_b, p) = browser().await.expect("browser");
    let c =
        AgentConfig { routing: Some(AgentRouting::default()), max_steps: 30, no_progress_after: 4, ..cfg(MODES[0]) };
    let guard =
        Guard::new(GuardConfig { audit_path: Some(d.path().join("a")), ..GuardConfig::default() }, Box::new(|_| false));
    let _ = Agent::new(p, llm.clone(), c, guard).run("x").await;
    let q = llm.requests();
    let nudged: Vec<usize> = q
        .iter()
        .enumerate()
        .filter(|(_, r)| r.prompt.tail.contains("only scrolled or listed"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(nudged.len(), 2, "two nudges in 30 steps: {nudged:?}");
    assert!(q[nudged[0]].model.contains("sol"), "escalated once");
}

/// C162: the value is read again after the user answers; if it changed meanwhile, nothing is typed.
#[tokio::test(flavor = "multi_thread")]
async fn c162_a_value_changed_while_the_user_is_asked_is_not_typed() {
    let (_b, p) = browser().await.expect("browser");
    let (base, _) = serve(vec![("/p", page("T", "<label>Key <input id=b></label>"))]).await;
    let d = tempfile::tempdir().unwrap();
    let v = vault(d.path());
    v.lock().unwrap().save().unwrap();
    let file = d.path().join("p.vault");
    let u = format!("{base}/p");
    let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| match n {
        0 => go(&u),
        1 => json!({"a":"type","h":h(r, "input", "Key"),"t":"{{private:site_password}}"}).to_string(),
        _ => done(),
    }));
    let g = Guard::new(
        GuardConfig::default(),
        Box::new(move |_| {
            let mut o = ibos_vault::Vault::open(&file, "x").unwrap();
            o.set("site_password", "NEW-Canary-991", &["127.0.0.1"], true).unwrap();
            o.save().unwrap();
            true
        }),
    );
    let r = Agent::new(p.clone(), llm, cfg(MODES[0]), g).with_vault(v).run("t").await;
    let got = p.evaluate("document.getElementById('b').value").await.unwrap();
    assert_eq!(got.as_str(), Some(""), "nothing typed: {:?}", steps(&r));
    assert!(steps(&r).iter().any(|s| s.contains("changed while the user was asked")), "{:?}", steps(&r));
}
