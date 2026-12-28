//! C163: per-step routing through the built program: `run --model openai:auto`, `--route auto` and `--plan` against a fake OpenAI server
//! on 127.0.0.1 that writes down the model and the effort of every request. Skipped without a browser unless `IBOS_REQUIRE_BROWSER=1`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use assert_cmd::Command;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

const REFUSED: &str = r#"{"a":"go","url":"http://blocked.example/"}"#;
const DONE: &str = r#"{"a":"done","t":"all fine","ok":true}"#;
const UP: &str = r#"{"a":"scroll","d":"up"}"#;

fn browser_available() -> bool {
    let ok = ibos_cdp::find_browser().is_some();
    assert!(
        ok || std::env::var("IBOS_REQUIRE_BROWSER").is_err(),
        "a browser is required (IBOS_REQUIRE_BROWSER is set)"
    );
    if !ok {
        eprintln!("skipping: no browser");
    }
    ok
}

/// What one run asked for, `model/effort` for every request, and how it ended.
struct Ran {
    asked: Vec<String>,
    out: std::process::Output,
    audit: String,
}

/// Runs the program with `args`; the fake server gives `replies` in turn (`SITE` in them is the address of a site with a small page `/`
/// and one with 750 controls, `/many`), then `done`.
async fn run(args: &[&str], env: &[(&str, &str)], replies: &[&str]) -> Ran {
    // of several kinds in turn, or the page view folds them into one line
    let mut many = String::new();
    for i in 0..250 {
        let _ = write!(many, "<button>B{i}</button><a href=/{i}>L{i}</a><input aria-label=F{i} size=3><i>word{i}</i>");
    }
    let html = |b: &str| Html(format!("<!doctype html><title>T</title><h1>Heading</h1>{b}"));
    let (small, many) = (html("<button>Go on</button>"), html(&many));
    let site = Router::new().route("/", get(|| async { small })).route("/many", get(|| async { many }));
    let sl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site_url = format!("http://{}", sl.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(sl, site).await.unwrap() });

    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let replies: Vec<String> = replies.iter().map(|r| r.replace("SITE", &site_url)).collect();
    let a2 = Arc::clone(&asked);
    let chat = move |Json(body): Json<Value>| async move {
        let n = {
            let mut a = a2.lock().unwrap();
            a.push(format!("{}/{}", body["model"].as_str().unwrap(), body["reasoning_effort"].as_str().unwrap_or("-")));
            a.len() - 1
        };
        let text = replies.get(n).map_or(DONE, String::as_str);
        Json(
            json!({"choices": [{"message": {"content": text}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}),
        )
    };
    let names = ["gpt-6-luna", "gpt-6.1-terra", "gpt-6.2-sol", "my-model"].map(|n| json!({"id": n, "object": "model"}));
    let api = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(|| async move { Json(json!({"object": "list", "data": names})) }));
    let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}/v1", al.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(al, api).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let audit = home.path().join("audit.jsonl");
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("INTELLI_ROUTE")) {
        c.env_remove(k);
    }
    c.env("INTELLI_HOME", home.path()).env_remove("INTELLI_LOG");
    c.env("OPENAI_API_KEY", "sk-test").env("OPENAI_BASE_URL", &api_url);
    c.envs(env.iter().copied()).arg("run").args(args);
    c.args(["--headless", "--allow-domain", "127.0.0.1", "--audit-log", audit.to_str().unwrap()]);
    let out = tokio::task::spawn_blocking(move || c.output().unwrap()).await.unwrap();
    let asked = asked.lock().unwrap().clone();
    Ran { asked, out, audit: std::fs::read_to_string(&audit).unwrap_or_default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_auto_sends_each_step_to_the_route_its_signals_ask_for() {
    if !browser_available() {
        return;
    }
    let (small, many) = (r#"{"a":"go","url":"SITE/"}"#, r#"{"a":"go","url":"SITE/many"}"#);
    let batch = format!("[{UP},{UP}]");
    let (luna_low, luna_high) = ("gpt-6-luna/low", "gpt-6-luna/high");
    let (sol, terra) = ("gpt-6.2-sol/high", "gpt-6.1-terra/medium");
    let steps = "open the list, then pick the cheapest, then read its title";
    // (what, task, replies, the model and effort of the first requests)
    let cases: Vec<(&str, &str, Vec<&str>, Vec<&str>)> = vec![
        ("two refused steps", "check it", vec![REFUSED, REFUSED, DONE], vec![luna_low, luna_low, sol]),
        // an invalid reply is asked once more in the same step (a retry that is valid is no failure), so two steps whose reply
        // and retry are both no action make two failures in a row
        (
            "two steps of replies that are no action",
            "check it",
            vec!["hm", "hm", "hm", "hm", DONE],
            vec![luna_low, luna_low, luna_low, luna_low, sol],
        ),
        ("the last reply was a batch", "check it", vec![small, &batch, UP, DONE], vec![luna_low, luna_low, luna_high]),
        ("a page with many elements", "check it", vec![many, DONE], vec![luna_low, terra]),
        ("a task of several steps", steps, vec![DONE], vec![luna_high]),
    ];
    for (what, task, replies, want) in cases {
        let r = run(&[task, "--model", "openai:auto"], &[], &replies).await;
        let err = String::from_utf8_lossy(&r.out.stderr).into_owned();
        assert!(r.out.status.success(), "{what}: {err}");
        assert_eq!(String::from_utf8_lossy(&r.out.stdout).trim(), "all fine", "{what}");
        assert_eq!(&r.asked[..want.len()], want, "{what}: {err}");
        // the audit log names the model that was asked, request by request
        let logged: Vec<String> = r
            .audit
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter_map(|l| {
                let c = &l["model_call"];
                Some(format!("{}/{}", c["model"].as_str()?, c["effort"].as_str()?))
            })
            .collect();
        // a retry of a reply that was no action is a request of the same step, and the step is logged once
        let asked_per_step: Vec<&String> = if what.contains("no action") {
            vec![&r.asked[0], &r.asked[2], &r.asked[4]]
        } else {
            r.asked.iter().collect()
        };
        assert_eq!(logged.iter().collect::<Vec<_>>(), asked_per_step, "{what}:\n{}", r.audit);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_route_and_the_variables_are_taken_from_the_command_line() {
    if !browser_available() {
        return;
    }
    let r = run(&["check it", "--model", "openai:auto", "--plan"], &[], &[DONE]).await;
    assert_eq!(r.asked, ["gpt-6.2-sol/medium"], "--plan: {}", String::from_utf8_lossy(&r.out.stderr));
    let r = run(&["check it", "--model", "openai", "--route", "auto"], &[], &[DONE]).await;
    assert_eq!(r.asked, ["gpt-6-luna/low"], "--route auto: {}", String::from_utf8_lossy(&r.out.stderr));
    let mine = [("INTELLI_ROUTE_DEFAULT", "my-model")];
    let r = run(&["check it", "--model", "openai:auto"], &mine, &[DONE]).await;
    assert_eq!(r.asked.len(), 1);
    assert!(r.asked[0].starts_with("my-model/"), "{:?}", r.asked);
    // without `auto` there is one model, and no effort
    let r = run(&["check it", "--model", "openai:gpt-6-luna"], &[], &[REFUSED, REFUSED, DONE]).await;
    assert_eq!(r.asked, ["gpt-6-luna/-"; 3], "{}", String::from_utf8_lossy(&r.out.stderr));
}
