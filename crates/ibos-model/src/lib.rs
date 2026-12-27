//! The small local model.
//!
//! * [`manifest`]: which model, pinned by URL and SHA-256 (the weights are never part of the binary).
//! * [`install`]: a download that happens only after explicit consent, resumes, is verified and is installed atomically.
//! * [`ram`]: can this machine run it next to a browser?
//! * [`runner`]: supervises `llama-server` on 127.0.0.1 and hands out an `ibos-llm` client for it.
//! * [`route`]: confidential tasks go to the local model only; there is no fall-back to a hosted one.

pub mod install;
pub mod manifest;
pub mod ram;
pub mod route;
pub mod runner;

pub use install::{Consent, Installer, ModelStatus};
pub use manifest::{Manifest, ModelEntry};
pub use ram::{RamVerdict, assess};
pub use route::{RouteError, Routed, Router};
pub use runner::{LocalServer, ServerConfig};

use std::path::PathBuf;

/// Where models are kept: `<config dir>/models` (`INTELLI_HOME` moves it).
pub fn models_dir() -> PathBuf {
    ibos_search::paths::config_dir().join("models")
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("downloading the model needs your consent: re-run with --yes (about {mb} MB from {host})")]
    ConsentRequired { mb: u64, host: String },
    #[error(
        "the manifest has no pinned checksum for {id} yet, so a download could not be verified and is refused. A maintainer fills it in with `training/publish.py`"
    )]
    NotPinned { id: String },
    #[error("{id} has no download URL (it has not been published)")]
    NoUrl { id: String },
    #[error("unknown model {0:?}; `intelli-rust model status` lists the known ones")]
    Unknown(String),
    #[error("refusing URL {0}: only https (or http to this machine) is allowed")]
    BadUrl(String),
    #[error("download failed: HTTP {0}")]
    Http(u16),
    #[error("download failed: {0}")]
    Transport(String),
    #[error("the download stopped at {have} of {want} bytes; run the install again to resume")]
    Incomplete { have: u64, want: u64 },
    #[error("the server sent more than the {want} bytes the manifest says; the partial file was deleted")]
    TooLarge { want: u64 },
    #[error(
        "checksum mismatch: expected {expected}, got {actual}; the downloaded file was deleted and nothing was installed"
    )]
    ChecksumMismatch { expected: String, actual: String },
    #[error(
        "this machine has {have_gb:.1} GB of memory and {id} needs at least {need_gb} GB; pass --force to try anyway"
    )]
    NotEnoughRam { id: String, have_gb: f64, need_gb: u64 },
    #[error("model {0} is not installed; run `intelli-rust model install`")]
    NotInstalled(String),
    #[error(
        "could not find llama-server. Install llama.cpp (https://github.com/ggml-org/llama.cpp) and put llama-server on your PATH, or set IBOS_LLAMA_SERVER to its full path"
    )]
    NoServerBinary,
    #[error("the model server did not become ready: {0}")]
    ServerNotReady(String),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}
