//! `run --confidential`, black-box, against an isolated config directory.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use assert_cmd::Command;
use predicates::prelude::*;

fn cmd(home: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    c.env("INTELLI_HOME", home).env_remove("INTELLI_LOG").env_remove("IBOS_LLAMA_SERVER");
    c
}

#[test]
fn confidential_runs_refuse_hosted_models_before_anything_starts() {
    let t = tempfile::tempdir().unwrap();
    cmd(t.path())
        .env("ANTHROPIC_API_KEY", "sk-test")
        .args(["run", "x", "--confidential", "--model", "anthropic", "--headless"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("would send the task off this machine"));
    // with no model installed, the default for a confidential task fails too: it is not sent to a hosted model instead
    cmd(t.path())
        .env("ANTHROPIC_API_KEY", "sk-test")
        .args(["run", "x", "--confidential", "--headless"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not installed"));
}

/// A tiny HTTP server on 127.0.0.1: answers `GET` with `get_headers`, records every request body, answers `POST` with a final reply.
fn server(get_headers: &'static str) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            let mut buf = vec![0u8; 65536];
            let n = c.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            s2.lock().unwrap().push(req.clone());
            let body = if req.starts_with("GET") { "{\"data\":[]}" } else { "{\"choices\":[{\"message\":{\"content\":\"{\\\"a\\\":\\\"done\\\",\\\"t\\\":\\\"x\\\",\\\"ok\\\":true}\"}}]}" };
            let extra = if req.starts_with("GET") { get_headers } else { "" };
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, seen)
}

#[test]
fn c139_a_local_server_that_says_it_passes_requests_on_is_not_given_the_task() {
    let t = tempfile::tempdir().unwrap();
    let (port, seen) = server("via: 1.1 gateway\r\n");
    cmd(t.path())
        .args(["run", "canary-task-7731", "--confidential", "--model", "compat:m", "--headless"])
        .args(["--base-url", &format!("http://127.0.0.1:{port}/v1")])
        .assert()
        .failure()
        .stderr(predicate::str::contains("passes requests on"));
    assert!(seen.lock().unwrap().iter().all(|r| !r.contains("canary-task-7731")), "the task reached the relay");
}

#[test]
fn c139_ollama_cloud_models_are_refused_before_anything_is_asked() {
    let t = tempfile::tempdir().unwrap();
    let (port, seen) = server("");
    for m in ["ollama:gpt-oss:120b-cloud", "ollama:gpt-oss:cloud"] {
        cmd(t.path())
            .args(["run", "canary-task-7731", "--confidential", "--model", m, "--headless"])
            .args(["--base-url", &format!("http://127.0.0.1:{port}/v1")])
            .assert()
            .failure()
            .stderr(predicate::str::contains("Ollama's servers"));
    }
    assert!(seen.lock().unwrap().is_empty());
}
