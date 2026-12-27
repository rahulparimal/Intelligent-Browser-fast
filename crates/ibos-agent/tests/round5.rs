//! Regression tests of the fifth critic round (C128-C135, `docs/reviews/critic-findings.csv`; probes in
//! `docs/reviews/probes/agent_c5.rs`). Each test fails without its fix and runs in the default, the compact and the append-log view.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_collect,
    clippy::many_single_char_names,
    clippy::match_same_arms
)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use ibos_agent::{Agent, Guard, GuardConfig};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;

fn scroll(d: &str) -> String {
    json!({"a":"scroll","d":d}).to_string()
}
fn filler(n: u32) -> String {
    (0..n)
        .map(|i| {
            let t = if i % 2 == 0 { "p" } else { "h4" };
            format!("<{t}>filler line {i} with a few more words to make it a line</{t}>")
        })
        .collect()
}

/// A run of `task` with a vault that the script can change while the model "thinks".
async fn run_t(
    p: &ibos_cdp::Page,
    m: (&'static str, bool, bool),
    task: &str,
    f: impl Fn(&ChatRequest, usize, &Arc<Mutex<ibos_vault::Vault>>) -> String + Send + Sync + 'static,
) -> (Out, Vec<ChatRequest>) {
    p.navigate("about:blank").await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.jsonl");
    let g = Guard::new(GuardConfig { audit_path: Some(a.clone()), ..Default::default() }, Box::new(|_| true));
    let v = vault(d.path());
    let v2 = v.clone();
    let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| f(r, n, &v2)));
    let r = Agent::new(p.clone(), llm.clone(), cfg(m), g).with_vault(v).run(task).await;
    let q = llm.requests();
    let out = Out {
        prompts: q.iter().map(|r| r.prompt.flatten()).collect(),
        audit: std::fs::read_to_string(&a).unwrap_or_default(),
        steps: format!("{:?}", r.steps),
        approvals: String::new(),
    };
    (out, q)
}

/// C131: a value the task names is saved while the run goes on: no later request holds it.
#[tokio::test(flavor = "multi_thread")]
async fn c131_a_value_named_in_the_task_and_saved_mid_run_leaves_the_task_block() {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<button>Go on</button>", filler(12))))]).await;
    for m in MODES {
        let u = format!("{base}/p");
        let (o, q) = run_t(&p, m, "log in with RC-Canary-77812-XQ", move |r, n, v| match n {
            0 => go(&u),
            1 => {
                v.lock().unwrap().set("recovery", "RC-Canary-77812-XQ", &["127.0.0.1"], true).unwrap();
                click(h(r, "btn", "Go on"))
            }
            2 | 3 => click(h(r, "btn", "Go on")),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 5 && o.prompts[1].contains("RC-Canary"), "{}: the script ran", m.0);
        assert!(o.prompts[2].contains("log in with [private:recovery]"), "{}: the task is still there", m.0);
        no_leak("c131", m.0, &o, 2, &["RC-Canary", "77812"]);
    }
}

/// C132: a sensitive value that is replaced, or removed, while the page still shows it stays hidden.
#[tokio::test(flavor = "multi_thread")]
async fn c132_a_replaced_or_removed_value_the_page_still_shows_stays_hidden() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!("{}<button>Go on</button><p>your password is S3cr3t&amp;Canary 4471</p>", filler(12));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for remove in [false, true] {
        for m in MODES {
            let u = format!("{base}/p");
            let (o, q) = run_t(&p, m, "t", move |r, n, v| match n {
                0 => go(&u),
                2 => {
                    let mut v = v.lock().unwrap();
                    if remove {
                        assert!(v.remove("site_password"));
                    } else {
                        // twice within one step: the run never saw the value in between
                        v.set("site_password", "Betw33n&Canary", &["127.0.0.1"], true).unwrap();
                        v.set("site_password", "N3w&Passw0rd 9920", &["127.0.0.1"], true).unwrap();
                    }
                    click(h(r, "btn", "Go on"))
                }
                1 | 3 | 4 => click(h(r, "btn", "Go on")),
                _ => done(),
            })
            .await;
            assert!(q.len() >= 6, "{}: the script ran", m.0);
            no_leak("c132", m.0, &o, 0, &["S3cr3t", "4471"]);
        }
    }
}
