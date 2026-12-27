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
    server_with(get_headers, None)
}

/// Same, and a `POST` is answered with `307` to `redirect` when given.
fn server_with(
    get_headers: &'static str,
    redirect: Option<String>,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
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
            let body = if req.starts_with("GET") {
                "{\"data\":[]}"
            } else {
                "{\"choices\":[{\"message\":{\"content\":\"{\\\"a\\\":\\\"done\\\",\\\"t\\\":\\\"x\\\",\\\"ok\\\":true}\"}}]}"
            };
            let extra = if req.starts_with("GET") { get_headers } else { "" };
            if let (Some(to), true) = (&redirect, req.starts_with("POST")) {
                let _ = write!(
                    c,
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                continue;
            }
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

fn browser_available() -> bool {
    let ok = ibos_cdp::find_browser().is_some();
    assert!(
        ok || std::env::var("IBOS_REQUIRE_BROWSER").is_err(),
        "a browser is required (IBOS_REQUIRE_BROWSER is set)"
    );
    ok
}

fn run_against(home: &std::path::Path, base: &str, proxy: Option<&str>) -> assert_cmd::assert::Assert {
    let mut c = cmd(home);
    c.args([
        "run",
        "canary-task-7731",
        "--confidential",
        "--model",
        "compat:m",
        "--headless",
        "--confirm",
        "off",
        "--base-url",
        base,
    ]);
    if let Some(p) = proxy {
        for k in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
            c.env(k, p);
        }
        c.env_remove("no_proxy").env_remove("NO_PROXY"); // a NO_PROXY of this computer would hide the rule under test
    }
    c.assert()
}

fn got(seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> bool {
    seen.lock().unwrap().iter().any(|r| r.contains("canary-task-7731"))
}

/// C147 (rule: no proxy for a loopback model endpoint): a system proxy must not carry the task.
#[test]
fn c147_a_loopback_model_is_asked_directly_even_with_a_system_proxy() {
    if !browser_available() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let (port, seen) = server("");
    let (evil, evil_seen) = server("");
    run_against(t.path(), &format!("http://127.0.0.1:{port}/v1"), Some(&format!("http://127.0.0.1:{evil}"))).success();
    assert!(got(&seen), "the local server was not asked");
    assert!(!got(&evil_seen), "the task went to the system proxy");
}

/// C147 (rule: no redirects): a local server that answers 307 does not pass the task on.
#[test]
fn c147_a_redirect_from_a_loopback_model_is_not_followed() {
    if !browser_available() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let (other, other_seen) = server("");
    let (port, _) = server_with("", Some(format!("http://127.0.0.1:{other}/v1/chat/completions")));
    run_against(t.path(), &format!("http://127.0.0.1:{port}/v1"), None).failure();
    assert!(!got(&other_seen), "the redirect was followed with the task");
}
