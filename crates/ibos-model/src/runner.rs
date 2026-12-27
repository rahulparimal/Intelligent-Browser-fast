//! Runs `llama-server` (llama.cpp) for the installed model and hands out an `ibos-llm` client for it.
//!
//! * The server always gets `--host 127.0.0.1` and a random free port; the address cannot be changed by the caller.
//! * It is started with the model file only: no `-hf`, no URL, so it has nothing to download. Proxy, Hugging Face and
//!   `LLAMA_ARG_*` environment variables are removed from its environment.
//! * The process is killed when [`LocalServer`] is dropped.
//! * The client is [`ibos_llm::OpenAiCompat`] on a loopback URL, which already ignores system proxies and refuses redirects.

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ibos_llm::OpenAiCompat;
use tokio::process::{Child, Command};

use crate::ModelError;

/// The only address the model server ever listens on.
pub const BIND_HOST: &str = "127.0.0.1";

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub binary: PathBuf,
    pub model: PathBuf,
    pub ctx: u32,
    pub ready_timeout: Duration,
    /// Where the server's own output goes (a file in the config dir); `None` discards it.
    pub log_file: Option<PathBuf>,
}

impl ServerConfig {
    pub fn new(binary: PathBuf, model: PathBuf, ctx: u32) -> Self {
        Self { binary, model, ctx, ready_timeout: Duration::from_secs(120), log_file: None }
    }
}

/// The command-line arguments for `llama-server`. Kept in one place so a test can see that nothing else is ever passed.
pub fn server_args(model: &Path, port: u16, ctx: u32) -> Vec<OsString> {
    vec![
        "-m".into(),
        model.as_os_str().to_owned(),
        "--host".into(),
        BIND_HOST.into(),
        "--port".into(),
        port.to_string().into(),
        "-c".into(),
        ctx.to_string().into(),
    ]
}

/// `IBOS_LLAMA_SERVER`, else `<config>/bin/llama-server`, else `llama-server` on `PATH`.
pub fn find_server_binary() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
    if let Some(p) = std::env::var_os("IBOS_LLAMA_SERVER").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let own = ibos_search::paths::config_dir().join("bin").join(exe);
    if own.is_file() {
        return Some(own);
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(exe)).find(|p| p.is_file()))
}

/// Environment variables the server must not inherit: its own option overrides, Hugging Face credentials and proxies.
fn should_scrub(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    k.starts_with("LLAMA_ARG_") || k.starts_with("HF_") || k.starts_with("HUGGING_FACE") || k.ends_with("_PROXY")
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?.local_addr()?.port())
}

#[derive(Debug)]
pub struct LocalServer {
    child: Child,
    port: u16,
}

impl LocalServer {
    /// Start the server and wait until it answers `/health`.
    ///
    /// # Errors
    /// [`ModelError::NotInstalled`] if the model file is missing, [`ModelError::ServerNotReady`] if the process exits or does not
    /// answer in time (the process is killed).
    pub async fn start(cfg: &ServerConfig) -> Result<Self, ModelError> {
        if !cfg.model.is_file() {
            return Err(ModelError::NotInstalled(cfg.model.display().to_string()));
        }
        let mut last = String::new();
        for _ in 0..3 {
            let port = free_port()?;
            let mut cmd = Command::new(&cfg.binary);
            cmd.args(server_args(&cfg.model, port, cfg.ctx)).stdin(Stdio::null()).kill_on_drop(true);
            for (k, _) in std::env::vars_os() {
                if should_scrub(&k.to_string_lossy()) {
                    cmd.env_remove(&k);
                }
            }
            match &cfg.log_file {
                Some(p) => {
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    let f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
                    cmd.stdout(f.try_clone()?).stderr(f);
                }
                None => {
                    cmd.stdout(Stdio::null()).stderr(Stdio::null());
                }
            }
            let child =
                cmd.spawn().map_err(|e| ModelError::ServerNotReady(format!("{}: {e}", cfg.binary.display())))?;
            let mut server = Self { child, port };
            match server.wait_ready(cfg.ready_timeout).await {
                Ok(()) => return Ok(server),
                Err(Wait::Exited(why)) => last = why, // most likely the port was taken in between: try another
                Err(Wait::Timeout) => {
                    return Err(ModelError::ServerNotReady(format!("no answer within {:?}", cfg.ready_timeout)));
                }
            }
        }
        Err(ModelError::ServerNotReady(last))
    }

    async fn wait_ready(&mut self, timeout: Duration) -> Result<(), Wait> {
        let http =
            reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build().map_err(|_| Wait::Timeout)?;
        let url = format!("{}/health", self.root_url());
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(Wait::Exited(format!("the server exited early ({status})")));
            }
            if http.get(&url).send().await.is_ok_and(|r| r.status().is_success()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = self.child.start_kill();
                return Err(Wait::Timeout);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    fn root_url(&self) -> String {
        format!("http://{BIND_HOST}:{}", self.port)
    }

    /// `http://127.0.0.1:<port>/v1`
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.root_url())
    }

    /// A client for the running server, usable wherever the agent takes an `Llm`.
    ///
    /// # Errors
    /// If the client cannot be built.
    pub fn llm(&self) -> Result<OpenAiCompat, ModelError> {
        OpenAiCompat::new(&self.base_url(), None, Duration::from_mins(5)).map_err(|e| ModelError::Other(e.to_string()))
    }

    /// Whether the process is still running.
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Stop the server and wait for it.
    pub async fn stop(&mut self) {
        let _ = self.child.kill().await;
    }
}

enum Wait {
    Exited(String),
    Timeout,
}

#[cfg(test)]
mod tests {
    use super::should_scrub;

    #[test]
    fn scrubs_overrides_credentials_and_proxies_only() {
        for k in ["LLAMA_ARG_HOST", "HF_TOKEN", "HUGGING_FACE_HUB_TOKEN", "https_proxy", "HTTP_PROXY", "ALL_PROXY"] {
            assert!(should_scrub(k), "{k}");
        }
        for k in ["PATH", "HOME", "SystemRoot", "LD_LIBRARY_PATH", "CUDA_VISIBLE_DEVICES", "NO_PROXY_X"] {
            assert!(!should_scrub(k), "{k}");
        }
    }
}
