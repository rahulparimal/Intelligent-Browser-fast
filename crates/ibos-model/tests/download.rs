//! The downloader against a fake HTTP server: consent, pinning, checksum, resume, atomic install.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ibos_model::install::sha256_file;
use ibos_model::{Consent, Installer, Manifest, ModelEntry, ModelError};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Default)]
struct Seen {
    ranges: Mutex<Vec<Option<String>>>,
    hits: AtomicUsize,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Honours `Range`.
    Normal,
    /// The first (full) response is cut off after this many bytes.
    CutFirst(usize),
    /// Ignores `Range` and always sends everything.
    NoRange,
    /// Always HTTP 500.
    Fail,
}

async fn serve(data: Vec<u8>, mode: Mode) -> (String, Arc<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/model.gguf", l.local_addr().unwrap().port());
    let seen = Arc::new(Seen::default());
    let s2 = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let range = req.lines().find_map(|l| {
                l.to_ascii_lowercase().strip_prefix("range: bytes=").map(|v| v.trim_end_matches('-').to_owned())
            });
            let first = s2.hits.fetch_add(1, Ordering::SeqCst) == 0;
            s2.ranges.lock().unwrap().push(range.clone());
            if mode == Mode::Fail {
                sock.write_all(b"HTTP/1.1 500 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                continue;
            }
            let start = match (&range, mode) {
                (Some(r), Mode::Normal | Mode::CutFirst(_)) => r.parse::<usize>().unwrap(),
                _ => 0,
            };
            let body = &data[start..];
            let head = if start > 0 {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len() - 1,
                    data.len(),
                    body.len()
                )
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            };
            sock.write_all(head.as_bytes()).await.unwrap();
            match mode {
                Mode::CutFirst(k) if first => {
                    sock.write_all(&body[..k]).await.unwrap(); // then drop the connection with bytes missing
                }
                _ => sock.write_all(body).await.unwrap(),
            }
            let _ = sock.shutdown().await;
        }
    });
    (url, seen)
}

fn entry(url: &str, data: &[u8]) -> ModelEntry {
    let mut e = Manifest::embedded().models[0].clone();
    url.clone_into(&mut e.url);
    e.sha256 = hex::encode(Sha256::digest(data));
    e.size_bytes = Some(data.len() as u64);
    e
}

fn blob(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i.wrapping_mul(31) % 251) as u8).collect()
}

#[tokio::test]
async fn refuses_without_consent_and_touches_nothing() {
    let data = blob(1000);
    let (url, seen) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path().join("models")).unwrap();
    let e = entry(&url, &data);
    let err = inst.install(&e, Consent::Missing, |_, _| {}).await.unwrap_err();
    assert!(matches!(err, ModelError::ConsentRequired { .. }), "{err}");
    assert_eq!(seen.hits.load(Ordering::SeqCst), 0, "no request without consent");
    assert!(!root.path().join("models").exists(), "no directory without consent");
    assert!(!inst.status(&e).installed);
}

#[tokio::test]
async fn refuses_an_unpinned_entry_even_with_consent() {
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = Manifest::embedded().models[0].clone(); // the shipped placeholder
    let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
    assert!(matches!(err, ModelError::NotPinned { .. }), "{err}");
    let mut e2 = entry("http://example.com/x", b"x"); // plain http to a remote host
    assert!(matches!(inst.install(&e2, Consent::Given, |_, _| {}).await.unwrap_err(), ModelError::BadUrl(_)));
    e2.url.clear();
    assert!(matches!(inst.install(&e2, Consent::Given, |_, _| {}).await.unwrap_err(), ModelError::NoUrl { .. }));
}

#[tokio::test]
async fn installs_and_verifies() {
    let data = blob(300_000);
    let (url, _) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    let last = Mutex::new((0, None));
    let path = inst.install(&e, true.into(), |d, t| *last.lock().unwrap() = (d, t)).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(*last.lock().unwrap(), (data.len() as u64, Some(data.len() as u64)));
    let s = inst.status(&e);
    assert!(s.installed && s.pinned && s.partial_bytes == 0 && s.path.as_deref() == Some(path.as_path()));
    inst.verify(&e).unwrap();
    assert!(!inst.dir(&e).join(format!("{}.part", e.file_name)).exists());
    // a second install does not download again
    let (url2, seen2) = serve(data.clone(), Mode::Fail).await;
    let mut again = e.clone();
    again.url = url2;
    inst.install(&again, Consent::Given, |_, _| {}).await.unwrap();
    assert_eq!(seen2.hits.load(Ordering::SeqCst), 0);
    // remove
    assert!(inst.remove(&e).unwrap());
    assert!(!inst.status(&e).installed);
    assert!(!inst.remove(&e).unwrap());
}

#[tokio::test]
async fn checksum_mismatch_installs_nothing_and_deletes_the_download() {
    let data = blob(5000);
    let (url, _) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let mut e = entry(&url, &data);
    e.sha256 = hex::encode(Sha256::digest(b"something else"));
    let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
    match err {
        ModelError::ChecksumMismatch { expected, actual } => {
            assert_eq!(expected, e.sha256);
            assert_eq!(actual, hex::encode(Sha256::digest(&data)));
        }
        other => panic!("{other}"),
    }
    let s = inst.status(&e);
    assert!(!s.installed && s.partial_bytes == 0 && !inst.model_path(&e).exists());
}

#[tokio::test]
async fn an_installed_file_that_was_tampered_with_fails_verification() {
    let data = blob(4000);
    let (url, _) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    let path = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap();
    let mut bad = data.clone();
    bad[10] ^= 1;
    std::fs::write(&path, bad).unwrap();
    assert!(matches!(inst.verify(&e), Err(ModelError::ChecksumMismatch { .. })));
    // `status` is a cheap size check by design; `serve` re-hashes with `verify` before it starts the model
    assert!(inst.status(&e).installed);
    std::fs::write(&path, &data[..100]).unwrap();
    assert!(!inst.status(&e).installed, "a file of another size is not installed");
}

#[tokio::test]
async fn resumes_an_interrupted_download_with_a_range_request() {
    let data = blob(200_000);
    let (url, seen) = serve(data.clone(), Mode::CutFirst(70_000)).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
    assert!(matches!(err, ModelError::Transport(_) | ModelError::Incomplete { .. }), "{err}");
    let kept = inst.status(&e).partial_bytes;
    assert!(kept > 0 && kept < data.len() as u64, "kept {kept}");
    assert!(!inst.status(&e).installed);
    let path = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap();
    assert_eq!(sha256_file(&path).unwrap(), e.sha256);
    let ranges = seen.ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 2);
    assert_eq!(ranges[0], None);
    assert_eq!(ranges[1], Some(kept.to_string()), "the second request starts where the first stopped");
}

#[tokio::test]
async fn a_server_that_ignores_range_restarts_cleanly() {
    let data = blob(50_000);
    let (url, _) = serve(data.clone(), Mode::NoRange).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    std::fs::create_dir_all(inst.dir(&e)).unwrap();
    std::fs::write(inst.dir(&e).join(format!("{}.part", e.file_name)), &data[..1234]).unwrap();
    let path = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data, "no duplicated prefix");
}

#[tokio::test]
async fn a_wrong_partial_file_is_caught_by_the_checksum() {
    let data = blob(50_000);
    let (url, _) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    std::fs::create_dir_all(inst.dir(&e)).unwrap();
    std::fs::write(inst.dir(&e).join(format!("{}.part", e.file_name)), vec![9u8; 1000]).unwrap(); // not a prefix of the file
    let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
    assert!(matches!(err, ModelError::ChecksumMismatch { .. }), "{err}");
    assert!(!inst.status(&e).installed);
    // the bad partial was removed, so the next try is clean
    inst.install(&e, Consent::Given, |_, _| {}).await.unwrap();
}

#[tokio::test]
async fn http_errors_are_reported() {
    let (url, _) = serve(vec![1], Mode::Fail).await;
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &[1]);
    assert!(matches!(inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err(), ModelError::Http(500)));
}

/// C147 (rule: id and file name are plain slugs): an entry that would write outside its own folder is refused before anything is
/// touched, even with consent and a pin.
#[tokio::test]
async fn an_unsafe_id_or_file_name_is_refused_before_anything_happens() {
    let data = blob(1000);
    let (url, seen) = serve(data.clone(), Mode::Normal).await;
    let root = tempfile::tempdir().unwrap();
    let models = root.path().join("models");
    let inst = Installer::new(&models).unwrap();
    for (id, file) in [
        ("../evil", "m.gguf"),
        ("a/b", "m.gguf"),
        (".hidden", "m.gguf"),
        ("ok-id", "../escape.gguf"),
        ("ok-id", "a\\b.gguf"),
    ] {
        let mut e = entry(&url, &data);
        id.clone_into(&mut e.id);
        file.clone_into(&mut e.file_name);
        let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
        assert!(matches!(err, ModelError::Unknown(_)), "{id} {file}: {err}");
    }
    assert_eq!(seen.hits.load(Ordering::SeqCst), 0, "a request was made");
    assert!(!models.exists() && !root.path().join("escape.gguf").exists());
}

/// C147 (rule: redirects only to https or this machine): a download that is redirected to plain http on another address stops.
/// `0.0.0.0` is not loopback for this rule, but a local server answers on it, so a followed redirect would install the file.
#[tokio::test]
async fn a_redirect_to_plain_http_is_not_followed() {
    let data = blob(1000);
    let (target, hits) = serve(data.clone(), Mode::Normal).await;
    let target = target.replace("127.0.0.1", "0.0.0.0");
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/model.gguf", l.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let head =
                format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            sock.write_all(head.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        }
    });
    let root = tempfile::tempdir().unwrap();
    let inst = Installer::new(root.path()).unwrap();
    let e = entry(&url, &data);
    let err = inst.install(&e, Consent::Given, |_, _| {}).await.unwrap_err();
    assert!(matches!(err, ModelError::Http(302)), "{err}");
    assert_eq!(hits.hits.load(Ordering::SeqCst), 0, "the redirect was followed");
    assert!(!inst.status(&e).installed);
}
