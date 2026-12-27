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
