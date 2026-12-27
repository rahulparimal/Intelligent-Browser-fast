//! `intelli-rust model ...` and `run --confidential`, black-box, against an isolated config directory.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use assert_cmd::Command;
use predicates::prelude::*;

fn cmd(home: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    c.env("INTELLI_HOME", home).env_remove("INTELLI_LOG").env_remove("IBOS_LLAMA_SERVER");
    c
}

#[test]
fn status_lists_the_default_model_as_not_published_and_creates_nothing() {
    let t = tempfile::tempdir().unwrap();
    cmd(t.path())
        .args(["model", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("qwen2.5-1.5b-instruct-q4_k_m").and(predicate::str::contains("[default]")))
        .stdout(predicate::str::contains("not published yet"));
    assert!(!t.path().join("models").exists(), "status must not create anything");
    let out = cmd(t.path()).args(["model", "status", "--json"]).assert().success().get_output().stdout.clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["models"][0]["installed"], false);
    assert_eq!(v["models"][0]["pinned"], false);
}

#[test]
fn install_is_refused_while_the_checksum_is_a_placeholder_even_with_yes() {
    let t = tempfile::tempdir().unwrap();
    cmd(t.path())
        .args(["model", "install", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no pinned checksum"));
    assert!(!t.path().join("models").exists());
}

#[test]
fn remove_of_a_model_that_is_not_there_is_harmless_and_unknown_ids_are_errors() {
    let t = tempfile::tempdir().unwrap();
    cmd(t.path()).args(["model", "remove"]).assert().success().stdout(predicate::str::contains("was not installed"));
    cmd(t.path())
        .args(["model", "remove", "../../etc"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown model"));
}

#[test]
fn serve_without_an_installed_model_says_what_to_do() {
    let t = tempfile::tempdir().unwrap();
    cmd(t.path()).args(["model", "serve"]).assert().failure().stderr(predicate::str::contains("not installed"));
}
