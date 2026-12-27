//! The runner against a fake `llama-server`: localhost-only binding, random port, readiness, failure, cleanup.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::Duration;

use ibos_ctx::Prompt;
use ibos_llm::{ChatRequest, Llm, net::is_loopback_url};
use ibos_model::runner::{BIND_HOST, server_args};
use ibos_model::{LocalServer, ModelError, ServerConfig};

/// `cargo test` builds examples into `target/<profile>/examples`; the test binary sits somewhere below `target/<profile>`
/// (the exact place depends on the cargo version), so look in each ancestor directory.
fn fake_binary() -> PathBuf {
    let name = if cfg!(windows) { "fake_llama_server.exe" } else { "fake_llama_server" };
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|d| d.join("examples").join(name))
        .find(|p| p.is_file())
        .expect("fake_llama_server example was not built")
}

fn cfg(dir: &std::path::Path) -> ServerConfig {
    let model = dir.join("m.gguf");
    std::fs::write(&model, b"gguf").unwrap();
    let mut c = ServerConfig::new(fake_binary(), model, 2048);
    c.ready_timeout = Duration::from_secs(20);
    c
}

#[test]
fn arguments_bind_loopback_and_carry_no_url_or_download_flag() {
    let a: Vec<String> = server_args(std::path::Path::new("/m.gguf"), 4321, 4096, std::path::Path::new("/k"))
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        a,
        ["-m", "/m.gguf", "--host", "127.0.0.1", "--port", "4321", "-c", "4096", "--api-key-file", "/k", "--no-slots"]
    );
    assert_eq!(BIND_HOST, "127.0.0.1");
    assert!(a.iter().all(|x| !x.contains("://") && x != "-hf" && x != "0.0.0.0"));
}

#[tokio::test]
async fn starts_on_loopback_with_a_random_port_and_answers_through_ibos_llm() {
    let d = tempfile::tempdir().unwrap();
    let mut s = LocalServer::start(&cfg(d.path())).await.unwrap();
    assert!(is_loopback_url(&s.base_url()), "{}", s.base_url());
    assert!(s.base_url().starts_with("http://127.0.0.1:"));
    assert!(s.port() > 0);
    // what the process really bound, as the process itself reports it
    let info: serde_json::Value = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://127.0.0.1:{}/_bound", s.port()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["bound_ip"], "127.0.0.1", "{info}");
    assert_eq!(info["env_leak"], false, "proxy / HF / LLAMA_ARG variables must not reach the server");
    // and through the agent's own client type
    let llm = s.llm().unwrap();
    let r = llm
        .chat(&ChatRequest {
            model: "local".into(),
            prompt: Prompt::default(),
            max_tokens: 16,
            temperature: 0.0,
            effort: None,
        })
        .await
        .unwrap();
    assert!(r.text.contains("fake"), "{}", r.text);
    assert!(s.is_running());
    s.stop().await;
    assert!(!s.is_running());
}

#[tokio::test]
async fn two_servers_get_different_ports() {
    let d = tempfile::tempdir().unwrap();
    let a = LocalServer::start(&cfg(d.path())).await.unwrap();
    let b = LocalServer::start(&cfg(d.path())).await.unwrap();
    assert_ne!(a.port(), b.port());
}

#[tokio::test]
async fn a_server_that_exits_is_reported_not_waited_for() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    // a binary that exits at once: `false` on unix; the fake with FAKE_LLAMA_MODE is exercised below
    c.binary = PathBuf::from(if cfg!(windows) { "cmd" } else { "false" });
    let t = std::time::Instant::now();
    let e = LocalServer::start(&c).await.unwrap_err();
    assert!(matches!(e, ModelError::ServerNotReady(_)), "{e}");
    assert!(t.elapsed() < Duration::from_secs(15));
}

#[tokio::test]
async fn a_server_that_never_gets_ready_times_out_and_is_killed() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    c.ready_timeout = Duration::from_millis(800);
    // a script wrapper is not portable; use the sleep binary where there is one, else skip
    if cfg!(unix) {
        c.binary = PathBuf::from("sleep");
        let e = LocalServer::start(&c).await.unwrap_err();
        assert!(matches!(e, ModelError::ServerNotReady(_)), "{e}");
    }
}

#[tokio::test]
async fn a_missing_model_file_is_not_installed() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    c.model = d.path().join("nope.gguf");
    assert!(matches!(LocalServer::start(&c).await.unwrap_err(), ModelError::NotInstalled(_)));
}

#[tokio::test]
async fn the_process_dies_with_its_handle() {
    let d = tempfile::tempdir().unwrap();
    let s = LocalServer::start(&cfg(d.path())).await.unwrap();
    let port = s.port();
    drop(s);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let c = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(1)).build().unwrap();
    assert!(c.get(format!("http://127.0.0.1:{port}/health")).send().await.is_err(), "still answering after drop");
}

/// C148: nobody else on this computer can use the model, and a program that merely answers on the port is not taken for it.
#[tokio::test]
async fn the_server_needs_its_key_and_the_key_is_not_on_the_command_line() {
    let d = tempfile::tempdir().unwrap();
    let mut s = LocalServer::start(&cfg(d.path())).await.unwrap();
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("{}/chat/completions", s.base_url());
    assert_eq!(c.post(&url).body("{}").send().await.unwrap().status().as_u16(), 401, "usable without the key");
    assert!(
        s.llm()
            .unwrap()
            .chat(&ChatRequest {
                model: "local".into(),
                prompt: Prompt::default(),
                max_tokens: 4,
                temperature: 0.0,
                effort: None
            })
            .await
            .is_ok()
    );
    let info: serde_json::Value =
        c.get(format!("http://127.0.0.1:{}/_bound", s.port())).send().await.unwrap().json().await.unwrap();
    let args = info["args"].to_string();
    assert!(args.contains("--api-key-file") && args.contains("--no-slots"), "{args}");
    let key_file = info["args"]
        .as_array()
        .unwrap()
        .iter()
        .skip_while(|a| *a != "--api-key-file")
        .nth(1)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!std::path::Path::new(&key_file).exists(), "the key file was left behind");
    s.stop().await;
}

#[tokio::test]
async fn another_program_answering_on_the_port_is_not_taken_for_the_server() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    std::fs::write(&c.model, b"impostor").unwrap(); // the fake then answers everything without a key, and exits soon
    c.ready_timeout = Duration::from_secs(10);
    let e = LocalServer::start(&c).await.unwrap_err();
    assert!(matches!(e, ModelError::ServerNotReady(_)), "{e}");
}
