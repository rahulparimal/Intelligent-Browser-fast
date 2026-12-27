#![allow(clippy::many_single_char_names)] // short names are clearer in the scoring maths
//! Hybrid retrieval on top of the `ibos-search` FTS5 index.
//!
//! ```text
//! query ──► BM25 (FTS5) ─────────────┐
//!      └──► embed ─► dense (int8) ───┴─► RRF fusion ─► rerank ─► dedupe ─► top-k passages ─► evidence pack ─► grounding check
//!                 ACL filter applied inside both retrievers, before any ranking
//! ```
//!
//! Everything is additive: the Python-compatible tables are untouched; vectors and ACLs live in two extra tables
//! (`vec_chunks`, `doc_acl`) in the same database file.
//!
//! Semantic quality is decided by the [`Embedder`]. The built-in [`HashingEmbedder`] needs no model and finds typos and word
//! forms, not synonyms. Use [`RemoteEmbedder`] for meaning.

mod dedupe;
pub mod embed;
pub mod eval;
mod fusion;
pub mod ground;
pub mod pack;
pub mod rerank;
mod vectors;

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ibos_mem::MemoryBudget;
use ibos_search::LiteStore;
use ibos_search::text::query_terms;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;

pub use embed::{EmbedError, Embedder, HashingEmbedder, RemoteEmbedder};
pub use ibos_search::acl::Policy;
pub use pack::Evidence;
pub use rerank::{HeuristicReranker, Reranker};

#[derive(Debug, thiserror::Error)]
pub enum RetrievalError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error(transparent)]
    Embed(#[from] EmbedError),
    #[error(transparent)]
    Search(#[from] ibos_search::SearchError),
}

/// Which retrievers to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Lexical,
    Dense,
    #[default]
    Hybrid,
}

impl std::str::FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "lexical" | "bm25" => Ok(Self::Lexical),
            "dense" | "vector" => Ok(Self::Dense),
            "hybrid" | "auto" => Ok(Self::Hybrid),
            other => Err(format!("unknown mode `{other}` (lexical, dense or hybrid)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Query {
    pub text: String,
    /// Verified identities of the caller. Documents with ACL rows are visible only to a matching principal.
    pub principals: Vec<String>,
    pub mode: Mode,
    pub limit: usize,
    /// How many candidates each retriever contributes before fusion.
    pub candidates: usize,
    pub rerank: bool,
    pub dedupe: bool,
    /// Replace query words that match nothing by the closest indexed words (one or two letters off).
    pub fuzzy: bool,
}

impl Query {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            principals: Vec::new(),
            mode: Mode::Hybrid,
            limit: 10,
            candidates: 50,
            rerank: true,
            dedupe: true,
            fuzzy: true,
        }
    }

    #[must_use]
    pub fn mode(mut self, m: Mode) -> Self {
        self.mode = m;
        self
    }

    #[must_use]
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = n.clamp(1, 100);
        self
    }

    #[must_use]
    pub fn principals<I: IntoIterator<Item = S>, S: Into<String>>(mut self, p: I) -> Self {
        self.principals = p.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn fuzzy(mut self, on: bool) -> Self {
        self.fuzzy = on;
        self
    }

    #[must_use]
    pub fn rerank(mut self, on: bool) -> Self {
        self.rerank = on;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Passage {
    pub chunk_id: i64,
    pub doc_id: i64,
    pub title: String,
    pub path: String,
    pub page: i64,
    pub text: String,
    /// Final score in `[0, 1]` (fused, then reranked when enabled).
    pub score: f32,
    pub lexical_rank: Option<usize>,
    pub dense_rank: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub passages: Vec<Passage>,
    /// What actually ran. Differs from the request when vectors are missing (`Hybrid` falls back to `Lexical`).
    pub mode_used: Mode,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncStats {
    /// Passages left alone because they are confidential and the embedder is not local.
    pub skipped_confidential: usize,
    pub embedded: usize,
    /// Passages that took the vector of an identical passage instead of being embedded again.
    pub reused: usize,
    pub kept: usize,
    pub removed: usize,
}

/// Where the vectors are searched from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum VectorMode {
    /// Held in RAM, paid for from the memory budget.
    Resident,
    /// Read from SQLite on every query; constant memory.
    Streaming,
    /// No vectors indexed.
    None,
}

struct Cache {
    generation: i64,
    resident: Option<Arc<vectors::Resident>>,
    mode: VectorMode,
}

#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache").field("generation", &self.generation).field("mode", &self.mode).finish()
    }
}

#[derive(Debug)]
pub struct Retriever {
    db: Mutex<Connection>,
    embedder: Option<Arc<dyn Embedder>>,
    reranker: Box<dyn Reranker>,
    budget: MemoryBudget,
    policy: Policy,
    cache: Mutex<Cache>,
    vocab: ibos_search::fuzzy::VocabCache,
}

/// A vector row to write: chunk id, document id, content hash, scale, int8 bytes.
type VecRow = (i64, i64, Vec<u8>, f64, Vec<u8>);

/// Principal stored for an empty ACL. Callers cannot present it: principals containing NUL are dropped in `search`.
const NOBODY: &str = "\u{0}nobody";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The whole BLAKE3 hash of a passage: two passages share a vector only if their text is identical.
fn chunk_hash(text: &str) -> Vec<u8> {
    blake3::hash(text.as_bytes()).as_bytes().to_vec()
}

/// The ids of the documents that are confidential now (unlabelled counts as confidential).
fn confidential_doc_ids(db: &Connection) -> Result<HashSet<i64>, RetrievalError> {
    let mut docs = db.prepare("SELECT id, path FROM docs")?;
    let all: Vec<(i64, String)> = docs.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let paths: Vec<&str> = all.iter().map(|d| d.1.as_str()).collect();
    let labels = ibos_search::sensitivity::classify(db, &paths)?;
    Ok(all
        .iter()
        .zip(labels)
        .filter(|(_, l)| *l == ibos_search::sensitivity::Sensitivity::Confidential)
        .map(|(d, _)| d.0)
        .collect())
}

fn drop_confidential_vectors(db: &Connection) -> Result<usize, RetrievalError> {
    let mut removed = 0;
    for d in confidential_doc_ids(db)? {
        removed += db.execute("DELETE FROM vec_chunks WHERE doc_id=?1", [d])?;
    }
    Ok(removed)
}

/// What [`still_valid`] decided.
struct Valid {
    /// Chunk ids that may go on.
    keep: HashSet<i64>,
    /// How many were left out because their document is confidential.
    confidential: usize,
}

/// Of `(chunk id, doc id, content hash)`, those whose passage still exists in that document with that content and, when the
/// text goes to a hosted service (`remote`), whose document is not confidential *now*.
fn still_valid<'a>(
    db: &Connection,
    rows: impl Iterator<Item = (i64, i64, &'a [u8])>,
    remote: bool,
) -> Result<Valid, RetrievalError> {
    let mut st = db.prepare_cached(
        "SELECT d.path, c.text FROM chunks c JOIN docs d ON d.id=c.doc_id WHERE c.rowid=?1 AND c.doc_id=?2",
    )?;
    let mut found: Vec<(i64, String)> = Vec::new();
    for (id, doc, h) in rows {
        let row: Option<(String, String)> =
            st.query_row(params![id, doc], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((path, text)) = row
            && chunk_hash(&text) == h
        {
            found.push((id, path));
        }
    }
    let mut keep: HashSet<i64> = found.iter().map(|f| f.0).collect();
    let mut confidential = 0;
    if remote {
        let paths: Vec<&str> = found.iter().map(|f| f.1.as_str()).collect();
        let labels = ibos_search::sensitivity::classify(db, &paths)?;
        for ((id, _), l) in found.iter().zip(labels) {
            if l == ibos_search::sensitivity::Sensitivity::Confidential {
                keep.remove(id);
                confidential += 1;
            }
        }
    }
    Ok(Valid { keep, confidential })
}

impl Retriever {
    /// Open next to an existing [`LiteStore`] (its database file is shared). `embedder` may be `None` for lexical-only use.
    pub fn open(
        store: &LiteStore,
        embedder: Option<Arc<dyn Embedder>>,
        budget: MemoryBudget,
    ) -> Result<Self, RetrievalError> {
        Self::open_path(store.path(), embedder, budget)
    }

    pub fn open_path(
        db: &Path,
        embedder: Option<Arc<dyn Embedder>>,
        budget: MemoryBudget,
    ) -> Result<Self, RetrievalError> {
        let conn = Connection::open(db)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS vec_chunks(chunk_id INTEGER PRIMARY KEY, doc_id INTEGER NOT NULL, h BLOB NOT NULL, scale REAL NOT NULL, v BLOB NOT NULL);
             CREATE INDEX IF NOT EXISTS vec_chunks_h ON vec_chunks(h);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
             {}
             {}",
            ibos_search::acl::SCHEMA,
            ibos_search::fuzzy::VOCAB_SCHEMA
        ))?;
        Ok(Self {
            db: Mutex::new(conn),
            embedder,
            reranker: Box::new(HeuristicReranker),
            budget,
            policy: Policy::Open,
            cache: Mutex::new(Cache { generation: -1, resident: None, mode: VectorMode::None }),
            vocab: ibos_search::fuzzy::VocabCache::default(),
        })
    }

    #[must_use]
    pub fn with_policy(mut self, p: Policy) -> Self {
        self.policy = p;
        self
    }

    #[must_use]
    pub fn with_reranker(mut self, r: Box<dyn Reranker>) -> Self {
        self.reranker = r;
        self
    }

    fn meta(db: &Connection, k: &str) -> Option<String> {
        db.query_row("SELECT v FROM meta WHERE k=?1", [k], |r| r.get(0)).ok()
    }

    fn set_meta(db: &Connection, k: &str, v: &str) -> Result<(), RetrievalError> {
        db.execute("INSERT INTO meta(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, v])?;
        Ok(())
    }

    // ---- access control -------------------------------------------------------------------------------------------
    /// Restrict a document to the given principals (replaces any earlier list). An empty list makes it visible to nobody.
    pub fn set_acl(&self, path: &str, principals: &[&str]) -> Result<(), RetrievalError> {
        let mut db = lock(&self.db);
        let tx = db.transaction()?;
        tx.execute("DELETE FROM doc_acl WHERE path=?1", [path])?;
        for p in principals {
            tx.execute("INSERT OR IGNORE INTO doc_acl(path, principal) VALUES(?1, ?2)", params![path, p])?;
        }
        if principals.is_empty() {
            // a row nobody can match keeps the document hidden under the Open policy too
            tx.execute("INSERT INTO doc_acl(path, principal) VALUES(?1, ?2)", params![path, NOBODY])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_acl(&self, path: &str) -> Result<(), RetrievalError> {
        lock(&self.db).execute("DELETE FROM doc_acl WHERE path=?1", [path])?;
        Ok(())
    }

    fn hidden_docs(&self, db: &Connection, principals: &[String]) -> Result<HashSet<i64>, RetrievalError> {
        let sql = format!(
            "SELECT d.id FROM docs d WHERE NOT {}",
            ibos_search::acl::visible_sql(self.policy, 1, principals.len())
        );
        let mut st = db.prepare(&sql)?;
        let ids = st
            .query_map(params_from_iter(principals.iter()), |r| r.get::<_, i64>(0))?
            .collect::<Result<HashSet<_>, _>>()?;
        Ok(ids)
    }

    // ---- vector index ---------------------------------------------------------------------------------------------
    /// Bring the vector table in line with the FTS index: embed new or changed passages, drop vanished ones.
    ///
    /// Passages are matched by the BLAKE3 hash of their whole text. A passage keeps its vector if it still has one under the
    /// same row id and hash; a passage with a new row id (its file was re-indexed) takes the vector of any passage with the
    /// same text, so editing one paragraph embeds only that paragraph. Vectors are tied to the embedder's id: another model
    /// discards them all. Passages are read a page at a time (never all in memory), and the database lock is not held while the
    /// embedder runs. A confidential passage is skipped before anything else, so it is neither sent to a remote embedder nor
    /// given a vector.
    pub fn sync_vectors(&self, progress: Option<&dyn Fn(usize, usize)>) -> Result<SyncStats, RetrievalError> {
        const PAGE: usize = 256;
        const BATCH: usize = 64;
        let emb = self.embedder.clone().ok_or_else(|| EmbedError::Request("no embedder configured".into()))?;
        let model = emb.id();
        let dim = emb.dim();
        let mut stats = SyncStats::default();
        let (total, confidential_docs) = {
            let db = lock(&self.db);
            if Self::meta(&db, "vec_model").as_deref() != Some(model.as_str()) {
                stats.removed += db.execute("DELETE FROM vec_chunks", [])?;
                Self::set_meta(&db, "vec_model", &model)?;
                // the vectors in memory are the old model's: they go now, and the generation says so, so that a sync that fails
                // half way leaves a search with no vectors and a note, not with the old model's vectors
                let gen_: i64 = Self::meta(&db, "vec_gen").and_then(|s| s.parse().ok()).unwrap_or(0);
                Self::set_meta(&db, "vec_gen", &(gen_ + 1).to_string())?;
            }
            // Confidential passages are only given to an embedder that keeps text on this machine.
            let mut confidential_docs: HashSet<i64> = HashSet::new();
            if !emb.is_local() {
                confidential_docs = confidential_doc_ids(&db)?;
                // vectors that already exist for a document that is now confidential are dropped
                for d in &confidential_docs {
                    stats.removed += db.execute("DELETE FROM vec_chunks WHERE doc_id=?1", [d])?;
                }
            }
            let total: i64 = db.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
            (usize::try_from(total).unwrap_or(0), confidential_docs)
        };
        // with no vectors yet there is nothing to copy, so skip the look-up by hash (the first sync of a large index)
        let can_reuse: bool = lock(&self.db).query_row("SELECT EXISTS(SELECT 1 FROM vec_chunks)", [], |r| r.get(0))?;
        let (mut last, mut seen) = (0_i64, 0_usize);
        loop {
            // what this page needs, decided under the lock
            let mut todo: Vec<(i64, i64, String, Vec<u8>)> = Vec::new();
            let mut copies: Vec<VecRow> = Vec::new();
            let mut upgrade: Vec<(i64, Vec<u8>)> = Vec::new();
            let page_len = {
                let db = lock(&self.db);
                let rows: Vec<(i64, i64, String)> = {
                    let mut st = db.prepare_cached(
                        "SELECT rowid, doc_id, text FROM chunks WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
                    )?;
                    st.query_map(params![last, PAGE as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<Result<_, _>>()?
                };
                let (Some(first), Some(end)) = (rows.first(), rows.last()) else { break };
                let (lo, hi) = (first.0, end.0);
                last = hi;
                let mut have: std::collections::HashMap<i64, (i64, Vec<u8>)> = std::collections::HashMap::new();
                {
                    let mut st = db.prepare_cached(
                        "SELECT chunk_id, doc_id, h FROM vec_chunks WHERE chunk_id BETWEEN ?1 AND ?2",
                    )?;
                    for r in st.query_map([lo, hi], |r| {
                        Ok((r.get::<_, i64>(0)?, (r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))
                    })? {
                        let (id, v) = r?;
                        have.insert(id, v);
                    }
                }
                let mut by_hash =
                    db.prepare_cached("SELECT scale, v FROM vec_chunks WHERE h=?1 AND length(v)=?2 LIMIT 1")?;
                for (id, doc, text) in &rows {
                    if confidential_docs.contains(doc) {
                        stats.skipped_confidential += 1;
                        continue;
                    }
                    let h = chunk_hash(text);
                    match have.get(id) {
                        Some((d, old)) if *d == *doc && *old == h => stats.kept += 1,
                        // rows written before the full hash was kept hold its first 8 bytes
                        Some((d, old)) if *d == *doc && old.len() == 8 && old[..] == h[..8] => {
                            stats.kept += 1;
                            upgrade.push((*id, h));
                        }
                        _ => {
                            let same: Option<(f64, Vec<u8>)> = if can_reuse {
                                by_hash.query_row(params![h, dim as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
                            } else {
                                None
                            };
                            match same {
                                Some((scale, v)) => copies.push((*id, *doc, h, scale, v)),
                                None => todo.push((*id, *doc, text.clone(), h)),
                            }
                        }
                    }
                }
                rows.len()
            };
            let mut fresh: Vec<VecRow> = Vec::new();
            for batch in todo.chunks(BATCH) {
                // Labels and passages can change while earlier batches are being embedded (a person relabels a document, another
                // process indexes a new file): look again at every batch, under the lock, just before its text is sent.
                let batch: Vec<&(i64, i64, String, Vec<u8>)> = {
                    let db = lock(&self.db);
                    let ok = still_valid(&db, batch.iter().map(|t| (t.0, t.1, t.3.as_slice())), !emb.is_local())?;
                    stats.skipped_confidential += ok.confidential;
                    batch.iter().filter(|t| ok.keep.contains(&t.0)).collect()
                };
                if batch.is_empty() {
                    continue;
                }
                let texts: Vec<&str> = batch.iter().map(|t| t.2.as_str()).collect();
                let vs = emb.embed(&texts)?;
                for (&(id, doc, _, h), mut v) in batch.iter().zip(vs) {
                    embed::normalise(&mut v);
                    let (scale, q) = vectors::quantise(&v);
                    fresh.push((*id, *doc, h.clone(), f64::from(scale), vectors::i8_to_bytes(&q)));
                }
            }
            if !fresh.is_empty() || !copies.is_empty() || !upgrade.is_empty() {
                let db = lock(&self.db);
                // immediate: the check below and the writes see one state, and an indexer that commits in between cannot make the
                // writes fail (a deferred transaction that has read cannot write after another connection's commit)
                let tx = rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
                // and once more before anything is stored: a passage that changed or became confidential while its batch was
                // being embedded gets no vector
                let ok =
                    still_valid(&tx, copies.iter().chain(&fresh).map(|r| (r.0, r.1, r.2.as_slice())), !emb.is_local())?;
                stats.skipped_confidential += ok.confidential;
                let (fresh, copies): (Vec<VecRow>, Vec<VecRow>) = (
                    fresh.into_iter().filter(|r| ok.keep.contains(&r.0)).collect(),
                    copies.into_iter().filter(|r| ok.keep.contains(&r.0)).collect(),
                );
                stats.embedded += fresh.len();
                stats.reused += copies.len();
                {
                    let mut put = tx.prepare_cached(
                        "INSERT OR REPLACE INTO vec_chunks(chunk_id, doc_id, h, scale, v) VALUES(?1,?2,?3,?4,?5)",
                    )?;
                    for (id, doc, h, scale, v) in copies.iter().chain(&fresh) {
                        put.execute(params![id, doc, h, scale, v])?;
                    }
                    let mut up = tx.prepare_cached("UPDATE vec_chunks SET h=?2 WHERE chunk_id=?1")?;
                    for (id, h) in &upgrade {
                        up.execute(params![id, h])?;
                    }
                }
                tx.commit()?;
            }
            seen += page_len;
            if let Some(p) = progress {
                p(seen.min(total), total);
            }
        }
        let db = lock(&self.db);
        // vectors of passages that no longer exist; kept until now so that moved passages could be copied
        stats.removed += db.execute("DELETE FROM vec_chunks WHERE chunk_id NOT IN (SELECT rowid FROM chunks)", [])?;
        // a document that became confidential during the sync keeps no vector made by a hosted service
        if !emb.is_local() {
            stats.removed += drop_confidential_vectors(&db)?;
        }
        let gen_: i64 = Self::meta(&db, "vec_gen").and_then(|s| s.parse().ok()).unwrap_or(0);
        Self::set_meta(&db, "vec_gen", &(gen_ + 1).to_string())?;
        Self::set_meta(&db, "vec_dim", &emb.dim().to_string())?;
        Ok(stats)
    }

    pub fn vector_count(&self) -> Result<i64, RetrievalError> {
        Ok(lock(&self.db).query_row("SELECT COUNT(*) FROM vec_chunks", [], |r| r.get(0))?)
    }

    /// How vectors are currently served (loads them if needed).
    pub fn vector_mode(&self) -> Result<VectorMode, RetrievalError> {
        self.refresh()?;
        Ok(lock(&self.cache).mode)
    }

    fn refresh(&self) -> Result<(), RetrievalError> {
        let db = lock(&self.db);
        let gen_: i64 = Self::meta(&db, "vec_gen").and_then(|s| s.parse().ok()).unwrap_or(0);
        let mut cache = lock(&self.cache);
        if cache.generation == gen_ {
            return Ok(());
        }
        let n: i64 = db.query_row("SELECT COUNT(*) FROM vec_chunks", [], |r| r.get(0))?;
        let dim: usize = Self::meta(&db, "vec_dim").and_then(|s| s.parse().ok()).unwrap_or(0);
        cache.generation = gen_;
        cache.resident = None;
        cache.mode = VectorMode::None;
        if n == 0 || dim == 0 {
            return Ok(());
        }
        if let Some(mut b) = vectors::Resident::try_new(&self.budget, usize::try_from(n).unwrap_or(0), dim) {
            let mut st = db.prepare("SELECT chunk_id, doc_id, scale, v FROM vec_chunks")?;
            for r in st.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?, r.get::<_, Vec<u8>>(3)?))
            })? {
                let (c, d, s, v) = r?;
                b.push(c, d, s as f32, &vectors::bytes_to_i8(&v));
            }
            cache.resident = Some(Arc::new(b.done()));
            cache.mode = VectorMode::Resident;
        } else {
            tracing::warn!("memory budget too small for {n} vectors; searching them from disk");
            cache.mode = VectorMode::Streaming;
        }
        Ok(())
    }

    fn dense_candidates(&self, q: &Query, hidden: &HashSet<i64>) -> Result<Option<Vec<i64>>, RetrievalError> {
        let Some(emb) = &self.embedder else { return Ok(None) };
        self.refresh()?;
        let (mode, resident) = {
            let c = lock(&self.cache);
            (c.mode, c.resident.clone())
        };
        if mode == VectorMode::None {
            return Ok(None);
        }
        let mut qv = emb.embed(&[q.text.as_str()])?.into_iter().next().unwrap_or_default();
        embed::normalise(&mut qv);
        let top = match resident {
            Some(r) if r.dim == qv.len() => r.search(&qv, q.candidates, hidden),
            Some(_) => return Ok(None),
            None => {
                let db = lock(&self.db);
                let mut st = db.prepare("SELECT chunk_id, doc_id, scale, v FROM vec_chunks")?;
                let mut top = vectors::TopK::new(q.candidates);
                for r in st.query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?, r.get::<_, Vec<u8>>(3)?))
                })? {
                    let (c, d, s, v) = r?;
                    if hidden.contains(&d) || v.len() != qv.len() {
                        continue;
                    }
                    top.push(vectors::dot(&qv, &vectors::bytes_to_i8(&v), s as f32), c);
                }
                top.finish()
            }
        };
        Ok(Some(top.into_iter().filter(|(s, _)| *s > 0.0).map(|(_, c)| c).collect()))
    }

    fn lexical_candidates(&self, q: &Query) -> Result<Vec<i64>, RetrievalError> {
        let terms = query_terms(&q.text);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let vis = ibos_search::acl::visible_sql(self.policy, 3, q.principals.len());
        let sql = format!(
            "SELECT c.rowid FROM chunks c JOIN docs d ON d.id = c.doc_id WHERE chunks MATCH ?1 AND {vis} ORDER BY bm25(chunks, 1.0, 2.0, 1.0) LIMIT ?2"
        );
        let db = lock(&self.db);
        let clauses = self.vocab.clauses(&db, &terms, q.fuzzy);
        let mut st = db.prepare_cached(&sql)?;
        for joiner in [" AND ", " OR "] {
            let m = clauses.join(joiner);
            let mut args: Vec<rusqlite::types::Value> = vec![m.into(), (q.candidates as i64).into()];
            args.extend(q.principals.iter().map(|p| rusqlite::types::Value::from(p.clone())));
            let ids = st.query_map(params_from_iter(args), |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
            if !ids.is_empty() || terms.len() == 1 {
                return Ok(ids);
            }
        }
        Ok(Vec::new())
    }

    /// The ids among `ids` whose stored vector is still the vector of that passage: same document, same content hash. Order is kept.
    fn current_vectors(&self, ids: &[i64]) -> Result<Vec<i64>, RetrievalError> {
        let db = lock(&self.db);
        let mut st = db.prepare_cached(
            "SELECT c.doc_id = v.doc_id, c.text, v.h FROM chunks c JOIN vec_chunks v ON v.chunk_id = c.rowid WHERE c.rowid = ?1",
        )?;
        let mut keep = Vec::with_capacity(ids.len());
        for id in ids {
            let row: Option<(bool, String, Vec<u8>)> =
                st.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((same_doc, text, h)) = row {
                // rows written before the full hash was kept hold its first 8 bytes
                let now = chunk_hash(&text);
                if same_doc && (now == h || (h.len() == 8 && now[..8] == h[..])) {
                    keep.push(*id);
                }
            }
        }
        Ok(keep)
    }

    /// The passages with these ids that `principals` may read *now* (the access list is read here, not at the time the index or the
    /// vectors were built), in one query. Ids that no longer exist, or are hidden from the caller, are absent from the result.
    fn passages(
        &self,
        ids: &[i64],
        principals: &[String],
    ) -> Result<std::collections::HashMap<i64, Passage>, RetrievalError> {
        let mut out = std::collections::HashMap::with_capacity(ids.len());
        let db = lock(&self.db);
        // SQLite allows at least 999 variables; candidates are capped far below that
        for part in ids.chunks(500.min(900usize.saturating_sub(principals.len()).max(1))) {
            let marks = vec!["?"; part.len()].join(",");
            let vis = ibos_search::acl::visible_sql(self.policy, part.len() + 1, principals.len());
            let mut st = db.prepare_cached(&format!(
                "SELECT c.rowid, c.doc_id, d.title, d.path, c.page, c.text FROM chunks c JOIN docs d ON d.id=c.doc_id WHERE c.rowid IN ({marks}) AND {vis}"
            ))?;
            let args: Vec<rusqlite::types::Value> = part
                .iter()
                .map(|i| rusqlite::types::Value::from(*i))
                .chain(principals.iter().map(|p| rusqlite::types::Value::from(p.clone())))
                .collect();
            let rows = st.query_map(params_from_iter(args), |r| {
                let id: i64 = r.get(0)?;
                Ok((
                    id,
                    Passage {
                        chunk_id: id,
                        doc_id: r.get(1)?,
                        title: r.get(2)?,
                        path: r.get(3)?,
                        page: r.get(4)?,
                        text: r.get(5)?,
                        score: 0.0,
                        lexical_rank: None,
                        dense_rank: None,
                    },
                ))
            })?;
            for r in rows {
                let (id, p) = r?;
                out.insert(id, p);
            }
        }
        Ok(out)
    }

    // ---- search ---------------------------------------------------------------------------------------------------
    pub fn search(&self, q: &Query) -> Result<Outcome, RetrievalError> {
        let mut q = q.clone();
        q.principals.retain(|p| !p.contains('\0'));
        let q = &q;
        let mut notes = Vec::new();
        let hidden = {
            let db = lock(&self.db);
            self.hidden_docs(&db, &q.principals)?
        };
        let lexical = if q.mode == Mode::Dense { Vec::new() } else { self.lexical_candidates(q)? };
        let dense = if q.mode == Mode::Lexical {
            None
        } else {
            // The vectors held in memory, or even the vector table, can lag behind the passages (a file was indexed again and a new
            // passage took the row id of a deleted one): keep a candidate only if its vector belongs to this very passage.
            // Vectors made by another model than the one configured now are not comparable with this query's vector: they are
            // treated as absent, and the note says why.
            let other_model = self
                .embedder
                .as_ref()
                .is_some_and(|e| Self::meta(&lock(&self.db), "vec_model").is_some_and(|m| m != e.id()));
            let d = if other_model {
                None
            } else {
                match self.dense_candidates(q, &hidden)? {
                    Some(ids) => Some(self.current_vectors(&ids)?),
                    None => None,
                }
            };
            if other_model {
                notes.push(
                    "the stored vectors were made by another embedding model: fell back to keyword search (run `index --embed`)"
                        .to_string(),
                );
            } else if d.is_none() {
                notes.push("no vectors available: fell back to keyword search (run `index --embed`)".to_string());
            }
            d
        };
        if dense.is_some() && self.embedder.as_ref().is_some_and(|e| !e.is_local()) {
            notes.push("Your question was sent to the embedding service to be compared with the documents.".to_owned());
        }
        let (mode_used, ranked): (Mode, Vec<(i64, f32)>) = match (&dense, q.mode) {
            (Some(d), Mode::Hybrid) => (Mode::Hybrid, fusion::rrf(&[(&lexical, 1.0), (d, 1.0)])),
            (Some(d), Mode::Dense) => (Mode::Dense, fusion::rrf(&[(d, 1.0)])),
            (None, Mode::Dense) => (Mode::Dense, Vec::new()),
            _ => (Mode::Lexical, fusion::rrf(&[(&lexical, 1.0)])),
        };
        let top = ranked.first().map_or(1.0, |r| r.1).max(f32::EPSILON);
        let mut passages = Vec::new();
        let wanted: Vec<(i64, f32)> = ranked.into_iter().take(q.candidates).collect();
        let ids: Vec<i64> = wanted.iter().map(|w| w.0).collect();
        let mut found = self.passages(&ids, &q.principals)?;
        for (id, s) in wanted {
            if let Some(mut p) = found.remove(&id) {
                p.score = s / top;
                p.lexical_rank = lexical.iter().position(|x| *x == id).map(|i| i + 1);
                p.dense_rank = dense.as_ref().and_then(|d| d.iter().position(|x| *x == id)).map(|i| i + 1);
                passages.push(p);
            }
        }
        if q.rerank {
            for p in &mut passages {
                p.score = self.reranker.score(&q.text, &p.title, &p.text, p.score);
            }
            passages.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.chunk_id.cmp(&b.chunk_id)));
        }
        if q.dedupe {
            let texts: Vec<&str> = passages.iter().map(|p| p.text.as_str()).collect();
            let keep = dedupe::keep(&texts, 0.8);
            let mut i = 0;
            passages.retain(|_| {
                let k = keep.contains(&i);
                i += 1;
                k
            });
        }
        passages.truncate(q.limit);
        Ok(Outcome { passages, mode_used, notes })
    }

    /// Search, then pack the best passages into `budget_tokens` for a model prompt.
    pub fn context(
        &self,
        q: &Query,
        budget_tokens: usize,
        max_per_doc: usize,
    ) -> Result<(Outcome, Vec<Evidence>), RetrievalError> {
        let out = self.search(q)?;
        let ev = pack::pack(&out.passages, budget_tokens, max_per_doc, &ibos_ctx::ApproxTokenizer);
        Ok((out, ev))
    }
}

/// The two layers that keep a restricted passage from a caller, each by itself (critic C54, C104). `search` runs both, so a test of
/// `search` cannot tell which one did the work.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod layer_tests {
    use super::*;
    use ibos_search::{IndexOptions, LiteStore};

    #[derive(Debug)]
    struct Same;

    impl Embedder for Same {
        fn id(&self) -> String {
            "same".into()
        }
        fn dim(&self) -> usize {
            2
        }
        fn is_local(&self) -> bool {
            true
        }
        fn embed(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            Ok(t.iter().map(|_| vec![1.0, 0.5]).collect())
        }
    }

    /// One indexed document with vectors, the retriever, the row id of its passage and its path.
    fn one(dir: &Path) -> (LiteStore, Retriever, i64, String) {
        std::fs::write(dir.join("a.txt"), "salary table of the whole team, draft").unwrap();
        let s = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
        s.index_path(&dir.join("a.txt"), IndexOptions::default(), None).unwrap();
        let r = Retriever::open(&s, Some(Arc::new(Same)), MemoryBudget::new(1 << 24, 1 << 26)).unwrap();
        r.sync_vectors(None).unwrap();
        let (id, path) = lock(&r.db)
            .query_row("SELECT c.rowid, d.path FROM chunks c JOIN docs d ON d.id=c.doc_id", [], |x| {
                Ok((x.get(0)?, x.get(1)?))
            })
            .unwrap();
        (s, r, id, path)
    }

    #[test]
    fn reading_a_passage_checks_the_access_list_whoever_found_its_id() {
        let t = tempfile::tempdir().unwrap();
        let (_s, r, id, path) = one(t.path());
        assert!(r.passages(&[id], &[]).unwrap().contains_key(&id));
        r.set_acl(&path, &["hr"]).unwrap();
        assert!(r.passages(&[id], &[]).unwrap().is_empty(), "an anonymous caller read a restricted passage");
        assert!(r.passages(&[id], &["sales".into()]).unwrap().is_empty());
        assert!(r.passages(&[id], &["hr".into()]).unwrap().contains_key(&id));
    }

    #[test]
    fn a_vector_counts_only_for_the_passage_it_was_made_from() {
        let t = tempfile::tempdir().unwrap();
        let (_s, r, id, _) = one(t.path());
        assert_eq!(r.current_vectors(&[id]).unwrap(), [id]);
        // another text under the same row id, and then the same text in another document
        lock(&r.db)
            .execute("UPDATE chunks SET text='salary of the chief executive officer' WHERE rowid=?1", [id])
            .unwrap();
        assert!(r.current_vectors(&[id]).unwrap().is_empty(), "the text is another one");
        // and `search` asks: the caller may read the passage, so nothing else would hold the stale vector back
        let mut q = Query::new("zebra");
        q.mode = Mode::Dense;
        assert!(r.search(&q).unwrap().passages.is_empty(), "a stale vector found a passage it was not made from");
        lock(&r.db)
            .execute("UPDATE chunks SET text='salary table of the whole team, draft' WHERE rowid=?1", [id])
            .unwrap();
        assert_eq!(r.current_vectors(&[id]).unwrap(), [id]);
        lock(&r.db).execute("UPDATE vec_chunks SET doc_id=doc_id+1 WHERE chunk_id=?1", [id]).unwrap();
        assert!(r.current_vectors(&[id]).unwrap().is_empty(), "the document is another one");
    }
}
