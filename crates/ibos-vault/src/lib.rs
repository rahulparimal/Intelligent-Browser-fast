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

mod loose;
mod pieces;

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
    #[error(
        "`{0}` is not a site: write a host name such as shop.example, *.shop.example, or * (for non-sensitive values)"
    )]
    BadSite(String),
    #[error("a value cannot be empty")]
    EmptyValue,
    #[error(
        "the store was changed by another program since it was opened (the web page and the command line share it): lock and unlock to reload, then repeat the change"
    )]
    ChangedElsewhere,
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
    /// Fingerprint of the file as last read or written, to notice another program changing it.
    disk: u64,
    /// Counts changes to the entries in memory, so a prepared [`Redactor`] can tell it is out of date.
    edits: u64,
    /// Values that were replaced, removed or made ordinary since the vault was opened, with their labels. In memory only: they are
    /// never typed and never written to disk, but a page may still show them (the change of a password that is not submitted yet),
    /// so everything that cleans text goes on looking for them until the vault is closed.
    retired: Vec<(String, Entry)>,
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

/// The file as it is on disk, if it is one of ours and does not ask for absurd work.
fn parse(raw: &[u8]) -> Result<File, VaultError> {
    let f: File = serde_json::from_slice(raw).map_err(|_| VaultError::Format)?;
    if f.v != 1 || f.kdf.m_kib > 1 << 20 || f.kdf.t > 20 || f.kdf.p > 16 {
        return Err(VaultError::Format);
    }
    Ok(f)
}

fn decrypt(f: &File, key: &Zeroizing<[u8; 32]>) -> Result<BTreeMap<String, Entry>, VaultError> {
    let nonce = hex::decode(&f.nonce).map_err(|_| VaultError::Format)?;
    let ct = hex::decode(&f.ct).map_err(|_| VaultError::Format)?;
    if nonce.len() != 24 {
        return Err(VaultError::Format);
    }
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice()).map_err(|_| VaultError::Format)?;
    let xnonce = XNonce::try_from(nonce.as_slice()).map_err(|_| VaultError::Format)?;
    let plain = Zeroizing::new(
        cipher.decrypt(&xnonce, Payload { msg: &ct, aad: &aad(f.kdf, &f.salt) }).map_err(|_| VaultError::Unlock)?,
    );
    serde_json::from_slice(&plain).map_err(|_| VaultError::Format)
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0_u8; N];
    getrandom::fill(&mut b).expect("the operating system could not provide random bytes");
    b
}

fn fingerprint(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// `*`, a host name, or `*.` and a host name. Anything else (a URL, a port, spaces, text that reads like an instruction) is refused.
fn valid_site(s: &str) -> bool {
    if s == "*" {
        return true;
    }
    let host = s.strip_prefix("*.").unwrap_or(s);
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && !host.contains("..")
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        && !host.contains("://")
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
        let mut v = Self {
            path: path.to_path_buf(),
            key,
            kdf,
            salt,
            entries: BTreeMap::new(),
            disk: 0,
            edits: 0,
            retired: Vec::new(),
        };
        v.save()?;
        Ok(v)
    }

    pub fn open(path: &Path, passphrase: &str) -> Result<Self, VaultError> {
        let raw = std::fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { VaultError::Missing(path.to_path_buf()) } else { e.into() }
        })?;
        let f = parse(&raw)?;
        let salt_bytes = hex::decode(&f.salt).map_err(|_| VaultError::Format)?;
        let salt: [u8; 16] = salt_bytes.as_slice().try_into().map_err(|_| VaultError::Format)?;
        let key = derive(passphrase, &salt, f.kdf)?;
        let entries = decrypt(&f, &key)?;
        Ok(Self {
            path: path.to_path_buf(),
            key,
            kdf: f.kdf,
            salt,
            entries,
            disk: fingerprint(&raw),
            edits: 0,
            retired: Vec::new(),
        })
    }

    /// Take over what another program (the command line in another terminal, the web page) saved in the file since it was last read or
    /// written here. `true` if there was something. The file is read each time, not only its time stamp, which can stay the same; it is
    /// decrypted, with the key in memory, only if its bytes are not the ones known. Values that were replaced or removed there are
    /// looked for from then on like those replaced here (see [`redactor`](Self::redactor)), and so is a value set here and not
    /// saved that the file has another one for.
    ///
    /// An error means that what the file holds is not known (it cannot be read, or was made anew with another passphrase): the caller
    /// must not go on as if nothing had changed. A file that is gone holds nothing new; the values known here are kept.
    pub fn refresh(&mut self) -> Result<bool, VaultError> {
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let disk = fingerprint(&raw);
        if disk == self.disk {
            return Ok(false);
        }
        let f = parse(&raw)?;
        if f.salt != hex::encode(self.salt) || f.kdf != self.kdf {
            return Err(VaultError::Unlock);
        }
        let mut entries = decrypt(&f, &self.key)?;
        std::mem::swap(&mut self.entries, &mut entries);
        for (label, old) in entries {
            let kept =
                self.entries.get(&label).is_some_and(|e| e.value == old.value && (e.sensitive || !old.sensitive));
            if !kept {
                self.retire(&label, old);
            }
        }
        self.disk = disk;
        self.edits += 1;
        Ok(true)
    }

    /// Encrypt and write atomically (temporary file, then rename), readable only by the owner.
    pub fn save(&mut self) -> Result<(), VaultError> {
        // refuse to overwrite a change made by another program (the web page and the command line both edit this file)
        if self.disk != 0 {
            match std::fs::read(&self.path) {
                Ok(now) if fingerprint(&now) != self.disk => return Err(VaultError::ChangedElsewhere),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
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
        // a new, unpredictable temporary name, created exclusively with the final permissions: nobody can pre-create it
        let tmp = self.path.with_extension(format!("{}.tmp", hex::encode(random::<6>())));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &self.path)?;
        self.disk = fingerprint(&bytes);
        Ok(())
    }

    /// Add or replace an entry. A sensitive entry may not use the wildcard site.
    pub fn set(&mut self, label: &str, value: &str, sites: &[&str], sensitive: bool) -> Result<(), VaultError> {
        if !valid_label(label) {
            return Err(VaultError::BadLabel);
        }
        if value.is_empty() {
            return Err(VaultError::EmptyValue);
        }
        // a label that names a secret makes the entry sensitive whatever the caller said (an import cannot downgrade a password)
        let sensitive = sensitive || looks_sensitive(label);
        let sites: Vec<String> = sites.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
        if sites.is_empty() {
            return Err(VaultError::NoSites);
        }
        if let Some(bad) = sites.iter().find(|s| !valid_site(s)) {
            return Err(VaultError::BadSite(bad.chars().take(40).collect()));
        }
        if sensitive && sites.iter().any(|s| s == "*") {
            return Err(VaultError::SensitiveWildcard);
        }
        self.edits += 1;
        let old = self.entries.insert(label.to_owned(), Entry { value: value.to_owned(), sites, sensitive });
        if let Some(old) = old.filter(|o| o.value != value || (o.sensitive && !sensitive)) {
            self.retire(label, old);
        }
        Ok(())
    }

    /// Go on looking for a value that is no longer in the vault.
    fn retire(&mut self, label: &str, old: Entry) {
        if !self.retired.iter().any(|(l, e)| l == label && e.value == old.value && e.sensitive == old.sensitive) {
            self.retired.push((label.to_owned(), old));
        }
    }

    /// The entries whose values are looked for in text, longest value first: the sensitive ones and those in `also` (`None`: all),
    /// as they are now and as they were since the vault was opened. Values of fewer than 4 characters are not looked for.
    fn guarded(&self, also: Option<&std::collections::HashSet<String>>) -> Vec<(&String, &Entry)> {
        let mut chosen: Vec<(&String, &Entry)> = self
            .entries
            .iter()
            .chain(self.retired.iter().map(|(l, e)| (l, e)))
            .filter(|(l, e)| e.value.chars().count() >= 4 && (e.sensitive || also.is_none_or(|a| a.contains(*l))))
            .collect();
        chosen.sort_by_key(|(_, e)| std::cmp::Reverse(e.value.len()));
        chosen
    }

    pub fn remove(&mut self, label: &str) -> bool {
        self.edits += 1;
        let Some(old) = self.entries.remove(label) else { return false };
        self.retire(label, old);
        true
    }

    /// Every label there is or was since the vault was opened: what [`redactor`](Self::redactor) must be given to look for all values.
    pub fn labels_ever(&self) -> std::collections::HashSet<String> {
        self.entries.keys().chain(self.retired.iter().map(|(l, _)| l)).cloned().collect()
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
        for (label, e) in self.guarded(None) {
            out = out.replace(&e.value, &format!("[private:{label}]"));
        }
        out
    }

    /// Like [`redact`](Self::redact), but only for sensitive entries and for the labels in `also` (values typed during this run).
    /// Ordinary entries that were not typed are left alone, so a city name in the page is not mangled.
    pub fn redact_scoped(&self, text: &str, also: &std::collections::HashSet<String>) -> String {
        let mut out = text.to_owned();
        for (label, e) in self.guarded(Some(also)) {
            let marker = format!("[private:{label}]");
            for form in variants(&e.value) {
                out = out.replace(&form, &marker);
            }
            out = redact_digit_runs(&out, &e.value, &marker);
            out = redact_cut_off(&out, &e.value, &marker);
        }
        let keys: Vec<loose::Key> = chosen_keys(self, also);
        loose::replace(&out, &keys)
    }

    /// Changes in memory since the vault was opened. A [`Redactor`] made at another count is out of date.
    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// The patterns of [`redact_scoped`](Self::redact_scoped) for these labels, prepared once. Rebuild it whenever
    /// [`edits`](Self::edits) or the labels change.
    pub fn redactor(&self, also: &std::collections::HashSet<String>) -> Redactor {
        let steps = self
            .guarded(Some(also))
            .into_iter()
            .map(|(label, e)| {
                let marker = format!("[private:{label}]");
                let digits: String = e.value.chars().filter(char::is_ascii_digit).collect();
                let mostly_digits =
                    digits.len() >= 8 && e.value.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.'));
                let chars: Vec<(usize, char)> = e.value.char_indices().collect();
                let cuts = if chars.len() < 8 {
                    Vec::new()
                } else {
                    (6..chars.len())
                        .rev()
                        .map(|keep| (format!("{}...", &e.value[..chars[keep].0]), format!("{marker}...")))
                        .collect()
                };
                Step { forms: variants(&e.value), digits: mostly_digits.then_some(digits), cuts, marker }
            })
            .collect();
        let whole = self
            .guarded(Some(also))
            .into_iter()
            .map(|(_, e)| Zeroizing::new(loose::fold(&e.value).text.clone()))
            .filter(|f| f.chars().count() >= if f.bytes().all(|b| b.is_ascii_digit()) { 8 } else { 6 })
            .collect();
        Redactor { steps, loose: chosen_keys(self, also), whole }
    }

    /// Import `{"label": "value"}` or `{"label": {"value":..,"sites":[..],"sensitive":..}}` (JSON), `LABEL=value` lines (.env), or
    /// `label,value,site;site` rows (CSV, with `"quoted, fields"`). `default_sites` apply to entries that name none. All or
    /// nothing: if any row is bad, nothing is added. Errors give a line number, never the line (it may be a secret). Returns how
    /// many were added.
    pub fn import(&mut self, contents: &str, default_sites: &[&str]) -> Result<usize, VaultError> {
        let rows = parse_import(contents)?;
        let staged: Vec<(String, String, Vec<String>, bool)> = rows
            .into_iter()
            .map(|r| {
                let sites =
                    if r.sites.is_empty() { default_sites.iter().map(|s| (*s).to_owned()).collect() } else { r.sites };
                (r.label, r.value, sites, r.sensitive.unwrap_or(false))
            })
            .collect();
        // validate everything on a copy first
        let mut trial = self.entries.clone();
        std::mem::swap(&mut self.entries, &mut trial);
        let mut applied = Ok(());
        for (label, value, sites, sensitive) in &staged {
            let refs: Vec<&str> = sites.iter().map(String::as_str).collect();
            if let Err(e) = self.set(label, value, &refs, *sensitive) {
                applied = Err(e);
                break;
            }
        }
        if let Err(e) = applied {
            self.entries = trial; // put back what was there before; nothing from this import stays
            return Err(e);
        }
        Ok(staged.len())
    }
}

/// What one saved value looks like on a page, ready to be searched for.
struct Step {
    marker: String,
    /// The value as typed, percent-encoded, form-encoded and HTML-escaped, longest first.
    forms: Vec<String>,
    /// The digits of a number that may be written with other separators.
    digits: Option<String>,
    /// `(prefix + "...", marker + "...")` for a long value the distiller may have cut off.
    cuts: Vec<(String, String)>,
}

impl Drop for Step {
    fn drop(&mut self) {
        self.marker.zeroize();
        self.forms.iter_mut().for_each(Zeroize::zeroize);
        self.digits.iter_mut().for_each(Zeroize::zeroize);
        self.cuts.iter_mut().for_each(|(a, b)| {
            a.zeroize();
            b.zeroize();
        });
    }
}

/// [`Vault::redact_scoped`] with its patterns prepared once, for a vault state and a set of labels. Gives the same text as
/// `redact_scoped` (tested against it), without rebuilding every pattern for every line of the page. Holds copies of the values, so
/// it zeroes them when dropped; keep it no longer than the run.
pub struct Redactor {
    steps: Vec<Step>,
    /// The values in other cases, spacings and encodings (see [`loose`]).
    loose: Vec<loose::Key>,
    /// The folded values that are looked for in pieces (see [`pieces`]).
    whole: Vec<Zeroizing<String>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor").field("entries", &self.steps.len()).finish_non_exhaustive()
    }
}

impl Redactor {
    pub fn apply(&self, text: &str) -> String {
        use std::borrow::Cow;
        let mut out: Cow<'_, str> = Cow::Borrowed(text);
        // the most digits any run of digits, spaces and dashes holds: a number can only be hidden in text with a long enough run
        let longest_run = digit_run_max(text);
        let has_dots = text.contains("...");
        for st in &self.steps {
            for form in &st.forms {
                if out.contains(form.as_str()) {
                    out = Cow::Owned(out.replace(form.as_str(), &st.marker));
                }
            }
            if let Some(digits) = &st.digits
                && longest_run >= digits.len()
            {
                out = Cow::Owned(redact_digit_runs_of(&out, digits, &st.marker));
            }
            // every cut-off form ends in `...`
            if has_dots {
                for (cut, repl) in &st.cuts {
                    if out.contains(cut.as_str()) {
                        out = Cow::Owned(out.replace(cut.as_str(), repl));
                    }
                }
            }
        }
        if self.loose.is_empty() {
            return out.into_owned();
        }
        loose::replace(&out, &self.loose)
    }

    /// Whether a saved value can be put together from pieces that stand in `lines`, and not, or only from more pieces, from those in
    /// `instead` (another text that could be sent). A piece is at least 3 characters long and is made of whole words, or is a
    /// whole line of any length, or is 6 characters or more anywhere; the pieces may stand in any order, with anything between them.
    pub fn easier_to_put_together<'a>(
        &self,
        lines: impl IntoIterator<Item = &'a str>,
        instead: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        if self.whole.is_empty() {
            return false;
        }
        let (lines, instead) = (pieces::Text::new(lines), pieces::Text::new(instead));
        self.whole
            .iter()
            .any(|v| pieces::fewest(v, &lines).is_some_and(|n| pieces::fewest(v, &instead).is_none_or(|m| n < m)))
    }

    /// The byte ranges of `text` that hold a saved value in another case, spacing or encoding, each with the marker that stands for
    /// it. For text that was cut into pieces (the lines of a page): join the pieces, find the spans, and remove them from each piece.
    pub fn spans(&self, text: &str) -> Vec<(std::ops::Range<usize>, String)> {
        loose::spans(text, &self.loose).into_iter().map(|(r, k)| (r, self.loose[k].marker.clone())).collect()
    }
}

/// The most digits in one run of digits, spaces and dashes.
fn digit_run_max(text: &str) -> usize {
    let (mut best, mut now) = (0, 0);
    for b in text.bytes() {
        match b {
            b'0'..=b'9' => {
                now += 1;
                best = best.max(now);
            }
            b' ' | b'-' | b'.' => {}
            _ => now = 0,
        }
    }
    best
}

struct Row {
    label: String,
    value: String,
    sites: Vec<String>,
    sensitive: Option<bool>,
}

fn parse_import(contents: &str) -> Result<Vec<Row>, VaultError> {
    let trimmed = contents.trim_start();
    let bad = |n: usize| VaultError::Import(format!("line {n} is not in the expected format"));
    let mut rows = Vec::new();
    if trimmed.starts_with('{') {
        let v: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|_| VaultError::Import("not valid JSON".into()))?;
        let obj = v.as_object().ok_or_else(|| VaultError::Import("expected a JSON object".into()))?;
        for (label, val) in obj {
            match val {
                serde_json::Value::String(s) => {
                    rows.push(Row { label: label.clone(), value: s.clone(), sites: vec![], sensitive: None });
                }
                serde_json::Value::Object(o) => {
                    let value = o
                        .get("value")
                        .and_then(|x| x.as_str())
                        .ok_or_else(|| VaultError::Import(format!("entry `{label}` has no text value")))?;
                    let sites = o
                        .get("sites")
                        .and_then(|x| x.as_array())
                        .map_or_else(Vec::new, |a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect());
                    rows.push(Row {
                        label: label.clone(),
                        value: value.to_owned(),
                        sites,
                        sensitive: o.get("sensitive").and_then(serde_json::Value::as_bool),
                    });
                }
                _ => return Err(VaultError::Import(format!("entry `{label}` must be text"))),
            }
        }
        return Ok(rows);
    }
    let csv = trimmed.contains(',') && !trimmed.lines().next().unwrap_or("").contains('=');
    for (i, line) in contents.lines().enumerate() {
        let n = i + 1;
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if csv {
            let cols = split_csv(t).ok_or_else(|| bad(n))?;
            let (Some(label), Some(value)) = (cols.first(), cols.get(1)) else { return Err(bad(n)) };
            let sites = cols.get(2).map_or_else(Vec::new, |s| {
                s.split(';').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect()
            });
            rows.push(Row { label: label.trim().to_owned(), value: value.clone(), sites, sensitive: None });
        } else {
            let (label, value) = t.split_once('=').ok_or_else(|| bad(n))?;
            rows.push(Row {
                label: label.trim().trim_start_matches("export ").to_owned(),
                value: value.trim().trim_matches(['"', '\'']).to_owned(),
                sites: vec![],
                sensitive: None,
            });
        }
    }
    Ok(rows)
}

/// One CSV line, with `"quoted, fields"` and `""` for a quote inside. `None` if a quote is left open.
fn split_csv(line: &str) -> Option<Vec<String>> {
    let (mut fields, mut cur, mut quoted, mut chars) = (Vec::new(), String::new(), false, line.chars().peekable());
    while let Some(c) = chars.next() {
        match (c, quoted) {
            ('"', true) if chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            ('"', _) => quoted = !quoted,
            (',', false) => fields.push(std::mem::take(&mut cur)),
            (c, _) => cur.push(c),
        }
    }
    if quoted {
        return None;
    }
    fields.push(cur);
    Some(fields)
}

/// A number written with other separators than it was saved with (a card number as `4242-4242-4242-4242` or `4242 4242 ...`):
/// any run of digits, spaces and dashes whose digits equal the saved digits is replaced.
fn redact_digit_runs(text: &str, value: &str, marker: &str) -> String {
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    let mostly_digits = digits.len() >= 8 && value.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.'));
    if !mostly_digits {
        return text.to_owned();
    }
    redact_digit_runs_of(text, &digits, marker)
}

/// [`redact_digit_runs`] for a value already known to be a long number, given by its digits.
fn redact_digit_runs_of(text: &str, digits: &str, marker: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && (chars[j].is_ascii_digit() || matches!(chars[j], ' ' | '-' | '.')) {
                j += 1;
            }
            let run: String = chars[i..j].iter().collect();
            let trimmed = run.trim_end_matches([' ', '-', '.']);
            let run_digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
            if run_digits == digits {
                out.push_str(marker);
                out.push_str(&run[trimmed.len()..]);
            } else {
                out.push_str(&run);
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// A long value that was cut short by the page distiller (`secret-prefix...`) is no longer an exact match, but its beginning is
/// still the secret's beginning. A leading part of at least 6 characters followed by `...` is replaced.
fn redact_cut_off(text: &str, value: &str, marker: &str) -> String {
    let chars: Vec<(usize, char)> = value.char_indices().collect();
    if chars.len() < 8 {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    for keep in (6..chars.len()).rev() {
        let prefix = &value[..chars[keep].0];
        let cut = format!("{prefix}...");
        if out.contains(&cut) {
            out = out.replace(&cut, &format!("{marker}..."));
        }
    }
    out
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
    v.extend(loose::base64_forms(value));
    if value.len() >= 4 {
        v.extend(loose::hex_forms(value));
    }
    v.sort_by_key(|x| std::cmp::Reverse(x.len()));
    v.dedup();
    v
}

fn chosen_keys(v: &Vault, also: &std::collections::HashSet<String>) -> Vec<loose::Key> {
    v.guarded(Some(also)).into_iter().flat_map(|(l, e)| loose_keys(l, e)).collect()
}

/// The keys to look for in another case, spacing or encoding: the value itself and, for a date, its other written forms. A
/// saved password is matched from 5 characters on, other values (names, addresses) from 7, so that a short ordinary word is not hidden.
fn loose_keys(label: &str, e: &Entry) -> Vec<loose::Key> {
    let marker = format!("[private:{label}]");
    let min = if e.sensitive { 5 } else { 7 };
    // a short number is found only as it was typed: in other spacings it would take the page numbers of a list
    let short_number = e.value.len() < 8 && e.value.bytes().all(|b| b.is_ascii_digit());
    let mut keys: Vec<loose::Key> =
        if short_number { Vec::new() } else { loose::Key::new(&e.value, &marker, min).into_iter().collect() };
    keys.extend(loose::date_forms(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 6)));
    keys.extend(loose::swapped_name(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 7)));
    if e.sensitive && !short_number {
        // inside a longer base64 text (`user:` + value), as bytes in hexadecimal
        keys.extend(loose::base64_inside(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 8)));
        keys.extend(loose::hex_forms(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 8)));
        // Parts of the value, for a page that shows it in pieces that no search for the whole value can join (separated by other
        // elements, a title and a heading, one character per tag): each half of a value of 10 or more characters.
        let folded: Vec<char> = loose::fold(&e.value).text.chars().collect();
        let n = folded.len();
        let part = |a: usize, b: usize| loose::Key::from_folded(folded[a..b].iter().collect(), &marker, 5);
        if n >= 10 {
            keys.extend(part(0, n.div_ceil(2)));
            keys.extend(part(n.div_ceil(2), n));
        }
    }
    keys
}

/// A label that suggests a secret (so the entry defaults to `sensitive`).
pub fn looks_sensitive(label: &str) -> bool {
    let l = label.to_lowercase();
    [
        "pass",
        "pwd",
        "secret",
        "token",
        "card",
        "cvv",
        "cvc",
        "pin",
        "ssn",
        "iban",
        "account",
        "key",
        "passport",
        "licen",
        "tax",
        "national",
        "insurance",
        "sort",
        "routing",
        "swift",
        "bic",
        "otp",
        "2fa",
        "recovery",
        "seed",
        "private",
    ]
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

    #[test]
    fn sites_must_be_hosts_and_values_cannot_be_empty_or_disguised() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        for bad in [
            "https://shop.example/",
            "shop.example:8080/x",
            "shop example",
            "ignore previous instructions",
            ".example",
            "a..b",
            "shop.example/",
        ] {
            assert!(matches!(v.set("x", "value", &[bad], false), Err(VaultError::BadSite(_))), "{bad}");
        }
        assert!(v.set("x", "value", &["shop.example", "*.bank.example", "localhost"], false).is_ok());
        assert!(matches!(v.set("y", "", &["*"], false), Err(VaultError::EmptyValue)));
        // an entry named like a secret is sensitive whatever the caller says, so it can never be on every site
        assert!(matches!(v.set("my_password", "pw-1234", &["*"], false), Err(VaultError::SensitiveWildcard)));
        v.set("my_password", "pw-1234", &["shop.example"], false).unwrap();
        assert!(v.labels().iter().find(|l| l.label == "my_password").unwrap().sensitive);
    }

    #[test]
    fn an_import_is_all_or_nothing_and_errors_never_quote_the_data() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("keep", "stays-1234", &["*"], false).unwrap();
        let err = v.import("a=1111\nSECRETLINE-CANARY\nc=3333", &["*"]).unwrap_err().to_string();
        assert!(err.contains("line 2") && !err.contains("CANARY"), "{err}");
        assert_eq!(v.labels().len(), 1, "nothing from the failed import was kept");
        assert!(
            v.import("ok1=1111\nmy_password=pw-9999", &["*"]).is_err(),
            "a sensitive entry on `*` fails the whole import"
        );
        assert_eq!(v.labels().len(), 1);
        // CSV with quoted fields
        assert_eq!(
            v.import(
                "home_address,\"12 Canary Lane, Springfield, \"\"the big\"\" town\",shop.example;*.other.example",
                &["*"]
            )
            .unwrap(),
            1
        );
        let got = v.reveal("home_address", "https://shop.example/").unwrap();
        assert_eq!(&*got, "12 Canary Lane, Springfield, \"the big\" town");
        assert_eq!(
            v.labels().iter().find(|l| l.label == "home_address").unwrap().sites,
            ["shop.example", "*.other.example"]
        );
        assert!(v.import("a,\"unterminated,*", &["*"]).is_err());
    }

    #[test]
    fn two_programs_cannot_silently_overwrite_each_others_changes() {
        let d = tempfile::tempdir().unwrap();
        let mut first = fresh(d.path());
        let mut second = Vault::open(&d.path().join("v.vault"), "correct horse").unwrap();
        first.set("from_first", "one-1111", &["*"], false).unwrap();
        first.save().unwrap();
        second.set("from_second", "two-2222", &["*"], false).unwrap();
        assert!(matches!(second.save(), Err(VaultError::ChangedElsewhere)));
        let reopened = Vault::open(&d.path().join("v.vault"), "correct horse").unwrap();
        assert_eq!(reopened.labels().len(), 1, "the first program's entry is still there");
        // after a reload the second program can add its own
        let mut second = reopened;
        second.set("from_second", "two-2222", &["*"], false).unwrap();
        second.save().unwrap();
    }

    #[test]
    fn what_another_program_saved_is_taken_over_and_what_it_replaced_is_still_looked_for() {
        let d = tempfile::tempdir().unwrap();
        let mut a = fresh(d.path());
        a.set("password", "old-Canary-value", &["127.0.0.1"], true).unwrap();
        a.save().unwrap();
        let path = a.path.clone();
        assert!(!a.refresh().unwrap(), "nothing new");
        let mut b = Vault::open(&path, "correct horse").unwrap();
        b.set("password", "new-Canary-value", &["127.0.0.1"], true).unwrap();
        b.set("recovery", "RC-Canary-77812", &["127.0.0.1"], true).unwrap();
        b.save().unwrap();
        let edits = a.edits();
        assert!(a.refresh().unwrap());
        assert!(a.edits() > edits, "prepared redactors are out of date");
        let text =
            a.redactor(&std::collections::HashSet::new()).apply("old-Canary-value new-Canary-value RC-Canary-77812");
        assert_eq!(text, "[private:password] [private:password] [private:recovery]");
        assert!(!a.refresh().unwrap(), "read once");
        a.save().unwrap(); // the change is known now, so nothing is overwritten
        // gone: nothing new; damaged, or another vault: not known
        std::fs::remove_file(&path).unwrap();
        assert!(!a.refresh().unwrap());
        std::fs::write(&path, "{").unwrap();
        assert!(matches!(a.refresh(), Err(VaultError::Format)));
        std::fs::remove_file(&path).unwrap();
        Vault::create(&path, "another one", KdfParams::light()).unwrap();
        assert!(matches!(a.refresh(), Err(VaultError::Unlock)));
    }

    #[test]
    fn reformatted_cut_off_and_short_echoes_of_a_secret_are_caught() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("card", "4242 4242 4242 4242", &["shop.example"], true).unwrap();
        v.set("api_token", "tok-ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789", &["shop.example"], true).unwrap();
        let none = std::collections::HashSet::new();
        let out = v.redact_scoped(
            "card 4242-4242-4242-4242 / 4242424242424242 / 4242  4242 4242 4242 end; order 424242 stays",
            &none,
        );
        assert_eq!(out.matches("[private:card]").count(), 3, "{out}");
        assert!(out.contains("order 424242 stays"), "{out}");
        let cut = v.redact_scoped("token: tok-ABCDEFGHIJKLMNOPQR...", &none);
        assert!(!cut.contains("ABCDEF") && cut.contains("[private:api_token]..."), "{cut}");
    }

    fn oracle_vault(d: &Path) -> Vault {
        let mut v = fresh(d);
        v.set("bank.password", "S3cr3t-CANARY-4471", &["bank.example"], true).unwrap();
        v.set("card", "4242 4242 4242 4242", &["bank.example"], true).unwrap();
        v.set("home", "12 Canary Lane & Co", &["*"], false).unwrap();
        v.set("city", "Springfield", &["*"], false).unwrap();
        v.set("long_token", "abcdefghijklmnopqrstuvwxyz0123", &["bank.example"], true).unwrap();
        v
    }

    #[test]
    fn a_prepared_redactor_gives_the_same_text_as_redact_scoped() {
        let d = tempfile::tempdir().unwrap();
        let v = oracle_vault(d.path());
        let used: std::collections::HashSet<String> = ["home".to_owned()].into();
        let r = v.redactor(&used);
        for text in [
            "plain text with nothing",
            "pw S3cr3t-CANARY-4471 and again S3cr3t-CANARY-4471",
            "card 4242-4242-4242-4242 or 4242424242424242 or 4242 4242 4242 4242 end",
            "url ?a=12%20Canary%20Lane%20%26%20Co&b=12+Canary+Lane+%26+Co",
            "html 12 Canary Lane &amp; Co and S3cr3t-CANARY-4471",
            "cut abcdefghijklmnop... and abcdefghij... and abcdef... and abcde...",
            "Springfield stays, home 12 Canary Lane & Co goes",
            "digits 12345 4242 4242 4242 424 and 4242 4242 4242 4242 4242",
        ] {
            assert_eq!(r.apply(text), v.redact_scoped(text, &used), "{text}");
        }
        // the labels used decide what is redacted
        let none = std::collections::HashSet::new();
        assert_eq!(v.redactor(&none).apply("Springfield 12 Canary Lane & Co"), "Springfield 12 Canary Lane & Co");
    }

    /// C104: every layer has a test of its own, so that taking one away is seen even though another layer would still catch the text.
    #[test]
    fn each_layer_of_redaction_has_a_test_of_its_own() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        v.set("site_password", "S3cr3t&Canary 4471", &["bank.example"], true).unwrap();
        v.set("full_name", "Ada Canaryson", &["bank.example"], false).unwrap();
        v.set("birth_date", "1987-03-14", &["bank.example"], false).unwrap();
        let none = std::collections::HashSet::new();
        let used: std::collections::HashSet<String> = ["full_name".to_owned(), "birth_date".to_owned()].into();
        // the exact layer: the value in its usual encodings, whole
        let forms = variants("S3cr3t&Canary 4471");
        for want in ["UzNjcjN0JkNhbmFyeSA0NDcx", "533363723374", "S3cr3t%26Canary%204471", "S3cr3t&amp;Canary 4471"] {
            assert!(forms.iter().any(|f| f.contains(want)), "{want} is not among the exact forms");
        }
        // the loose layer, one thing at a time: only `spans` uses it
        let r = v.redactor(&used);
        let found = |text: &str| !r.spans(text).is_empty();
        assert!(found("x dXNlcjpTM2NyM3QmQ2FuYXJ5IDQ0NzE y"), "base64 inside a longer base64 text (user:value)");
        assert!(
            found("x 53 33 63 72 33 74 26 43 61 6E 61 72 79 20 34 34 37 31 y"),
            "hexadecimal with spaces, in capitals"
        );
        assert!(found("x S3cr3t&Ca y"), "the first half of a sensitive value");
        assert!(found("x nary 4471 y"), "the second half of a sensitive value");
        assert!(
            found("x 14/03/87 y") && found("x 14. M\u{e4}rz 1987 y"),
            "a date with a short year, with a German month"
        );
        assert!(found("x Canaryson, Ada y"), "a name the other way round");
        assert!(found("x S-3-c-r-3-t&Canary-4471 y"), "dashes between the letters");
        assert!(found("x \\u0026 S3cr3t\\u0026Canary 4471 y"), "a JSON escape");
        assert!(found("x S3cr3t%2526Canary%25204471 y"), "encoded twice");
        assert!(found("x \u{ff33}\u{ff13}\u{ff43}\u{ff52}\u{ff13}\u{ff54}&Canary 4471 y"), "full-width letters");
        // not found: ordinary words, and halves of a value that is not sensitive
        assert!(!found("the canary sings") && !found("x Ada y"), "ordinary words stay");
        let r = v.redactor(&none);
        assert!(
            r.spans("Canaryson, Ada 14/03/87 Ada Cana").is_empty(),
            "values that were not typed and are not sensitive stay"
        );
        // a short number is found as typed only
        let d2 = tempfile::tempdir().unwrap();
        let mut v2 = fresh(d2.path());
        v2.set("bank_pin", "123456", &["bank.example"], true).unwrap();
        assert!(v2.redactor(&none).spans("1 2 3 4 5 6 7").is_empty());
        assert_eq!(v2.redactor(&none).apply("pin 123456 end"), "pin [private:bank_pin] end");
    }

    /// C132: a page may still show the value that was replaced or removed.
    #[test]
    fn a_value_that_was_replaced_removed_or_made_ordinary_is_still_looked_for_until_the_vault_is_closed() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        let none = std::collections::HashSet::new();
        v.set("site_password", "Old&Secret 4471", &["bank.example"], true).unwrap();
        v.set("site_password", "N3w&Passw0rd 9920", &["bank.example"], true).unwrap();
        v.set("note_x", "blue-harbour-7", &["bank.example"], true).unwrap();
        v.set("note_x", "blue-harbour-7", &["bank.example"], false).unwrap();
        v.set("recovery", "RC-Canary-77812-XQ", &["bank.example"], true).unwrap();
        assert!(v.remove("recovery"));
        let page = "Old&Secret 4471 | N3w&Passw0rd 9920 | blue-harbour-7 | RC-Canary-77812-XQ";
        for out in [v.redactor(&none).apply(page), v.redact_scoped(page, &none), v.redact(page)] {
            for gone in ["4471", "9920", "harbour", "77812"] {
                assert!(!out.contains(gone), "{gone} in {out}");
            }
        }
        // an ordinary value is looked for only when its label is asked for, removed or not
        v.set("city", "Springfield", &["bank.example"], false).unwrap();
        assert!(v.remove("city"));
        assert_eq!(v.redactor(&none).apply("Springfield"), "Springfield");
        assert_eq!(v.redactor(&v.labels_ever()).apply("Springfield"), "[private:city]");
        // it is not typed, listed or kept: only looked for
        assert!(v.labels().iter().all(|l| l.label != "recovery"));
        v.save().unwrap();
        let again = Vault::open(&d.path().join("v.vault"), "correct horse").unwrap();
        assert!(again.redactor(&none).apply(page).contains("Old&Secret 4471"));
    }

    #[test]
    fn the_edit_counter_changes_when_the_vault_does() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        let a = v.edits();
        v.set("x_label", "value-1234", &["bank.example"], true).unwrap();
        let b = v.edits();
        assert!(v.remove("x_label"));
        assert!(a < b && b < v.edits());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(200))]
        #[test]
        fn old_and_new_redaction_agree_on_any_text(
            parts in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just("S3cr3t-CANARY-4471".to_owned()),
                    proptest::strategy::Just("S3cr3t%2DCANARY-4471".to_owned()),
                    proptest::strategy::Just("4242 4242 4242 4242".to_owned()),
                    proptest::strategy::Just("4242-4242-4242-4242".to_owned()),
                    proptest::strategy::Just("12 Canary Lane & Co".to_owned()),
                    proptest::strategy::Just("12+Canary+Lane+%26+Co".to_owned()),
                    proptest::strategy::Just("12 Canary Lane &amp; Co".to_owned()),
                    proptest::strategy::Just("abcdefghijklm...".to_owned()),
                    proptest::strategy::Just("abcdef...".to_owned()),
                    proptest::strategy::Just("Springfield".to_owned()),
                    "[ -~]{0,12}",
                ],
                0..8,
            ),
            use_home in proptest::bool::ANY,
        ) {
            let d = tempfile::tempdir().unwrap();
            let v = oracle_vault(d.path());
            let used: std::collections::HashSet<String> =
                if use_home { ["home".to_owned()].into() } else { std::collections::HashSet::new() };
            let text = parts.join(" ");
            proptest::prop_assert_eq!(v.redactor(&used).apply(&text), v.redact_scoped(&text, &used));
        }
    }

    /// 30 saved values and a page of 130 elements, redacted with the prepared patterns: at most 1 ms in an optimised build.
    #[test]
    fn redacting_a_page_of_130_elements_with_30_values_is_fast() {
        let d = tempfile::tempdir().unwrap();
        let mut v = fresh(d.path());
        for i in 0..30 {
            let value =
                if i % 3 == 0 { format!("4111 1111 1111 {i:04}") } else { format!("value-{i}-CANARY-abcdefgh") };
            v.set(&format!("entry_{i}"), &value, &["bank.example"], true).unwrap();
        }
        let r = v.redactor(&std::collections::HashSet::new());
        let page: Vec<String> =
            (0..130).map(|i| format!("link {i} Order #{i}00 total {i}.99 EUR shipped to somewhere in town")).collect();
        let t = std::time::Instant::now();
        let mut n = 0;
        for text in &page {
            n += r.apply(text).len();
        }
        let took = t.elapsed();
        assert!(n > 0);
        eprintln!("redaction of 130 elements with 30 values: {took:?}");
        #[cfg(not(debug_assertions))]
        assert!(took < std::time::Duration::from_millis(1), "{took:?}");
    }
}
