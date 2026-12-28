//! Critic round 7 (C156, C159, C157): the OpenAI client against a fake endpoint that cuts replies off, refuses `reasoning_effort`
//! and does not know a model.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use ibos_ctx::prompt::{Parts, assemble};
use ibos_llm::{ChatRequest, Effort, Llm, LlmError, OpenAiCompat};
use serde_json::{Value, json};

type Answer = Box<dyn Fn(&Value, usize) -> (StatusCode, Value) + Send + Sync>;
struct Fake {
    seen: Mutex<Vec<Value>>,
    answer: Answer,
}

async fn handler(State(f): State<Arc<Fake>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let n = {
        let mut s = f.seen.lock().unwrap();
        s.push(body.clone());
        s.len() - 1
    };
    let (status, v) = (f.answer)(&body, n);
    (status, Json(v))
}

async fn client(answer: Answer) -> (OpenAiCompat, Arc<Fake>) {
    let f = Arc::new(Fake { seen: Mutex::default(), answer });
    let app = Router::new().route("/v1/chat/completions", post(handler)).with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let c =
        OpenAiCompat::new(&format!("http://{addr}/v1"), Some("sk-testkey".into()), std::time::Duration::from_secs(10))
            .unwrap();
    (c, f)
}

fn request(model: &str, effort: Option<Effort>) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        prompt: assemble(&Parts {
            system: "S",
            tools: "T",
            skills: "",
            task: "t",
            ledger: "",
            history: "",
            observation: "p",
        }),
        max_tokens: 300,
        temperature: 0.0,
        effort,
    }
}

fn reply(text: &str, finish: &str, completion: u64) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({"choices": [{"message": {"content": text}, "finish_reason": finish}], "usage": {"prompt_tokens": 100, "completion_tokens": completion}}),
    )
}

fn err(status: u16, msg: &str) -> (StatusCode, Value) {
    (StatusCode::from_u16(status).unwrap(), json!({"error": {"message": msg}}))
}

/// C156: thinking at effort high used up the limit: the reply is asked for again with more room (not a fatal stop), the limit
/// grows with the effort, and the tokens of the cut-off reply are in the usage.
#[tokio::test]
async fn c156_a_cut_off_reasoning_reply_is_asked_for_again_with_more_room() {
    let (c, f) = client(Box::new(|b, _| {
        if b["max_completion_tokens"].as_u64().unwrap() < 16_000 {
            reply("", "length", 8192)
        } else {
            reply("ok", "stop", 900)
        }
    }))
    .await;
    let r = c.chat(&request("gpt-6.2-sol", Some(Effort::High))).await.unwrap();
    assert_eq!(r.text, "ok");
    let seen = f.seen.lock().unwrap();
    let limits: Vec<u64> = seen.iter().map(|b| b["max_completion_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, [8192, 32768], "effort high starts at 4x the floor, a cut-off reply asks for 4x that");
    assert_eq!((r.usage.prompt, r.usage.completion), (200, 8192 + 900), "the cut-off call is counted");
}

#[tokio::test]
async fn c156_effort_sets_the_limit_and_a_reply_cut_off_at_the_top_is_still_an_error() {
    let (c, f) = client(Box::new(|_, _| reply("", "length", 5))).await;
    for (e, want) in [(None, 2048), (Some(Effort::Low), 2048), (Some(Effort::Medium), 4096)] {
        let _ = c.chat(&request("gpt-6-luna", e)).await;
        let limit = f.seen.lock().unwrap().first().unwrap()["max_completion_tokens"].as_u64().unwrap();
        assert_eq!(limit, want, "{e:?}");
        f.seen.lock().unwrap().clear();
    }
    // never an endless loop: one more try, then the error
    let e = c.chat(&request("gpt-6.2-sol", Some(Effort::High))).await.unwrap_err();
    assert!(matches!(e, LlmError::Truncated));
    assert_eq!(f.seen.lock().unwrap().len(), 2);
}

/// C159: 422 and the dotted spelling are taken like 400; the answer is remembered, so the next request does not send the effort
/// again, and the client says so.
#[tokio::test]
async fn c159_a_refused_effort_is_dropped_once_and_remembered() {
    for (status, msg) in [
        (400, "Unrecognized request argument: reasoning_effort"),
        (422, "extra fields not permitted: reasoning.effort"),
    ] {
        let (c, f) = client(Box::new(move |b, _| {
            if b.get("reasoning_effort").is_some() { err(status, msg) } else { reply("ok", "stop", 3) }
        }))
        .await;
        assert!(c.sends_effort("gpt-6-luna"));
        c.chat(&request("gpt-6-luna", Some(Effort::High))).await.unwrap();
        assert!(!c.sends_effort("gpt-6-luna"), "{status}: the effort that was dropped is not reported as sent");
        c.chat(&request("gpt-6-luna", Some(Effort::High))).await.unwrap();
        let sent: Vec<bool> = f.seen.lock().unwrap().iter().map(|b| b.get("reasoning_effort").is_some()).collect();
        assert_eq!(sent, [true, false, false], "{status}: one refused request in all, not one per step");
    }
    let (c, _) = client(Box::new(|_, _| reply("ok", "stop", 1))).await;
    assert!(!c.sends_effort("gpt-4o-mini") && c.sends_effort("gpt-6-luna"));
}

/// C157: the error that says a model is unknown is recognised, and nothing else is taken for it.
#[test]
fn c157_unknown_model_errors_are_recognised() {
    let http = |status, body: &str| LlmError::Http { status, body: body.into() };
    assert!(http(404, "The model `gpt-6.2-sol` does not exist").is_model_unavailable());
    assert!(http(404, "").is_model_unavailable());
    assert!(http(400, r#"{"error":{"code":"model_not_found"}}"#).is_model_unavailable());
    assert!(http(403, "Project does not have access to model gpt-6.2-sol").is_model_unavailable());
    for e in [
        http(401, "bad key"),
        http(429, "slow down"),
        http(500, "model overloaded"),
        http(400, "bad json"),
        LlmError::Truncated,
    ] {
        assert!(!e.is_model_unavailable(), "{e}");
    }
}
