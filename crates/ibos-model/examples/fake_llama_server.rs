//! A stand-in for `llama-server`, for tests only. It speaks just enough HTTP: `/health`, `/v1/chat/completions` and
//! `/_bound` (what address it really listens on and the arguments it was started with).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let host = arg("--host").unwrap_or_else(|| "0.0.0.0".into()); // like llama-server, wide open unless told otherwise
    let port: u16 = arg("--port").and_then(|p| p.parse().ok()).expect("--port");
    assert!(std::path::Path::new(&arg("-m").expect("-m")).is_file(), "model file must exist");
    // like the real server: `--api-key-file` means every path but /health needs the key. A model file that says "impostor" makes this
    // a program that is not llama-server at all: no key, and it ends a little later.
    let impostor = std::fs::read(arg("-m").unwrap()).is_ok_and(|b| b == b"impostor");
    let key = arg("--api-key-file").and_then(|f| std::fs::read_to_string(f).ok());
    if impostor {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            std::process::exit(1);
        });
    }
    let listener = TcpListener::bind((host.as_str(), port)).await.expect("bind");
    let bound = listener.local_addr().unwrap();
    let env_leak =
        std::env::vars().any(|(k, _)| k.starts_with("LLAMA_ARG_") || k.ends_with("_PROXY") || k.starts_with("HF_"));
    let info = serde_json::json!({"bound_ip": bound.ip().to_string(), "args": args, "env_leak": env_leak}).to_string();
    loop {
        let (mut s, _) = listener.accept().await.unwrap();
        let (info, key) = (info.clone(), key.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let authorised = impostor
                || key.is_none()
                || req.lines().any(|l| {
                    l.to_ascii_lowercase().starts_with("authorization: bearer ")
                        && Some(l[22..].trim()) == key.as_deref()
                });
            let (code, body) = match path.as_str() {
                p if p != "/health" && p != "/_bound" && !authorised => (401, r#"{"error":"no key"}"#.to_owned()),
                "/health" => (200, r#"{"status":"ok"}"#.to_owned()),
                "/_bound" => (200, info),
                "/v1/chat/completions" => (
                    200,
                    r#"{"choices":[{"message":{"role":"assistant","content":"{\"a\":\"done\",\"t\":\"fake\"}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#.to_owned(),
                ),
                _ => (404, "{}".to_owned()),
            };
            let resp = format!(
                "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
    }
}
