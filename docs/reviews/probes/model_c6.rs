//! Round 6 probes (critic): the downloader and the model server. Copy to crates/ibos-model/tests/c6.rs and run
//! `cargo test -p ibos-model --test c6 -- --nocapture --test-threads 1`. The probes print what they find; they do not assert.
#![allow(unused, clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
use ibos_model::{Consent, Installer, Manifest, ModelEntry};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answers every request with `reply(range)`.
async fn serve(reply: impl Fn(Option<u64>) -> Vec<u8> + Send + 'static) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u = format!("http://{}/m.gguf", l.local_addr().unwrap());
    tokio::spawn(async move { loop {
        let (mut s, _) = l.accept().await.unwrap();
        let mut b = vec![0; 8192]; let n = s.read(&mut b).await.unwrap();
        let r = String::from_utf8_lossy(&b[..n]).to_lowercase().lines().find_map(|l| l.strip_prefix("range: bytes=")?.trim_end_matches('-').parse().ok());
        let _ = s.write_all(&reply(r)).await; let _ = s.shutdown().await;
    }});
    u
}
fn ok(body: &[u8]) -> Vec<u8> { [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes(), body].concat() }
fn part(at: u64, body: &[u8]) -> Vec<u8> { [format!("HTTP/1.1 206 P\r\nContent-Range: bytes {at}-{}/9\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", at + body.len() as u64 - 1, body.len()).as_bytes(), body].concat() }
fn entry(u: &str, good: &[u8], size: Option<u64>) -> ModelEntry {
    let mut e = Manifest::embedded().models[0].clone();
    e.url = u.into(); e.sha256 = hex::encode(Sha256::digest(good)); e.size_bytes = size; e
}
fn tree(d: &std::path::Path) -> Vec<String> {
    let mut out = vec![]; let mut todo = vec![d.to_path_buf()];
    while let Some(p) = todo.pop() { for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        if e.path().is_dir() { todo.push(e.path()) } else { out.push(e.path().strip_prefix(d).unwrap().display().to_string()) } } }
    out.sort(); out
}

#[tokio::test]
async fn t1_wrong_content() {
    let good = b"GGUF-good"; let evil = b"GGUF-evil";
    for (what, size, first) in [("wrong bytes, size known", Some(9), false), ("wrong bytes, size not known", None, false), ("wrong bytes after a resume", Some(9), true), ("too long", Some(5), false)] {
        let d = tempfile::tempdir().unwrap();
        let u = serve(move |r| match r { Some(at) => part(at, &evil[at as usize..]), None => ok(evil) }).await;
        let e = entry(&u, good, size); let i = Installer::new(d.path().join("m")).unwrap();
        if first { std::fs::create_dir_all(i.dir(&e)).unwrap(); std::fs::write(i.dir(&e).join(format!("{}.part", e.file_name)), b"GGUF-").unwrap(); }
        let r = i.install(&e, Consent::Given, |_, _| {}).await;
        println!("t1/{what}: {:?}; installed {}; files {:?}", r.map_err(|e| e.to_string()), i.status(&e).installed, tree(d.path()));
    }
}

#[tokio::test]
async fn t2_redirects_and_names() {
    let good = b"GGUF-good";
    for to in ["http://hosted.invalid/m", "file:///etc/passwd", "ftp://hosted.invalid/m"] {
        let u = serve(move |_| format!("HTTP/1.1 302 F\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()).await;
        let d = tempfile::tempdir().unwrap(); let e = entry(&u, good, None);
        println!("t2/redirect to {to}: {:?}", Installer::new(d.path()).unwrap().install(&e, Consent::Given, |_, _| {}).await.map_err(|e| e.to_string()));
    }
    let u = serve(move |_| ok(good)).await;
    for (id, f) in [("..", "m"), ("../up", "m"), ("/abs", "m"), ("a", "../m"), ("a", "..\\m"), ("a", ""), ("a", "C:m"), ("a", "receipt.json"), ("a..b", "m")] {
        let d = tempfile::tempdir().unwrap(); let root = d.path().join("in/models");
        let mut e = entry(&u, good, None); e.id = id.into(); e.file_name = f.into();
        let i = Installer::new(&root).unwrap();
        let r = i.install(&e, Consent::Given, |_, _| {}).await.map(|_| "installed").map_err(|e| e.to_string().chars().take(60).collect::<String>());
        println!("t2/id {id:?} file {f:?}: {r:?}; status installed {}; files {:?}", i.status(&e).installed, tree(d.path()));
    }
}

/// The server process exits right after start, while something else answers on its port: does `start` believe it is the model?
#[cfg(unix)]
#[tokio::test]
async fn t3_another_program_answers_on_the_port() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("llama-server"); let m = d.path().join("m.gguf"); std::fs::write(&m, "x").unwrap();
    // stands for: another user of the computer takes the free port first; the real server then fails to bind, a little later
    let w = d.path().join("w").display().to_string();
    std::fs::write(&bin, "#!/bin/sh\nmkdir -p /tmp/c6w && : > /tmp/c6w/health && cd /tmp/c6w && (python3 -m http.server --bind 127.0.0.1 $6 >/dev/null 2>&1 & echo $! > /tmp/c6w/pid)\nsleep 3\nexit 1\n".replace("/tmp/c6w", &w)).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ibos_model::ServerConfig::new(bin, m, 512);
    match ibos_model::LocalServer::start(&cfg).await {
        Ok(mut s) => { tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            println!("t3: start() said ready; our process still runs: {}; llm() still hands out a client: {}", s.is_running(), s.llm().is_ok()); }
        Err(e) => println!("t3: refused: {e}"),
    }
    println!("t3: arguments: {:?}", ibos_model::runner::server_args(std::path::Path::new("m"), 1, 512));
    if let Ok(p) = std::fs::read_to_string(format!("{w}/pid")) { let _ = std::process::Command::new("kill").arg(p.trim()).status(); }
}
