//! Private data for filling forms, kept encrypted on this machine.
//!
//! The model never receives a value. It writes a placeholder such as `{{private:work_email}}` as the text to type; the agent
//! swaps in the real value at the last moment, directly into the browser, and only if the page it is on belongs to a site the
//! entry was saved for. Nothing here uses the network (the crate has no network dependency).
//!
//! * **At rest:** one file, XChaCha20-Poly1305 over the whole content; the key comes from a passphrase through Argon2id. The
//!   file reveals neither labels nor values; tampering is detected. Written atomically, readable only by the owner.
//! * **In memory:** decrypted values live in zeroing buffers and are wiped when dropped.
//! * **Sites:** every entry lists the sites it may be typed on (exact host, or `*.example.com`). A *sensitive* entry (a password,
//!   a card number) can never have the wildcard site `*`.
//!
//! What it cannot do: protect against malware that can read this process's memory or watch the keyboard, or against a page's own
//! scripts reading a field after it is filled (as with any password manager). The passphrase is the only key: there is no recovery.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("a vault already exists at {0}")]
    Exists(PathBuf),
    #[error("no vault at {0}")]
    Missing(PathBuf),
    #[error("wrong passphrase, or the vault file was changed or damaged")]
    Unlock,
    #[error("the vault file is not in a supported format")]
    Format,
    #[error("no private value is saved under the label `{0}`")]
    UnknownLabel(String),
    #[error("`{label}` is not saved for {host}: it may only be used on {allowed}")]
    WrongSite { label: String, host: String, allowed: String },
    #[error("a sensitive entry must name the sites it may be used on (the wildcard `*` is not allowed for it)")]
    SensitiveWildcard,
    #[error("an entry needs at least one site, or `*` for a non-sensitive one")]
    NoSites,
    #[error("labels use letters, digits, `_`, `-` and `.`, up to 64 characters")]
    BadLabel,
    #[error("cannot read the import: {0}")]
    Import(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Argon2id cost. [`KdfParams::interactive`] is the default; [`KdfParams::light`] exists for tests and must not be used for real
/// data.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl KdfParams {
    /// 64 MiB, 3 passes, 1 lane: well above the minimum guidance, about a quarter of a second on a laptop.
    pub fn interactive() -> Self {
        Self { m_kib: 64 * 1024, t: 3, p: 1 }
    }

    /// Fast and weak: for tests only.
    pub fn light() -> Self {
        Self { m_kib: 256, t: 1, p: 1 }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    value: String,
    sites: Vec<String>,
    sensitive: bool,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("value", &"<hidden>")
            .field("sites", &self.sites)
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

/// What may be shown about an entry: never the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelInfo {
    pub label: String,
    pub sites: Vec<String>,
    pub sensitive: bool,
}

#[derive(Serialize, Deserialize)]
struct File {
    v: u32,
    kdf: KdfParams,
    salt: String,
    nonce: String,
    ct: String,
}

pub struct Vault {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    kdf: KdfParams,
    salt: [u8; 16],
    entries: BTreeMap<String, Entry>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault").field("path", &self.path).field("entries", &self.entries.len()).finish_non_exhaustive()
    }
}

fn derive(pass: &str, salt: &[u8], kdf: KdfParams) -> Result<Zeroizing<[u8; 32]>, VaultError> {
    let params = Params::new(kdf.m_kib, kdf.t, kdf.p, Some(32)).map_err(|_| VaultError::Format)?;
    let mut key = Zeroizing::new([0_u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(pass.as_bytes(), salt, key.as_mut())
        .map_err(|_| VaultError::Format)?;
    Ok(key)
}

fn aad(kdf: KdfParams, salt: &str) -> Vec<u8> {
    format!("ibos-vault|1|{}|{}|{}|{salt}", kdf.m_kib, kdf.t, kdf.p).into_bytes()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0_u8; N];
    getrandom::fill(&mut b).expect("the operating system could not provide random bytes");
    b
}

fn valid_label(l: &str) -> bool {
    !l.is_empty() && l.len() <= 64 && l.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Does `url`'s host match one of `sites`? Exact host, or `*.example.com` for subdomains (not the bare domain). `*` matches any
/// site. Plain `http` counts only for loopback addresses (for local testing); everything else must be `https`.
pub fn site_allowed(url: &str, sites: &[String]) -> bool {
    let Ok(u) = Url::parse(url) else { return false };
    let Some(host) = u.host_str().map(str::to_lowercase) else { return false };
    let loopback = host == "localhost" || host == "127.0.0.1" || host == "[::1]" || host == "::1";
    if !(u.scheme() == "https" || (u.scheme() == "http" && loopback)) {
        return false;
    }
    sites.iter().any(|s| {
        let s = s.trim().to_lowercase();
        s == "*" || s == host || s.strip_prefix("*.").is_some_and(|base| host.ends_with(&format!(".{base}")))
    })
}

impl Vault {
    pub fn exists(path: &Path) -> bool {
        path.exists()
    }

    /// Make a new, empty vault. Fails if one is already there.
    pub fn create(path: &Path, passphrase: &str, kdf: KdfParams) -> Result<Self, VaultError> {
        if path.exists() {
            return Err(VaultError::Exists(path.to_path_buf()));
        }
        let salt = random::<16>();
        let key = derive(passphrase, &salt, kdf)?;
        let v = Self { path: path.to_path_buf(), key, kdf, salt, entries: BTreeMap::new() };
        v.save()?;
        Ok(v)
    }

    pub fn open(path: &Path, passphrase: &str) -> Result<Self, VaultError> {
        let raw = std::fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { VaultError::Missing(path.to_path_buf()) } else { e.into() }
        })?;
        let f: File = serde_json::from_slice(&raw).map_err(|_| VaultError::Format)?;
        if f.v != 1 {
            return Err(VaultError::Format);
        }
        let salt_bytes = hex::decode(&f.salt).map_err(|_| VaultError::Format)?;
        let salt: [u8; 16] = salt_bytes.as_slice().try_into().map_err(|_| VaultError::Format)?;
        let nonce = hex::decode(&f.nonce).map_err(|_| VaultError::Format)?;
        let ct = hex::decode(&f.ct).map_err(|_| VaultError::Format)?;
        if nonce.len() != 24 || f.kdf.m_kib > 1 << 20 || f.kdf.t > 20 || f.kdf.p > 16 {
            return Err(VaultError::Format); // also refuses a file that asks for absurd work
        }
        let key = derive(passphrase, &salt, f.kdf)?;
        let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice()).map_err(|_| VaultError::Format)?;
        let xnonce = XNonce::try_from(nonce.as_slice()).map_err(|_| VaultError::Format)?;
        let plain = Zeroizing::new(
            cipher.decrypt(&xnonce, Payload { msg: &ct, aad: &aad(f.kdf, &f.salt) }).map_err(|_| VaultError::Unlock)?,
        );
        let entries: BTreeMap<String, Entry> = serde_json::from_slice(&plain).map_err(|_| VaultError::Format)?;
        Ok(Self { path: path.to_path_buf(), key, kdf: f.kdf, salt, entries })
    }

    /// Encrypt and write atomically (temporary file, then rename), readable only by the owner.
    pub fn save(&self) -> Result<(), VaultError> {
        let plain = Zeroizing::new(serde_json::to_vec(&self.entries).map_err(|_| VaultError::Format)?);
        let nonce = random::<24>();
        let salt_hex = hex::encode(self.salt);
        let cipher = XChaCha20Poly1305::new_from_slice(self.key.as_slice()).map_err(|_| VaultError::Format)?;
        let xnonce = XNonce::try_from(nonce.as_slice()).map_err(|_| VaultError::Format)?;
        let ct = cipher
            .encrypt(&xnonce, Payload { msg: &plain, aad: &aad(self.kdf, &salt_hex) })
            .map_err(|_| VaultError::Format)?;
        let file = File { v: 1, kdf: self.kdf, salt: salt_hex, nonce: hex::encode(nonce), ct: hex::encode(ct) };
        let bytes = serde_json::to_vec(&file).map_err(|_| VaultError::Format)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Add or replace an entry. A sensitive entry may not use the wildcard site.
    pub fn set(&mut self, label: &str, value: &str, sites: &[&str], sensitive: bool) -> Result<(), VaultError> {
        if !valid_label(label) {
            return Err(VaultError::BadLabel);
        }
        let sites: Vec<String> = sites.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
        if sites.is_empty() {
            return Err(VaultError::NoSites);
        }
        if sensitive && sites.iter().any(|s| s == "*") {
            return Err(VaultError::SensitiveWildcard);
        }
        self.entries.insert(label.to_owned(), Entry { value: value.to_owned(), sites, sensitive });
        Ok(())
    }

    pub fn remove(&mut self, label: &str) -> bool {
        self.entries.remove(label).is_some()
    }

    /// Every entry's label, sites and sensitivity (never values).
    pub fn labels(&self) -> Vec<LabelInfo> {
        self.entries
            .iter()
            .map(|(l, e)| LabelInfo { label: l.clone(), sites: e.sites.clone(), sensitive: e.sensitive })
            .collect()
    }

    /// The labels that may be typed on `url`: what the model is told exists there.
    pub fn labels_for(&self, url: &str) -> Vec<LabelInfo> {
        self.labels().into_iter().filter(|l| site_allowed(url, &l.sites)).collect()
    }

    /// The value for `label`, if it may be used on `url`.
    pub fn reveal(&self, label: &str, url: &str) -> Result<Zeroizing<String>, VaultError> {
        let e = self.entries.get(label).ok_or_else(|| VaultError::UnknownLabel(label.to_owned()))?;
        if !site_allowed(url, &e.sites) {
            let host = Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| "this page".into());
            return Err(VaultError::WrongSite { label: label.to_owned(), host, allowed: e.sites.join(", ") });
        }
        Ok(Zeroizing::new(e.value.clone()))
    }

    /// Replace every `{{private:label}}` in `text` with its value for the page at `url`. All placeholders must resolve, or none
    /// does. Also reports whether any used entry is sensitive (the caller should then ask the user).
    pub fn resolve(&self, text: &str, url: &str) -> Result<Resolved, VaultError> {
        let mut out = Zeroizing::new(String::new());
        let mut used = Vec::new();
        let mut any_sensitive = false;
        let mut rest = text;
        while let Some(start) = rest.find("{{private:") {
            out.push_str(&rest[..start]);
            let after = &rest[start + "{{private:".len()..];
            let Some(end) = after.find("}}") else {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let label = after[..end].trim();
            let value = self.reveal(label, url)?;
            any_sensitive |= self.entries.get(label).is_some_and(|e| e.sensitive);
            out.push_str(&value);
            used.push(label.to_owned());
            rest = &after[end + 2..];
        }
        out.push_str(rest);
        Ok(Resolved { text: out, labels: used, sensitive: any_sensitive })
    }

    /// `text` with every saved value (4 characters or longer) replaced by `[private:label]`: a last line of defence for text that
    /// is about to leave this process (page text echoing what was typed, error messages).
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let mut by_len: Vec<(&String, &Entry)> =
            self.entries.iter().filter(|(_, e)| e.value.chars().count() >= 4).collect();
        by_len.sort_by_key(|(_, e)| std::cmp::Reverse(e.value.len()));
        for (label, e) in by_len {
            out = out.replace(&e.value, &format!("[private:{label}]"));
        }
        out
    }

    /// Like [`redact`](Self::redact), but only for sensitive entries and for the labels in `also` (values typed during this run).
    /// Ordinary entries that were not typed are left alone, so a city name in the page is not mangled.
    pub fn redact_scoped(&self, text: &str, also: &std::collections::HashSet<String>) -> String {
        let mut out = text.to_owned();
        let mut chosen: Vec<(&String, &Entry)> = self
            .entries
            .iter()
            .filter(|(l, e)| e.value.chars().count() >= 4 && (e.sensitive || also.contains(*l)))
            .collect();
        chosen.sort_by_key(|(_, e)| std::cmp::Reverse(e.value.len()));
        for (label, e) in chosen {
            for form in variants(&e.value) {
                out = out.replace(&form, &format!("[private:{label}]"));
            }
        }
        out
    }

    /// Import `{"label": "value"}` or `{"label": {"value":..,"sites":[..],"sensitive":..}}` (JSON), `LABEL=value` lines (.env), or
    /// `label,value,site;site` rows (CSV). `default_sites` apply to entries that name none. Returns how many were added.
    pub fn import(&mut self, contents: &str, default_sites: &[&str]) -> Result<usize, VaultError> {
        let trimmed = contents.trim_start();
        let mut added = 0;
        let mut add = |me: &mut Self,
                       label: &str,
                       value: &str,
                       sites: Vec<String>,
                       sensitive: Option<bool>|
         -> Result<(), VaultError> {
            let sensitive = sensitive.unwrap_or_else(|| looks_sensitive(label));
            let refs: Vec<&str> =
                if sites.is_empty() { default_sites.to_vec() } else { sites.iter().map(String::as_str).collect() };
            me.set(label, value, &refs, sensitive)?;
            added += 1;
            Ok(())
        };
        if trimmed.starts_with('{') {
            let v: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| VaultError::Import(e.to_string()))?;
            let obj = v.as_object().ok_or_else(|| VaultError::Import("expected a JSON object".into()))?;
            for (label, val) in obj {
                match val {
                    serde_json::Value::String(s) => add(self, label, s, vec![], None)?,
                    serde_json::Value::Object(o) => {
                        let value = o
                            .get("value")
                            .and_then(|x| x.as_str())
                            .ok_or_else(|| VaultError::Import(format!("`{label}` has no value")))?;
                        let sites = o.get("sites").and_then(|x| x.as_array()).map_or_else(Vec::new, |a| {
                            a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect()
                        });
                        add(self, label, value, sites, o.get("sensitive").and_then(serde_json::Value::as_bool))?;
                    }
                    other => add(self, label, &other.to_string(), vec![], None)?,
                }
            }
        } else if trimmed.contains(',') && !trimmed.lines().next().unwrap_or("").contains('=') {
            for line in trimmed.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
                let mut cols = line.splitn(3, ',');
                let (Some(label), Some(value)) = (cols.next(), cols.next()) else {
                    return Err(VaultError::Import(format!("bad row: {line}")));
                };
                let sites = cols.next().map_or_else(Vec::new, |s| {
                    s.split(';').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect()
                });
                add(self, label.trim(), value.trim(), sites, None)?;
            }
        } else {
            for line in trimmed.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
                let (label, value) =
                    line.split_once('=').ok_or_else(|| VaultError::Import(format!("bad line: {line}")))?;
                add(
                    self,
                    label.trim().trim_start_matches("export "),
                    value.trim().trim_matches(['"', '\'']),
                    vec![],
                    None,
                )?;
            }
        }
        Ok(added)
    }
}

/// The forms a value takes when a page or a browser repeats it: as typed, percent-encoded (an address after a form is submitted
/// with GET), form-encoded (`+` for spaces) and HTML-escaped. Redaction removes all of them.
fn variants(value: &str) -> Vec<String> {
    use std::fmt::Write as _;
    let enc = |space_plus: bool| {
        let mut out = String::new();
        for b in value.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
                b' ' if space_plus => out.push('+'),
                _ => {
                    let _ = write!(out, "%{b:02X}");
                }
            }
        }
        out
    };
    let html = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    let mut v = vec![value.to_owned(), enc(false), enc(true), html];
    v.sort_by_key(|x| std::cmp::Reverse(x.len()));
    v.dedup();
    v
}

/// A label that suggests a secret (so the entry defaults to `sensitive`).
pub fn looks_sensitive(label: &str) -> bool {
    let l = label.to_lowercase();
    ["pass", "pwd", "secret", "token", "card", "cvv", "cvc", "pin", "ssn", "iban", "account", "key"]
        .iter()
        .any(|w| l.contains(w))
}

/// The result of filling placeholders: the text to type (wiped on drop), which labels were used, and whether to ask the user.
pub struct Resolved {
    pub text: Zeroizing<String>,
    pub labels: Vec<String>,
    pub sensitive: bool,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("text", &"<hidden>")
            .field("labels", &self.labels)
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

/// True if `text` contains a `{{private:...}}` placeholder.
pub fn has_placeholder(text: &str) -> bool {
    text.contains("{{private:")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::many_single_char_names)]
    use super::*;

    fn fresh(dir: &Path) -> Vault {
        Vault::create(&dir.join("v.vault"), "correct horse", KdfParams::light()).unwrap()
    }

    #[test]
    fn values_round_trip_and_nothing_readable_is_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("bank.password", "S3cr3t-CANARY-4471", &["bank.example"], true).unwrap();
        v.set("home_address", "12 Canary Lane, Springfield", &["*"], false).unwrap();
        v.save().unwrap();
        let raw = std::fs::read(d.path().join("v.vault")).unwrap();
        let text = String::from_utf8_lossy(&raw);
        for needle in ["S3cr3t", "CANARY", "bank.example", "bank.password", "Canary Lane", "home_address"] {
            assert!(!text.contains(needle), "{needle} is visible in the file");
        }
        let again = Vault::open(&d.path().join("v.vault"), "correct horse").unwrap();
        assert_eq!(&*again.reveal("bank.password", "https://bank.example/login").unwrap(), "S3cr3t-CANARY-4471");
        assert_eq!(again.labels().len(), 2);
    }

    #[test]
    fn a_wrong_passphrase_and_a_tampered_file_are_both_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("a", "value-one", &["*"], false).unwrap();
        v.save().unwrap();
        let p = d.path().join("v.vault");
        assert!(matches!(Vault::open(&p, "wrong"), Err(VaultError::Unlock)));
        let mut f: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        let ct = f["ct"].as_str().unwrap().to_owned();
        let flipped = format!("{}{}", if ct.starts_with('0') { "1" } else { "0" }, &ct[1..]);
        f["ct"] = flipped.into();
        std::fs::write(&p, serde_json::to_vec(&f).unwrap()).unwrap();
        assert!(matches!(Vault::open(&p, "correct horse"), Err(VaultError::Unlock)), "a flipped bit is detected");
        // changing the cost parameters (an attempt to make unlocking cheap or absurd) is detected or refused too
        let mut g: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        g["kdf"]["m_kib"] = 4_000_000_u64.into();
        std::fs::write(&p, serde_json::to_vec(&g).unwrap()).unwrap();
        assert!(matches!(Vault::open(&p, "correct horse"), Err(VaultError::Format)));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        fresh(d.path());
        assert_eq!(std::fs::metadata(d.path().join("v.vault")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn values_only_work_on_their_own_sites() {
        let sites = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let bank = sites(&["bank.example"]);
        assert!(site_allowed("https://bank.example/login", &bank));
        assert!(site_allowed("https://BANK.example:8443/x", &bank));
        for bad in [
            "https://bank.example.evil.test/",
            "https://evilbank.example/",
            "https://bank-example.test/",
            "https://www.bank.example/",
            "http://bank.example/login",
            "https://evil.test/?u=bank.example",
            "https://evil.test/bank.example",
            "file:///bank.example",
            "data:text/html,bank.example",
            "not a url",
            "",
        ] {
            assert!(!site_allowed(bad, &bank), "{bad}");
        }
        assert!(site_allowed("https://www.bank.example/", &sites(&["*.bank.example"])));
        assert!(
            !site_allowed("https://bank.example/", &sites(&["*.bank.example"])),
            "the bare domain is not a subdomain"
        );
        assert!(site_allowed("http://127.0.0.1:5000/form", &sites(&["127.0.0.1"])), "plain http only for loopback");
        assert!(!site_allowed("http://example.com/", &sites(&["*"])), "even `*` needs https off loopback");
    }

    #[test]
    fn a_sensitive_entry_cannot_be_used_everywhere() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        assert!(matches!(v.set("card", "4242424242424242", &["*"], true), Err(VaultError::SensitiveWildcard)));
        assert!(matches!(v.set("name", "Ada", &[], false), Err(VaultError::NoSites)));
        assert!(matches!(v.set("bad label!", "x", &["*"], false), Err(VaultError::BadLabel)));
        assert!(v.set("name", "Ada", &["*"], false).is_ok());
    }

    #[test]
    fn placeholders_resolve_only_on_the_right_site_and_all_or_nothing() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("work_email", "ada@work.example", &["shop.example"], false).unwrap();
        v.set("shop.password", "hunter2-x", &["shop.example"], true).unwrap();
        let ok = v.resolve("{{private:work_email}}", "https://shop.example/signup").unwrap();
        assert_eq!((&**ok.text, ok.sensitive), ("ada@work.example", false));
        let both = v.resolve("u={{private:work_email}}&p={{private:shop.password}}", "https://shop.example/x").unwrap();
        assert_eq!(&**both.text, "u=ada@work.example&p=hunter2-x");
        assert!(both.sensitive);
        assert!(matches!(v.resolve("{{private:work_email}}", "https://evil.test/"), Err(VaultError::WrongSite { .. })));
        assert!(matches!(v.resolve("{{private:nope}}", "https://shop.example/"), Err(VaultError::UnknownLabel(_))));
        assert!(
            v.resolve("{{private:work_email}} {{private:nope}}", "https://shop.example/").is_err(),
            "nothing is typed if any part fails"
        );
        assert_eq!(&**v.resolve("plain text", "https://shop.example/").unwrap().text, "plain text");
        assert_eq!(
            &**v.resolve("broken {{private:work_email", "https://shop.example/").unwrap().text,
            "broken {{private:work_email"
        );
        assert_eq!(v.labels_for("https://shop.example/").len(), 2);
        assert!(v.labels_for("https://other.example/").is_empty());
    }

    #[test]
    fn redaction_removes_saved_values_from_text() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("iban", "GB82WEST12345698765432", &["bank.example"], true).unwrap();
        v.set("short", "ab", &["*"], false).unwrap();
        let t = v.redact("Account GB82WEST12345698765432 saved; ab stays");
        assert_eq!(
            t, "Account [private:iban] saved; ab stays",
            "values shorter than 4 are left alone to avoid mangling text"
        );
    }

    #[test]
    fn debug_output_never_shows_values() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("x", "VALUE-CANARY-1", &["*"], false).unwrap();
        let r = v.resolve("{{private:x}}", "https://a.example/").unwrap();
        assert!(!format!("{v:?}{r:?}{:?}", v.entries).contains("CANARY"));
    }

    #[test]
    fn json_env_and_csv_imports() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        assert_eq!(v.import(r#"{"full_name":"Ada Lovelace","bank.password":{"value":"pw-1","sites":["bank.example"],"sensitive":true}}"#, &["*"]).unwrap(), 2);
        assert_eq!(
            v.import(
                "# comment\nPHONE=+44 20 7946 0000\nexport CARD_NUMBER=\"4242 4242 4242 4242\"\n",
                &["shop.example"]
            )
            .unwrap(),
            2
        );
        assert_eq!(v.import("city,London,*\nhome_pin,1234,bank.example", &["*"]).unwrap(), 2);
        let l = v.labels();
        let get = |n: &str| l.iter().find(|x| x.label == n).unwrap().clone();
        assert!(get("bank.password").sensitive && get("CARD_NUMBER").sensitive && get("home_pin").sensitive);
        assert!(!get("full_name").sensitive && !get("PHONE").sensitive && !get("city").sensitive);
        assert_eq!(get("CARD_NUMBER").sites, ["shop.example"], "a card never defaults to every site");
        assert!(
            v.import(r#"{"card":"4242"}"#, &["*"]).is_err(),
            "an import cannot put a sensitive value on the wildcard site"
        );
        assert!(v.import("not valid", &["*"]).is_err());
    }

    #[test]
    fn a_value_repeated_in_an_address_or_as_html_is_redacted_too() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("full_name", "Ada Canary & Co <x>", &["*"], false).unwrap();
        v.set("card", "4242 4242 4242 4242", &["shop.example"], true).unwrap();
        let used: std::collections::HashSet<String> = ["full_name".to_owned()].into();
        let text = "https://shop.example/done?name=Ada%20Canary%20%26%20Co%20%3Cx%3E&n2=Ada+Canary+%26+Co+%3Cx%3E&card=4242+4242+4242+4242&c2=4242%204242%204242%204242 and <b>Ada Canary &amp; Co &lt;x&gt;</b>";
        let out = v.redact_scoped(text, &used);
        for leaked in ["Canary", "4242", "%20Co"] {
            assert!(!out.contains(leaked), "{leaked} survived: {out}");
        }
        assert!(out.contains("[private:full_name]") && out.contains("[private:card]"));
    }
}
