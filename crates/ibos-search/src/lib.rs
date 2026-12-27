//! Local document search.
//!
//! * [`LiteStore`] - SQLite FTS5 (BM25) index. Same schema, hashing and settings format as the Python implementation, so an
//!   existing index and settings file are read as they are.
//! * [`extract`] - text extraction for txt, md, html, docx and pdf.
//! * [`text`] - chunking, stopwords and joined-word forms (`e-mail` also matches `email`).
//! * [`settings`] - validated, atomically written settings with secrets that never leave the process.

pub mod acl;
mod cache;
pub mod extract;
pub mod fuzzy;
pub mod paths;
pub mod sandbox;
pub mod sensitivity;
pub mod settings;
mod store;
pub mod text;

pub use cache::CacheStats;
pub use store::{DocInfo, Hit, IndexOptions, IndexStats, Labels, LiteStore, SearchError, StoreStats};
