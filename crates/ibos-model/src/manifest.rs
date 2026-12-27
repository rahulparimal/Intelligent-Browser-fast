//! The pinned model list, compiled in from `manifest.json`.
//!
//! An entry is *pinned* only when its `sha256` is a real digest. Until `training/publish.py` has written one, the entry can be
//! listed but not installed: a download that cannot be verified is refused.

use serde::{Deserialize, Serialize};

use crate::ModelError;

const EMBEDDED: &str = include_str!("../manifest.json");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    pub file_name: String,
    pub sha256: String,
    /// Exact size once published; `None` while the entry is a placeholder.
    pub size_bytes: Option<u64>,
    /// Rough size for the consent prompt only.
    pub approx_size_mb: u64,
    pub license: String,
    pub quant: String,
    pub min_ram_gb: u64,
    pub ctx: u32,
    pub tuned_for_browser: bool,
}

impl ModelEntry {
    /// A real SHA-256 (64 hex digits, not all zero).
    pub fn is_pinned(&self) -> bool {
        self.sha256.len() == 64
            && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && self.sha256.bytes().any(|b| b != b'0')
    }

    /// The host the file would come from, for the consent prompt.
    pub fn host(&self) -> String {
        url::Url::parse(&self.url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default()
    }

    /// Ids become directory names: only a plain slug is accepted.
    pub fn id_is_safe(&self) -> bool {
        !self.id.is_empty()
            && self.id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !self.id.starts_with('.')
            && !self.file_name.contains(['/', '\\'])
            && !self.file_name.starts_with('.')
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub default: String,
    pub models: Vec<ModelEntry>,
}

impl Manifest {
    /// The manifest built into this binary.
    ///
    /// # Panics
    /// Never in a released build: `manifest_parses_and_is_consistent` fails the build's tests first.
    #[allow(clippy::expect_used)] // checked by a unit test; the file is compiled in
    pub fn embedded() -> Self {
        Self::parse(EMBEDDED).expect("manifest.json is valid")
    }

    /// # Errors
    /// If the JSON is malformed, the default is missing, or an id is unsafe or repeated.
    pub fn parse(json: &str) -> Result<Self, ModelError> {
        let m: Self = serde_json::from_str(json).map_err(|e| ModelError::Other(format!("manifest: {e}")))?;
        if m.default_entry().is_none() {
            return Err(ModelError::Other(format!("manifest: default {:?} is not in the list", m.default)));
        }
        for (i, e) in m.models.iter().enumerate() {
            if !e.id_is_safe() {
                return Err(ModelError::Other(format!("manifest: unsafe id or file name in {:?}", e.id)));
            }
            if m.models[..i].iter().any(|o| o.id == e.id) {
                return Err(ModelError::Other(format!("manifest: {} is listed twice", e.id)));
            }
        }
        Ok(m)
    }

    pub fn default_entry(&self) -> Option<&ModelEntry> {
        self.models.iter().find(|e| e.id == self.default)
    }

    /// # Errors
    /// [`ModelError::Unknown`].
    pub fn get(&self, id: Option<&str>) -> Result<&ModelEntry, ModelError> {
        match id {
            None => self.default_entry().ok_or_else(|| ModelError::Unknown(self.default.clone())),
            Some(id) => self.models.iter().find(|e| e.id == id).ok_or_else(|| ModelError::Unknown(id.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_and_is_consistent() {
        let m = Manifest::embedded();
        let d = m.default_entry().unwrap();
        assert_eq!(d.id, "qwen2.5-1.5b-instruct-q4_k_m");
        assert_eq!(d.license, "Apache-2.0");
        assert_eq!(d.quant, "Q4_K_M");
        assert!(d.min_ram_gb <= 4, "must fit an 8 GB laptop beside a browser");
        assert_eq!(d.host(), "huggingface.co");
        assert!(m.models.iter().all(ModelEntry::id_is_safe));
    }

    /// Honesty check: nothing in the repository claims a published, verified model.
    #[test]
    fn shipped_entries_are_placeholders_until_published() {
        for e in Manifest::embedded().models {
            assert!(!e.is_pinned(), "{} has a checksum: it must come from training/publish.py, with a size", e.id);
            assert!(e.size_bytes.is_none());
        }
    }

    #[test]
    fn pinned_means_a_real_digest() {
        let mut e = Manifest::embedded().models[0].clone();
        for bad in ["", "abc", &"0".repeat(64), &"g".repeat(64), &"a".repeat(63)] {
            e.sha256 = bad.to_owned();
            assert!(!e.is_pinned(), "{bad}");
        }
        e.sha256 = "a".repeat(64);
        assert!(e.is_pinned());
    }

    #[test]
    fn bad_manifests_are_rejected() {
        let good = Manifest::embedded();
        let mut m = good.clone();
        m.default = "nope".into();
        assert!(Manifest::parse(&serde_json::to_string(&m).unwrap()).is_err());
        let mut m = good.clone();
        m.models[0].id = "../evil".into();
        m.default = "../evil".into();
        assert!(Manifest::parse(&serde_json::to_string(&m).unwrap()).is_err());
        let mut m = good;
        m.models[1].id = m.models[0].id.clone();
        assert!(Manifest::parse(&serde_json::to_string(&m).unwrap()).is_err());
        assert!(Manifest::parse("{").is_err());
    }
}
