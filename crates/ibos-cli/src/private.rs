//! `intelli-rust private ...`: the encrypted store of private data the agent can type by name, and its unlocking.

use std::io::Read as _;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use ibos_vault::{KdfParams, Vault};

#[derive(Debug, Subcommand)]
pub(crate) enum PrivateCommand {
    /// Create the encrypted store (asks for a passphrase; there is no recovery if you forget it)
    Init,
    /// Save one value. Its text is read from the terminal without echo, or from stdin with --stdin.
    Add {
        label: String,
        /// Site it may be typed on (repeatable; `*.example.com`; `*` only for non-sensitive values)
        #[arg(long = "site", required = true)]
        sites: Vec<String>,
        /// Ask before typing it (default for passwords, cards and the like, judged by the label)
        #[arg(long)]
        sensitive: bool,
        #[arg(long)]
        stdin: bool,
    },
    /// Import a file: JSON `{"label": "value"}`, a `.env` file, or CSV rows `label,value,site;site`
    Import {
        file: PathBuf,
        #[arg(long = "site")]
        sites: Vec<String>,
    },
    /// List labels and the sites they work on (never values)
    List,
    /// Delete one entry
    Remove { label: String },
}

#[derive(Debug, Args)]
pub(crate) struct PrivateArgs {
    #[command(subcommand)]
    command: PrivateCommand,
}

pub(crate) fn vault_path() -> PathBuf {
    std::env::var_os("INTELLI_VAULT")
        .map_or_else(|| ibos_search::paths::config_dir().join("private.vault"), PathBuf::from)
}

/// The passphrase: `INTELLI_VAULT_PASSPHRASE` (for scripts), else asked for on the terminal without echo.
pub(crate) fn passphrase(prompt: &str) -> Result<String> {
    if let Ok(p) = std::env::var("INTELLI_VAULT_PASSPHRASE")
        && !p.is_empty()
    {
        return Ok(p);
    }
    rpassword::prompt_password(prompt)
        .context("a passphrase is needed (set INTELLI_VAULT_PASSPHRASE or run in a terminal)")
}

pub(crate) fn open() -> Result<Vault> {
    let path = vault_path();
    if !Vault::exists(&path) {
        bail!("no private data store yet: run `intelli-rust private init` first ({})", path.display());
    }
    Ok(Vault::open(&path, &passphrase("Passphrase for your private data: ")?)?)
}

pub(crate) fn run(a: &PrivateArgs) -> Result<ExitCode> {
    match &a.command {
        PrivateCommand::Init => {
            let path = vault_path();
            let first = passphrase("Choose a passphrase for your private data: ")?;
            if std::env::var("INTELLI_VAULT_PASSPHRASE").is_err() && rpassword::prompt_password("Again: ")? != first {
                bail!("the two passphrases differ");
            }
            if first.chars().count() < 10 {
                bail!("use at least 10 characters: this passphrase is the only thing protecting the file");
            }
            Vault::create(&path, &first, KdfParams::interactive())?;
            println!(
                "Created {} (readable only by you). Add values with `intelli-rust private add` or import a file.",
                path.display()
            );
        }
        PrivateCommand::Add { label, sites, sensitive, stdin } => {
            let mut v = open()?;
            let value = if *stdin {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s.trim_end_matches(['\n', '\r']).to_owned()
            } else {
                rpassword::prompt_password(format!("Value for {label} (hidden): "))?
            };
            let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
            v.set(label, &value, &sites, *sensitive || ibos_vault::looks_sensitive(label))?;
            v.save()?;
            println!("Saved {label} for {}", sites.join(", "));
        }
        PrivateCommand::Import { file, sites } => {
            let mut v = open()?;
            let text = std::fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
            let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
            let n = v.import(&text, &sites)?;
            v.save()?;
            println!(
                "Imported {n} entries. Delete {} now if it was only a temporary copy: it holds the values in plain text.",
                file.display()
            );
        }
        PrivateCommand::List => {
            let v = open()?;
            let labels = v.labels();
            if labels.is_empty() {
                println!("The store is empty.");
            }
            for l in labels {
                println!("{:<28} {:<10} {}", l.label, if l.sensitive { "asks first" } else { "" }, l.sites.join(", "));
            }
        }
        PrivateCommand::Remove { label } => {
            let mut v = open()?;
            if !v.remove(label) {
                bail!("no entry named {label}");
            }
            v.save()?;
            println!("Removed {label}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
