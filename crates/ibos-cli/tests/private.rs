//! The `private` commands through the real binary: values go in, only labels come out, and the file reveals nothing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use assert_cmd::Command;

fn cmd(home: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    c.env("INTELLI_HOME", home).env("INTELLI_VAULT_PASSPHRASE", "a long test passphrase").env_remove("INTELLI_LOG");
    c
}

#[test]
fn private_data_is_stored_encrypted_and_never_printed() {
    let home = tempfile::tempdir().unwrap();
    cmd(home.path()).args(["private", "list"]).assert().failure(); // no store yet
    cmd(home.path()).args(["private", "init"]).assert().success();
    cmd(home.path())
        .args(["private", "add", "bank.password", "--site", "bank.example", "--stdin"])
        .write_stdin("hunter2-CANARY-5521\n")
        .assert()
        .success();
    let file = home.path().join("docs.env");
    std::fs::write(&file, "FULL_NAME=Ada CANARY Lovelace\nWORK_EMAIL=ada@canary.example\n").unwrap();
    cmd(home.path()).args(["private", "import"]).arg(&file).args(["--site", "shop.example"]).assert().success();
    let out = cmd(home.path()).args(["private", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("bank.password") && text.contains("asks first") && text.contains("FULL_NAME"), "{text}");
    assert!(!text.contains("CANARY") && !text.contains("hunter2"), "a value was printed: {text}");
    let raw = String::from_utf8_lossy(&std::fs::read(home.path().join("private.vault")).unwrap()).to_string();
    assert!(
        !raw.contains("CANARY") && !raw.contains("bank.password") && !raw.contains("bank.example"),
        "readable data in the file"
    );
    // a wrong passphrase gets nothing
    let mut bad = Command::cargo_bin("intelli-rust").unwrap();
    bad.env("INTELLI_HOME", home.path())
        .env("INTELLI_VAULT_PASSPHRASE", "not the passphrase")
        .args(["private", "list"])
        .assert()
        .failure();
    cmd(home.path()).args(["private", "remove", "FULL_NAME"]).assert().success();
    assert!(
        !String::from_utf8_lossy(&cmd(home.path()).args(["private", "list"]).output().unwrap().stdout)
            .contains("FULL_NAME")
    );
}

#[test]
fn a_short_passphrase_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut c = Command::cargo_bin("intelli-rust").unwrap();
    c.env("INTELLI_HOME", home.path())
        .env("INTELLI_VAULT_PASSPHRASE", "short")
        .args(["private", "init"])
        .assert()
        .failure();
}
