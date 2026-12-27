//! `intelli-rust model status|install|remove|serve`: the small local model. Nothing is downloaded without a yes.

use std::io::{IsTerminal, Write as _};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use ibos_model::runner::find_server_binary;
use ibos_model::{Consent, Installer, LocalServer, Manifest, ModelEntry, ModelError, RamVerdict, ServerConfig};

#[derive(Debug, Args)]
pub(crate) struct ModelArgs {
    #[command(subcommand)]
    command: ModelCommand,
}

#[derive(Debug, Subcommand)]
enum ModelCommand {
    /// What is installed, what could be, and whether this machine can run it
    Status {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Download and verify the model (asks first; `--yes` answers for you)
    Install {
        /// Model id (default: the manifest's default)
        id: Option<String>,
        /// You agree to the download
        #[arg(long)]
        yes: bool,
        /// Install even if this machine has less memory than the model needs
        #[arg(long)]
        force: bool,
    },
    /// Delete the model and any partial download
    Remove { id: Option<String> },
    /// Run the model as a server on 127.0.0.1 (this machine only) until you press Ctrl-C
    Serve { id: Option<String> },
}

fn installer() -> Result<Installer> {
    Ok(Installer::new(ibos_model::models_dir())?)
}

fn gb(mb: u64) -> String {
    format!("{:.1} GB", mb as f64 / 1000.0)
}

pub(crate) async fn run(a: ModelArgs) -> Result<ExitCode> {
    let manifest = Manifest::embedded();
    match a.command {
        ModelCommand::Status { json } => status(&manifest, json),
        ModelCommand::Install { id, yes, force } => install(manifest.get(id.as_deref())?, yes, force).await,
        ModelCommand::Remove { id } => {
            let e = manifest.get(id.as_deref())?;
            if installer()?.remove(e)? {
                println!("removed {}", e.id);
            } else {
                println!("{} was not installed", e.id);
            }
            Ok(ExitCode::SUCCESS)
        }
        ModelCommand::Serve { id } => serve(manifest.get(id.as_deref())?).await,
    }
}

fn status(m: &Manifest, json: bool) -> Result<ExitCode> {
    let inst = installer()?;
    let ram = ibos_model::ram::total_ram_bytes();
    let server = find_server_binary();
    if json {
        let rows: Vec<_> = m
            .models
            .iter()
            .map(|e| {
                let s = inst.status(e);
                serde_json::json!({"id": e.id, "default": e.id == m.default, "license": e.license, "quant": e.quant,
                    "min_ram_gb": e.min_ram_gb, "pinned": s.pinned, "installed": s.installed, "path": s.path,
                    "partial_bytes": s.partial_bytes, "tuned_for_browser": e.tuned_for_browser})
            })
            .collect();
        let out = serde_json::json!({"models": rows, "total_ram_bytes": ram, "llama_server": server});
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    println!("models directory: {}", ibos_model::models_dir().display());
    match &server {
        Some(p) => println!("llama-server:     {}", p.display()),
        None => println!("llama-server:     not found (install llama.cpp, or set IBOS_LLAMA_SERVER)"),
    }
    match ram {
        Some(b) => println!("memory:           {:.1} GB", b as f64 / 1024.0_f64.powi(3)),
        None => println!("memory:           unknown"),
    }
    for e in &m.models {
        let s = inst.status(e);
        let state = if s.installed {
            "installed".to_owned()
        } else if !s.pinned {
            "not published yet (no pinned checksum, so it cannot be installed)".to_owned()
        } else if s.partial_bytes > 0 {
            format!("partial download: {} MB (install resumes)", s.partial_bytes / 1_000_000)
        } else {
            "not installed".to_owned()
        };
        let ram_note = match ibos_model::assess(e, ram) {
            RamVerdict::Ok => "fits",
            RamVerdict::Tight { .. } => "fits, but tight with a browser open",
            RamVerdict::TooSmall { .. } => "NOT ENOUGH MEMORY",
            RamVerdict::Unknown => "memory unknown",
        };
        println!(
            "\n{}{}\n  id: {}\n  {} download, {}, {}, needs {} GB RAM ({ram_note})\n  state: {state}",
            e.name,
            if e.id == m.default { "  [default]" } else { "" },
            e.id,
            gb(e.approx_size_mb),
            e.license,
            e.quant,
            e.min_ram_gb
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn ask(question: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

async fn install(e: &ModelEntry, yes: bool, force: bool) -> Result<ExitCode> {
    if !e.is_pinned() {
        bail!(ModelError::NotPinned { id: e.id.clone() });
    }
    match ibos_model::assess(e, ibos_model::ram::total_ram_bytes()) {
        RamVerdict::TooSmall { have_gb, need_gb } if !force => {
            bail!(ModelError::NotEnoughRam { id: e.id.clone(), have_gb, need_gb });
        }
        RamVerdict::Tight { have_gb, comfortable_gb } => {
            eprintln!(
                "note: this machine has {have_gb:.1} GB; {comfortable_gb} GB is comfortable with a browser open. It will run, possibly slowly."
            );
        }
        _ => {}
    }
    let consent = Consent::from(
        yes || ask(&format!(
            "Download {} ({}, {}) from {}? Nothing else is sent; the file is checked against a pinned checksum.",
            e.name,
            gb(e.approx_size_mb),
            e.license,
            e.host()
        )),
    );
    let mut last_pct = u64::MAX;
    let path = installer()?
        .install(e, consent, |done, total| {
            if let Some(t) = total.filter(|t| *t > 0) {
                let pct = done * 100 / t / 5 * 5;
                if pct != last_pct {
                    last_pct = pct;
                    eprintln!("downloading… {pct}%");
                }
            }
        })
        .await;
    match path {
        Ok(p) => {
            println!("installed and verified: {}", p.display());
            Ok(ExitCode::SUCCESS)
        }
        Err(err @ ModelError::ConsentRequired { .. }) => {
            eprintln!("{err}");
            Ok(ExitCode::FAILURE)
        }
        Err(err) => Err(err.into()),
    }
}

/// The installed file of `e`, after hashing it again: a model that was changed on disk is not run.
fn verified_path(inst: &Installer, e: &ModelEntry) -> Result<std::path::PathBuf> {
    let path = inst.installed_path(e)?;
    inst.verify(e).context("the installed model no longer matches its checksum; remove it and install again")?;
    Ok(path)
}

/// Start the local server for the default (or given) model. Re-hashes the file first: a model that was changed on disk is not run.
pub(crate) async fn start_local() -> Result<LocalServer> {
    let m = Manifest::embedded();
    let e = m.default_entry().context("manifest has no default model")?;
    let path = verified_path(&installer()?, e)?;
    let bin = find_server_binary().ok_or(ModelError::NoServerBinary)?;
    let mut cfg = ServerConfig::new(bin, path, e.ctx);
    cfg.log_file = Some(ibos_search::paths::config_dir().join("logs").join("llama-server.log"));
    Ok(LocalServer::start(&cfg).await?)
}

async fn serve(e: &ModelEntry) -> Result<ExitCode> {
    if Manifest::embedded().default != e.id {
        bail!("only the default model can be served for now");
    }
    let mut s = start_local().await?;
    println!("local model ready on {} (this machine only). Press Ctrl-C to stop.", s.base_url());
    println!("use it:  intelli-rust run \"…\" --model compat:local --base-url {}", s.base_url());
    tokio::signal::ctrl_c().await?;
    s.stop().await;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash check before a model is started (C147): same size, other bytes, so only re-hashing notices.
    #[test]
    fn a_model_changed_on_disk_is_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let inst = Installer::new(dir.path()).unwrap();
        let data = vec![7u8; 4096];
        let mut e = Manifest::embedded().models[0].clone();
        e.size_bytes = Some(data.len() as u64);
        std::fs::create_dir_all(inst.dir(&e)).unwrap();
        std::fs::write(inst.model_path(&e), &data).unwrap();
        e.sha256 = ibos_model::install::sha256_file(&inst.model_path(&e)).unwrap();
        std::fs::write(
            inst.dir(&e).join("receipt.json"),
            format!(r#"{{"id":"{}","sha256":"{}","size_bytes":{}}}"#, e.id, e.sha256, data.len()),
        )
        .unwrap();
        assert!(verified_path(&inst, &e).is_ok());
        let mut other = data;
        other[100] ^= 1;
        std::fs::write(inst.model_path(&e), other).unwrap();
        let err = format!("{:#}", verified_path(&inst, &e).unwrap_err());
        assert!(err.contains("no longer matches its checksum"), "{err}");
    }
}
