//! Per-step model routing in a real run: escalation after two failed steps, de-escalation after a success, what is logged.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::sync::Arc;

use common::*;
use ibos_agent::{Agent, AgentConfig, AgentRouting, Guard, GuardConfig};
use ibos_llm::Effort::{self, High, Low};
use ibos_llm::ScriptedLlm;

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
            ("gpt-6-luna".to_owned(), Some(Low)),   // the third step worked: back to the default route
        ]
    );
    let why: Vec<_> = r.steps.iter().map(|s| s.call.as_ref().map(|c| c.reason.unwrap())).collect();
    assert_eq!(why, [Some("default"), Some("default"), Some("failures"), Some("default")]);
    // the summary and the ledger keep the models apart
    assert_eq!(
        r.routes(),
        vec![("gpt-6-luna".to_owned(), Some("low"), 3), ("gpt-6.2-sol".to_owned(), Some("high"), 1),]
    );
    let by = r.usage.by_model();
    assert_eq!((by["gpt-6-luna"].calls, by["gpt-6.2-sol"].calls), (3, 1));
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
