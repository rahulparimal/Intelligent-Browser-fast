//! A "localhost" model endpoint must really be local: no system proxy, no redirects. Black-box, through the real binary.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use assert_cmd::Command;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

/// Counts connections made to it, and never answers.
fn counting_listener() -> (String, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = Arc::clone(&n);
    std::thread::spawn(move || {
        for s in l.incoming() {
            n2.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (format!("127.0.0.1:{}", addr.port()), n)
}

type Bodies = Arc<std::sync::Mutex<Vec<String>>>;
type St = (Arc<AtomicUsize>, Option<String>, Bodies);

async fn embeddings_server(redirect_to: Option<String>) -> (String, Arc<AtomicUsize>, Bodies) {
    let hits = Arc::new(AtomicUsize::new(0));
    let bodies: Bodies = Arc::default();
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|State((hits, redirect, bodies)): State<St>, Json(b): Json<Value>| async move {
                hits.fetch_add(1, Ordering::SeqCst);
                bodies.lock().unwrap().push(b.to_string());
                if let Some(to) = redirect {
                    return (axum::http::StatusCode::TEMPORARY_REDIRECT, [("location", to)]).into_response();
                }
                let n = b["input"].as_array().map_or(1, Vec::len);
                let data: Vec<Value> =
                    (0..n).map(|i| json!({"index": i, "embedding": [0.5, 0.25, 0.1, 0.9]})).collect();
                Json(json!({"data": data})).into_response() as Response
            }),
        )
        .with_state((Arc::clone(&hits), redirect_to, Arc::clone(&bodies)));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://localhost:{port}/v1"), hits, bodies)
}

fn index_with_remote_embedder(url: &str, proxy: &str, allow_hosted: bool) -> assert_cmd::assert::Assert {
    let home = tempfile::tempdir().unwrap();
    let docs = tempfile::tempdir().unwrap();
    std::fs::write(docs.path().join("note.md"), "Staff get twenty five days of leave. CANARY-7f3a9c").unwrap();
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    c.env("INTELLI_HOME", home.path())
        .env("INTELLI_EMBED_URL", url)
        .env("INTELLI_EMBED_MODEL", "m")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for k in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"] {
        c.env(k, format!("http://{proxy}"));
    }
    c.arg("index").arg(docs.path()).arg("--embed");
    if allow_hosted {
        c.arg("--allow-hosted");
    }
    c.assert()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_localhost_embedding_service_is_not_reached_through_the_system_proxy() {
    let (proxy, proxied) = counting_listener();
    let (url, hits, _) = embeddings_server(None).await;
    let proxy2 = proxy.clone();
    let url2 = url.clone();
    let out =
        tokio::task::spawn_blocking(move || index_with_remote_embedder(&url2, &proxy2, true).get_output().clone())
            .await
            .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(hits.load(Ordering::SeqCst) >= 2, "the local service received the probe and the passages");
    assert_eq!(
        proxied.load(Ordering::SeqCst),
        0,
        "the proxy must not see a loopback connection (it would carry the text)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_from_a_localhost_service_is_not_followed() {
    let (elsewhere, elsewhere_hits) = counting_listener();
    let (url, hits, _) = embeddings_server(Some(format!("http://{elsewhere}/v1/embeddings"))).await;
    let (proxy, _) = counting_listener();
    let out = tokio::task::spawn_blocking(move || index_with_remote_embedder(&url, &proxy, true).get_output().clone())
        .await
        .unwrap();
    assert!(!out.status.success(), "a service that redirects is refused");
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(elsewhere_hits.load(Ordering::SeqCst), 0, "the redirect target must never be contacted");
}

#[tokio::test(flavor = "multi_thread")]
async fn confidential_text_is_not_sent_to_an_embedding_service_that_is_not_vouched_for() {
    let (proxy, _) = counting_listener();
    let (url, hits, bodies) = embeddings_server(None).await;
    // default: the document is unlabelled, so confidential; the service is on loopback but nobody vouched for it
    let out = tokio::task::spawn_blocking(move || index_with_remote_embedder(&url, &proxy, false).get_output().clone())
        .await
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(hits.load(Ordering::SeqCst) >= 1, "only the start-up probe was sent");
    let sent = bodies.lock().unwrap().join("\n");
    assert!(
        !sent.contains("CANARY-7f3a9c") && !sent.contains("twenty five days"),
        "confidential text reached the service: {sent}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("1 confidential passages not sent"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}
