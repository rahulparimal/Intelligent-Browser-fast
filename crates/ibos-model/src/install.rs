//! Download, verify and install a model.
//!
//! * Nothing is fetched, and no file is created, without [`Consent::Given`].
//! * An entry without a pinned SHA-256 is refused.
//! * The download goes to `<id>/<file>.part` and is resumed with a `Range` request after an interruption.
//! * The file is hashed when complete. A mismatch deletes it. Only a verified file is renamed to its final name, so an installed
//!   model is never half written.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ModelError;
use crate::manifest::ModelEntry;

/// Whether the person has agreed to the download. A `bool` argument is easy to get backwards; this is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    Given,
    Missing,
}

impl From<bool> for Consent {
    fn from(b: bool) -> Self {
        if b { Self::Given } else { Self::Missing }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStatus {
    pub id: String,
    pub installed: bool,
    pub path: Option<PathBuf>,
    pub size_on_disk: u64,
    /// Bytes of an interrupted download that a re-run would resume from.
    pub partial_bytes: u64,
    pub pinned: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    id: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Installer {
    root: PathBuf,
    client: reqwest::Client,
}

fn allowed_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => u.scheme() == "https" || (u.scheme() == "http" && ibos_llm::net::is_loopback_url(url)),
        Err(_) => false,
    }
}

impl Installer {
    /// # Errors
    /// If the HTTP client cannot be built.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, ModelError> {
        // Hosts like huggingface.co redirect to a CDN: follow a few, but only to https (or this machine, for tests). The checksum,
        // not the route, is what makes the file trustworthy.
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !allowed_url(attempt.url().as_str()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        });
        let client = reqwest::Client::builder()
            .redirect(policy)
            .connect_timeout(std::time::Duration::from_secs(20))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| ModelError::Transport(e.to_string()))?;
        Ok(Self { root: root.into(), client })
    }

    pub fn dir(&self, entry: &ModelEntry) -> PathBuf {
        self.root.join(&entry.id)
    }

    pub fn model_path(&self, entry: &ModelEntry) -> PathBuf {
        self.dir(entry).join(&entry.file_name)
    }

    fn part_path(&self, entry: &ModelEntry) -> PathBuf {
        self.dir(entry).join(format!("{}.part", entry.file_name))
    }

    fn receipt_path(&self, entry: &ModelEntry) -> PathBuf {
        self.dir(entry).join("receipt.json")
    }

    /// What is on disk. Cheap: sizes only; use [`Installer::verify`] to re-hash.
    pub fn status(&self, entry: &ModelEntry) -> ModelStatus {
        let len = |p: &Path| fs::metadata(p).map_or(0, |m| m.len());
        let path = self.model_path(entry);
        let installed = path.is_file() && self.receipt_matches(entry, len(&path));
        ModelStatus {
            id: entry.id.clone(),
            installed,
            path: installed.then_some(path.clone()),
            size_on_disk: len(&path),
            partial_bytes: len(&self.part_path(entry)),
            pinned: entry.is_pinned(),
        }
    }

    fn receipt_matches(&self, entry: &ModelEntry, size: u64) -> bool {
        fs::read_to_string(self.receipt_path(entry))
            .ok()
            .and_then(|s| serde_json::from_str::<Receipt>(&s).ok())
            .is_some_and(|r| r.id == entry.id && r.sha256.eq_ignore_ascii_case(&entry.sha256) && r.size_bytes == size)
    }

    /// Re-hash the installed file against the manifest.
    ///
    /// # Errors
    /// [`ModelError::NotInstalled`], [`ModelError::ChecksumMismatch`], I/O errors.
    pub fn verify(&self, entry: &ModelEntry) -> Result<(), ModelError> {
        let path = self.model_path(entry);
        if !path.is_file() {
            return Err(ModelError::NotInstalled(entry.id.clone()));
        }
        let actual = sha256_file(&path)?;
        if actual.eq_ignore_ascii_case(&entry.sha256) {
            Ok(())
        } else {
            Err(ModelError::ChecksumMismatch { expected: entry.sha256.clone(), actual })
        }
    }

    /// The path of an installed, pinned model.
    ///
    /// # Errors
    /// [`ModelError::NotInstalled`].
    pub fn installed_path(&self, entry: &ModelEntry) -> Result<PathBuf, ModelError> {
        let s = self.status(entry);
        s.path.filter(|_| s.installed && s.pinned).ok_or_else(|| ModelError::NotInstalled(entry.id.clone()))
    }

    /// Delete the model and any partial download.
    ///
    /// # Errors
    /// I/O errors. Returns whether anything was there.
    pub fn remove(&self, entry: &ModelEntry) -> Result<bool, ModelError> {
        if !entry.id_is_safe() {
            return Err(ModelError::Unknown(entry.id.clone()));
        }
        let dir = self.dir(entry);
        if !dir.exists() {
            return Ok(false);
        }
        fs::remove_dir_all(dir)?;
        Ok(true)
    }

    /// Download, verify and install. `progress(done, total)` is called as bytes arrive. Returns the installed path.
    ///
    /// # Errors
    /// See [`ModelError`]. Every refusal that does not need the network (consent, pin, URL) happens before any file is touched.
    pub async fn install(
        &self,
        entry: &ModelEntry,
        consent: Consent,
        mut progress: impl FnMut(u64, Option<u64>) + Send,
    ) -> Result<PathBuf, ModelError> {
        if consent != Consent::Given {
            return Err(ModelError::ConsentRequired { mb: entry.approx_size_mb, host: entry.host() });
        }
        if !entry.id_is_safe() {
            return Err(ModelError::Unknown(entry.id.clone()));
        }
        if !entry.is_pinned() {
            return Err(ModelError::NotPinned { id: entry.id.clone() });
        }
        if entry.url.is_empty() {
            return Err(ModelError::NoUrl { id: entry.id.clone() });
        }
        if !allowed_url(&entry.url) {
            return Err(ModelError::BadUrl(entry.url.clone()));
        }
        let final_path = self.model_path(entry);
        if self.status(entry).installed && self.verify(entry).is_ok() {
            return Ok(final_path);
        }
        fs::create_dir_all(self.dir(entry))?;
        let part = self.part_path(entry);
        self.fetch_into(entry, &part, &mut progress).await?;

        let size = fs::metadata(&part)?.len();
        if let Some(want) = entry.size_bytes {
            if size < want {
                return Err(ModelError::Incomplete { have: size, want });
            }
            if size > want {
                let _ = fs::remove_file(&part);
                return Err(ModelError::TooLarge { want });
            }
        }
        let actual = sha256_file(&part)?;
        if !actual.eq_ignore_ascii_case(&entry.sha256) {
            let _ = fs::remove_file(&part);
            return Err(ModelError::ChecksumMismatch { expected: entry.sha256.clone(), actual });
        }
        // verified: make it durable, then publish with one rename
        OpenOptions::new().write(true).open(&part)?.sync_all()?;
        let receipt = Receipt { id: entry.id.clone(), sha256: entry.sha256.to_ascii_lowercase(), size_bytes: size };
        let receipt_tmp = self.dir(entry).join("receipt.json.tmp");
        fs::write(&receipt_tmp, serde_json::to_vec_pretty(&receipt).map_err(|e| ModelError::Other(e.to_string()))?)?;
        fs::rename(&part, &final_path)?;
        fs::rename(&receipt_tmp, self.receipt_path(entry))?;
        Ok(final_path)
    }

    /// Fetch `entry.url` into `part`, continuing from what is already there.
    async fn fetch_into(
        &self,
        entry: &ModelEntry,
        part: &Path,
        progress: &mut (impl FnMut(u64, Option<u64>) + Send),
    ) -> Result<(), ModelError> {
        let mut have = fs::metadata(part).map_or(0, |m| m.len());
        if entry.size_bytes.is_some_and(|want| have > want) {
            fs::remove_file(part)?;
            have = 0;
        }
        for _attempt in 0..2 {
            if entry.size_bytes == Some(have) && have > 0 {
                return Ok(()); // already complete: only the checksum is left
            }
            let mut req = self.client.get(&entry.url);
            if have > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
            }
            let mut resp = req.send().await.map_err(|e| ModelError::Transport(e.to_string()))?;
            let status = resp.status().as_u16();
            let (append, total) = match status {
                206 => {
                    // the server must continue exactly where we stopped
                    let start = resp
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("bytes "))
                        .and_then(|v| v.split(['-', '/']).next())
                        .and_then(|v| v.parse::<u64>().ok());
                    if start != Some(have) {
                        fs::remove_file(part)?;
                        have = 0;
                        continue;
                    }
                    (true, resp.content_length().map(|n| n + have))
                }
                200 => (false, resp.content_length()), // no resume support: start over
                416 => {
                    // our partial file is not a prefix of what the server has
                    fs::remove_file(part)?;
                    have = 0;
                    continue;
                }
                other => return Err(ModelError::Http(other)),
            };
            let mut file = if append {
                OpenOptions::new().append(true).open(part)?
            } else {
                have = 0;
                File::create(part)?
            };
            let mut done = have;
            progress(done, total.or(entry.size_bytes));
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        done += chunk.len() as u64;
                        if entry.size_bytes.is_some_and(|want| done > want) {
                            drop(file);
                            let _ = fs::remove_file(part);
                            return Err(ModelError::TooLarge { want: entry.size_bytes.unwrap_or(0) });
                        }
                        file.write_all(&chunk)?;
                        progress(done, total.or(entry.size_bytes));
                    }
                    Ok(None) => break,
                    Err(e) => {
                        file.flush()?;
                        return Err(ModelError::Transport(format!(
                            "{e}; {done} bytes are kept, run the install again to resume"
                        )));
                    }
                }
            }
            file.flush()?;
            return Ok(());
        }
        Err(ModelError::Transport("the server would not resume the download".into()))
    }
}

/// SHA-256 of a file as lower-case hex, read in 1 MiB pieces.
///
/// # Errors
/// I/O errors.
pub fn sha256_file(path: &Path) -> Result<String, ModelError> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_a_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        fs::write(&p, b"abc").unwrap();
        assert_eq!(sha256_file(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn only_https_or_local_http() {
        assert!(allowed_url("https://huggingface.co/x"));
        assert!(allowed_url("http://127.0.0.1:9/x"));
        for bad in
            ["http://example.com/x", "ftp://example.com/x", "file:///etc/passwd", "http://localhost.evil.test/", ""]
        {
            assert!(!allowed_url(bad), "{bad}");
        }
    }
}
