//! SQLite FTS5 index. Lexical (BM25) only: no embeddings, so synonyms and paraphrases are not matched.
//!
//! Thread-safe (one lock around the connection, never held while parsing a file), prunes files that disappeared, finds
//! `email` in `e-mail`, ignores stopwords in questions, and shows each document once unless told otherwise.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex as FairMutex, MutexGuard as FairGuard};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::acl::{self, Access};
use crate::extract::{ExtractError, extract};
use crate::paths::default_db_path;
use crate::sensitivity::{self, Sensitivity};
use crate::settings::{Settings, SettingsError, SettingsStore};
use crate::text::{alt_forms, chunk, query_terms};

const SCHEMA_VERSION: i64 = 2;
/// How long a connection waits for another one that is writing.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("path not found: {0}")]
    NotFound(PathBuf),
    #[error(transparent)]
    Settings(#[from] SettingsError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IndexStats {
    pub indexed: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub failed: usize,
    pub empty: usize,
    pub removed: usize,
}

impl IndexStats {
    fn add(&mut self, o: &Self) {
        self.indexed += o.indexed;
        self.unchanged += o.unchanged;
        self.skipped += o.skipped;
        self.failed += o.failed;
        self.empty += o.empty;
        self.removed += o.removed;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hit {
    pub title: String,
    pub path: String,
    pub page: i64,
    pub snippet: String,
    /// The whole passage (not just the highlighted snippet), for answering.
    pub text: String,
    pub sensitivity: Sensitivity,
    pub score: f64,
    pub doc_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocInfo {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub chunks: i64,
    pub bytes: i64,
    pub indexed_at: i64,
    pub exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub documents: i64,
    pub chunks: i64,
    pub bytes: i64,
    pub folders: i64,
}

/// Options for [`LiteStore::index_path`].
#[derive(Debug, Clone, Copy)]
pub struct IndexOptions {
    /// Remove documents under the root whose files no longer exist.
    pub prune: bool,
    /// Re-read every file even if unchanged.
    pub force: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self { prune: true, force: false }
    }
}

#[derive(Debug)]
pub struct LiteStore {
    path: PathBuf,
    /// Waiters queue, and none is passed over for long: this lock hands itself to the head of the queue at least about every
    /// millisecond, and the indexer does so after every batch. So a label or access-list write is not starved by a long run of
    /// batches, and the indexer is not starved by steady searches.
    db: FairMutex<Connection>,
    settings: SettingsStore,
    /// When set, documents are read in a restricted worker process instead of in this one.
    sandbox: Mutex<Option<crate::sandbox::Sandbox>>,
    /// The index's words, for typo tolerance, read through a second connection so that `PRAGMA data_version` notices the
    /// indexer's commits (a connection never sees its own).
    vocab: crate::fuzzy::VocabCache,
    reader: Mutex<Connection>,
    /// Repeated searches. See [`crate::cache`].
    cache: crate::cache::ResultCache,
    /// Opened read-only and used for nothing but `PRAGMA data_version`, so that it can never write.
    probe: Mutex<Connection>,
}

/// Explicit labels: `(documents, folders)`, each `(path, label)`.
pub type Labels = (Vec<(String, Sensitivity)>, Vec<(String, Sensitivity)>);

type Progress<'a> = Option<&'a (dyn Fn(usize, usize) + Sync)>;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn under(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/")) || path.starts_with(&format!("{root}\\"))
}

impl LiteStore {
    /// Open (creating or migrating) the index. With an explicit `db_path` and no `settings`, settings live next to it.
    pub fn open(db_path: Option<&Path>, settings: Option<SettingsStore>) -> Result<Self, SearchError> {
        let path = db_path.map_or_else(default_db_path, Path::to_path_buf);
        if let Some(dir) = path.parent() {
            let existed = dir.exists();
            std::fs::create_dir_all(dir)?;
            #[cfg(unix)]
            if !existed {
                // a directory we create holds the full text of the user's documents: owner only
                std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
            }
        }
        #[cfg(unix)]
        if !path.exists() {
            // SQLite gives its -wal and -shm files the permissions of the database file
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let _ = opts.open(&path);
        }
        let settings = settings.unwrap_or_else(|| SettingsStore::open(path.with_file_name("settings.json")));
        let db = Connection::open(&path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        // FULL protects access lists, labels and deletions; the indexer lowers it to NORMAL only around its own batches
        db.pragma_update(None, "synchronous", "FULL")?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        let reader = Connection::open(&path)?;
        reader.busy_timeout(BUSY_TIMEOUT)?;
        let probe = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        probe.busy_timeout(BUSY_TIMEOUT)?;
        let store = Self {
            path,
            db: FairMutex::new(db),
            settings,
            sandbox: Mutex::new(None),
            vocab: crate::fuzzy::VocabCache::default(),
            reader: Mutex::new(reader),
            cache: crate::cache::ResultCache::default(),
            probe: Mutex::new(probe),
        };
        store.migrate()?;
        Ok(store)
    }

    /// Read documents in restricted worker processes from now on (see [`crate::sandbox`]); `None` reads them in this process.
    pub fn set_sandbox(&self, sandbox: Option<crate::sandbox::Sandbox>) {
        *self.sandbox.lock().unwrap_or_else(PoisonError::into_inner) = sandbox;
    }

    /// Count searches against this memory budget (the process-wide one, so the cache is shed under pressure). The cache holds
    /// at most 256 results and 4 MB whatever the budget allows.
    pub fn set_memory_budget(&self, budget: ibos_mem::MemoryBudget) {
        self.cache.set_budget(budget);
    }

    /// Drop every cached result.
    pub fn clear_result_cache(&self) {
        self.cache.clear();
    }

    pub fn cache_stats(&self) -> crate::cache::CacheStats {
        self.cache.stats()
    }

    /// SQLite's `data_version`: changes whenever any connection (this process's indexer, a label write, the Python indexer)
    /// commits to the index file.
    fn data_version(&self) -> i64 {
        let probe = self.probe.lock().unwrap_or_else(PoisonError::into_inner);
        probe.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap_or(-1)
    }

    fn conn(&self) -> FairGuard<'_, Connection> {
        self.db.lock()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> Settings {
        self.settings.get()
    }

    pub fn settings_store(&self) -> &SettingsStore {
        &self.settings
    }

    fn migrate(&self) -> Result<(), SearchError> {
        let db = self.conn();
        let ver: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let has_docs =
            db.query_row("SELECT 1 FROM sqlite_master WHERE name='docs'", [], |_| Ok(())).optional()?.is_some();
        if ver > 0 && ver < SCHEMA_VERSION {
            // old layout: rebuild the passages; clearing the hashes makes the next index re-read every file
            db.execute_batch("DROP TABLE IF EXISTS chunks")?;
            if has_docs {
                db.execute_batch("UPDATE docs SET sha = ''")?;
            }
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS docs(id INTEGER PRIMARY KEY, path TEXT UNIQUE, title TEXT, sha TEXT, bytes INTEGER DEFAULT 0, indexed_at INTEGER DEFAULT 0);
             CREATE TABLE IF NOT EXISTS folders(path TEXT PRIMARY KEY, added_at INTEGER);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
             CREATE TABLE IF NOT EXISTS doc_acl(path TEXT NOT NULL, principal TEXT NOT NULL, PRIMARY KEY(path, principal));
             CREATE VIRTUAL TABLE IF NOT EXISTS chunks USING fts5(text, title, alt, doc_id UNINDEXED, page UNINDEXED, tokenize='porter unicode61 remove_diacritics 2');",
        )?;
        for col in ["bytes", "indexed_at"] {
            let present: bool = db
                .prepare("PRAGMA table_info(docs)")?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|c| c == col);
            if !present {
                db.execute_batch(&format!("ALTER TABLE docs ADD COLUMN {col} INTEGER DEFAULT 0"))?;
            }
        }
        db.execute_batch(crate::fuzzy::VOCAB_SCHEMA)?;
        db.execute_batch(sensitivity::SCHEMA)?;
        db.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
        Ok(())
    }

    // ---- indexing -------------------------------------------------------------------------------------------------------
    /// Index a file or folder (recursive, hidden directories skipped). Unchanged files are skipped by content hash.
    pub fn index_path(
        &self,
        root: &Path,
        opts: IndexOptions,
        progress: Progress<'_>,
    ) -> Result<IndexStats, SearchError> {
        let cfg = self.settings();
        let root = expand(root);
        if !root.exists() {
            return Err(SearchError::NotFound(root));
        }
        let root = root.canonicalize()?;
        let files: Vec<PathBuf> = if root.is_file() {
            vec![root.clone()]
        } else {
            WalkDir::new(&root)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'))
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(walkdir::DirEntry::into_path)
                .collect()
        };
        let max_bytes = u64::try_from(cfg.max_file_mb).unwrap_or(20) * 1024 * 1024;
        let known: HashMap<String, String> = if opts.force {
            HashMap::new()
        } else {
            let db = self.conn();
            let mut st = db.prepare("SELECT path, sha FROM docs")?;
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<_, _>>()?
        };
        let job = IndexJob {
            files: &files,
            cfg: &cfg,
            max_bytes,
            known: &known,
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            abort: AtomicBool::new(false),
            gate: Gate::new(INFLIGHT_BYTES),
            stats: Mutex::new(IndexStats::default()),
            seen: Mutex::new(HashSet::new()),
            progress,
        };
        let workers =
            std::thread::available_parallelism().map_or(2, usize::from).clamp(1, MAX_WORKERS).min(files.len().max(1));
        // Merging index segments as they appear costs about a fifth of the write time. For a bulk load, merge once at the end
        // instead; a small update keeps the default so it never rewrites the whole index.
        let bulk = files.iter().filter(|f| !known.contains_key(f.to_string_lossy().as_ref())).count() >= BULK_DOCS;
        if bulk {
            self.conn().execute("INSERT INTO chunks(chunks, rank) VALUES('automerge', 0)", [])?;
        }
        let (tx, rx) = mpsc::sync_channel::<Prepared>(CHANNEL_DEPTH);
        let written = std::thread::scope(|scope| {
            for _ in 0..workers {
                let tx = tx.clone();
                let job = &job;
                scope.spawn(move || self.prepare_loop(job, &tx));
            }
            drop(tx);
            self.write_batches(&job, &rx)
        });
        let restored = if bulk {
            self.conn().execute("INSERT INTO chunks(chunks, rank) VALUES('automerge', 4)", []).map(|_| ())
        } else {
            Ok(())
        };
        let mut stats = job.stats.into_inner().unwrap_or_else(PoisonError::into_inner);
        restored?;
        if bulk {
            let db = self.conn();
            db.execute("INSERT INTO chunks(chunks) VALUES('optimize')", [])?;
            // the rewrite sits in the log until checkpointed, and a large log slows every read
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            db.execute_batch("PRAGMA shrink_memory")?;
            // keep the word list for typo tolerance in the file, so the first typo query of a new process is fast
            self.vocab.persist(&db);
        }
        let (indexed, empty, failed) = written?;
        stats.indexed += indexed;
        stats.empty += empty;
        stats.failed += failed;
        let seen = job.seen.into_inner().unwrap_or_else(PoisonError::into_inner);
        if opts.prune && root.is_dir() {
            stats.removed = self.prune(Some(&root.to_string_lossy()), Some(&seen))?;
        }
        self.conn().execute("INSERT OR REPLACE INTO meta(k,v) VALUES('signature', ?1)", [cfg.index_signature()])?;
        Ok(stats)
    }

    /// Worker: claim files, skip what cannot or need not be indexed, and read, hash, extract and chunk the rest. Never touches
    /// the database lock, so a slow document delays only this worker.
    fn prepare_loop(&self, job: &IndexJob<'_>, tx: &mpsc::SyncSender<Prepared>) {
        loop {
            if job.abort.load(Ordering::Acquire) {
                return;
            }
            let n = job.next.fetch_add(1, Ordering::AcqRel);
            let Some(f) = job.files.get(n) else { return };
            if let Some(p) = job.progress {
                p(job.done.fetch_add(1, Ordering::AcqRel) + 1, job.files.len());
            }
            let ext =
                f.extension().and_then(|e| e.to_str()).map_or_else(String::new, |e| format!(".{}", e.to_lowercase()));
            let len = std::fs::metadata(f).map_or(u64::MAX, |m| m.len());
            if !job.cfg.extensions.contains(&ext) || len > job.max_bytes {
                job.count(|s| s.skipped += 1);
                continue;
            }
            let canonical = f.canonicalize().unwrap_or_else(|_| f.clone());
            let key = canonical.to_string_lossy().into_owned();
            job.seen.lock().unwrap_or_else(PoisonError::into_inner).insert(key.clone());
            let cost = usize::try_from(len).unwrap_or(usize::MAX).saturating_mul(3);
            let charged = job.gate.acquire(cost);
            match self.prepare_file(&canonical, key, job, charged) {
                Ok(Some(p)) => {
                    if tx.send(p).is_err() {
                        return;
                    }
                }
                Ok(None) => {
                    job.gate.release(charged);
                    job.count(|s| s.unchanged += 1);
                }
                Err(e) => {
                    job.gate.release(charged);
                    tracing::debug!(file = %canonical.display(), error = %e, "index failed");
                    job.count(|s| s.failed += 1);
                }
            }
        }
    }

    /// `None` when the file is unchanged since it was indexed.
    fn prepare_file(
        &self,
        f: &Path,
        key: String,
        job: &IndexJob<'_>,
        charged: usize,
    ) -> Result<Option<Prepared>, IndexError> {
        let raw = std::fs::read(f)?;
        let sha = hex::encode(Sha256::digest(&raw));
        if job.known.get(&key).is_some_and(|s| *s == sha) {
            return Ok(None);
        }
        let bytes = raw.len() as i64;
        drop(raw);
        // parsing happens outside the database lock: it can be slow
        let sandbox = self.sandbox.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let (title, pages) = match sandbox {
            Some(sb) => sb.extract(f)?,
            None => extract(f)?,
        };
        let size = usize::try_from(job.cfg.chunk_chars).unwrap_or(900);
        let pieces: Vec<(i64, String, String)> = pages
            .iter()
            .enumerate()
            .flat_map(|(n, p)| chunk(p, size).into_iter().map(move |c| (n as i64 + 1, c)))
            .map(|(page, c)| {
                let alt = alt_forms(&format!("{title} {c}"));
                (page, c, alt)
            })
            .collect();
        Ok(Some(Prepared { key, title, sha, bytes, pieces, charged }))
    }

    /// The single writer. A transaction is opened only once a document is ready and is committed after 256 documents, 32 MB
    /// or 250 ms, so the lock is held briefly and other callers (labels, searches) get it between batches. Passages are
    /// committed with `synchronous=NORMAL`; a power cut can lose the last batches, never corrupt the file, and the next run
    /// re-reads whatever is missing. The connection returns to `FULL` before the lock is released.
    fn write_batches(
        &self,
        job: &IndexJob<'_>,
        rx: &mpsc::Receiver<Prepared>,
    ) -> Result<(usize, usize, usize), SearchError> {
        let (mut indexed, mut empty, mut failed) = (0, 0, 0);
        let mut fatal: Option<SearchError> = None;
        let mut next = rx.recv().ok();
        while let Some(first) = next.take() {
            if fatal.is_some() {
                job.gate.release(first.charged);
                next = rx.recv().ok();
                continue;
            }
            let mut db = self.conn();
            let result = (|| -> Result<(), SearchError> {
                db.pragma_update(None, "synchronous", "NORMAL")?;
                // Immediate: take the write lock now, waiting for it if need be. A deferred transaction would read first, and a
                // commit by another connection before its first write would then fail every document of the batch.
                let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let started = Instant::now();
                let (mut docs, mut bytes) = (0usize, 0usize);
                let mut item = Some(first);
                loop {
                    if let Some(p) = item.take() {
                        bytes += p.charged;
                        job.gate.release(p.charged);
                        match write_doc(&mut tx, &p) {
                            Ok(true) => indexed += 1,
                            Ok(false) => empty += 1,
                            Err(e) => {
                                tracing::debug!(file = %p.key, error = %e, "index failed");
                                failed += 1;
                            }
                        }
                        docs += 1;
                    }
                    let left = BATCH_TIME.saturating_sub(started.elapsed());
                    if docs >= BATCH_DOCS || bytes >= BATCH_BYTES || left.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(left) {
                        Ok(p) => item = Some(p),
                        Err(_) => break,
                    }
                }
                tx.commit()?;
                Ok(())
            })();
            let _ = db.pragma_update(None, "synchronous", "FULL");
            // Whoever is waiting now (a label write, a search) goes first; then the indexer queues like everyone else. It must not
            // wait until *nobody* is waiting: under steady searches that moment never comes.
            FairGuard::unlock_fair(db);
            if let Err(e) = result {
                job.abort.store(true, Ordering::Release);
                fatal = Some(e);
            }
            next = rx.recv().ok();
        }
        match fatal {
            Some(e) => Err(e),
            None => Ok((indexed, empty, failed)),
        }
    }

    /// Drop documents whose file no longer exists, optionally only under `root` and never those in `keep`.
    pub fn prune(&self, root: Option<&str>, keep: Option<&HashSet<String>>) -> Result<usize, SearchError> {
        let rows: Vec<(i64, String)> = {
            let db = self.conn();
            let mut st = db.prepare("SELECT id, path FROM docs")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
        };
        let mut removed = 0;
        for (id, path) in rows {
            if root.is_some_and(|r| !under(&path, r))
                || keep.is_some_and(|k| k.contains(&path))
                || Path::new(&path).exists()
            {
                continue;
            }
            self.delete_doc(id)?;
            removed += 1;
        }
        Ok(removed)
    }

    fn delete_doc(&self, id: i64) -> Result<(), SearchError> {
        let mut db = self.conn();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM chunks WHERE doc_id=?1", [id])?;
        // a label belongs to the document, not to its path: a new file at the same path starts unlabelled (confidential)
        tx.execute("DELETE FROM doc_label WHERE path=(SELECT path FROM docs WHERE id=?1)", [id])?;
        tx.execute("DELETE FROM docs WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove(&self, path: &Path) -> Result<bool, SearchError> {
        let key = expand(path).canonicalize().unwrap_or_else(|_| expand(path)).to_string_lossy().into_owned();
        let id: Option<i64> =
            self.conn().query_row("SELECT id FROM docs WHERE path=?1", [key], |r| r.get(0)).optional()?;
        id.map(|i| self.delete_doc(i)).transpose().map(|o| o.is_some())
    }

    pub fn remove_id(&self, id: i64) -> Result<bool, SearchError> {
        let exists = self.conn().query_row("SELECT 1 FROM docs WHERE id=?1", [id], |_| Ok(())).optional()?.is_some();
        if exists {
            self.delete_doc(id)?;
        }
        Ok(exists)
    }

    pub fn clear(&self) -> Result<(), SearchError> {
        self.conn().execute_batch("DELETE FROM chunks; DELETE FROM docs; DELETE FROM meta; DELETE FROM doc_label;")?;
        Ok(())
    }

    // ---- folders --------------------------------------------------------------------------------------------------------
    pub fn add_folder(&self, path: &Path) -> Result<String, SearchError> {
        let p = expand(path);
        if !p.exists() {
            return Err(SearchError::NotFound(p));
        }
        let key = p.canonicalize()?.to_string_lossy().into_owned();
        self.conn().execute("INSERT OR IGNORE INTO folders(path, added_at) VALUES(?1, ?2)", params![key, now()])?;
        Ok(key)
    }

    pub fn remove_folder(&self, path: &Path, drop_documents: bool) -> Result<usize, SearchError> {
        let key = expand(path).canonicalize().unwrap_or_else(|_| expand(path)).to_string_lossy().into_owned();
        self.conn().execute("DELETE FROM folders WHERE path=?1", [&key])?;
        if !drop_documents {
            return Ok(0);
        }
        let ids: Vec<i64> = {
            let db = self.conn();
            let mut st = db.prepare("SELECT id, path FROM docs")?;
            st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(Result::ok)
                .filter(|(_, p)| under(p, &key))
                .map(|(i, _)| i)
                .collect()
        };
        for id in &ids {
            self.delete_doc(*id)?;
        }
        Ok(ids.len())
    }

    pub fn folders(&self) -> Result<Vec<String>, SearchError> {
        let db = self.conn();
        let mut st = db.prepare("SELECT path FROM folders ORDER BY added_at, path")?;
        Ok(st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// Re-scan every registered folder: picks up changes, additions and deletions.
    pub fn reindex_all(&self, progress: Progress<'_>, force: bool) -> Result<IndexStats, SearchError> {
        let mut total = IndexStats::default();
        let targets: Vec<PathBuf> = self.folders()?.into_iter().map(PathBuf::from).filter(|p| p.exists()).collect();
        for t in &targets {
            total.add(&self.index_path(t, IndexOptions { prune: true, force }, progress)?);
        }
        if targets.is_empty() {
            total.removed += self.prune(None, None)?;
        }
        Ok(total)
    }

    // ---- reading --------------------------------------------------------------------------------------------------------
    pub fn needs_reindex(&self) -> Result<bool, SearchError> {
        let db = self.conn();
        let sig: Option<String> =
            db.query_row("SELECT v FROM meta WHERE k='signature'", [], |r| r.get(0)).optional()?;
        let has_docs = db.query_row("SELECT 1 FROM docs LIMIT 1", [], |_| Ok(())).optional()?.is_some();
        Ok(has_docs && sig.as_deref() != Some(self.settings().index_signature().as_str()))
    }

    pub fn stats(&self) -> Result<StoreStats, SearchError> {
        let db = self.conn();
        let one = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        Ok(StoreStats {
            documents: one("SELECT COUNT(*) FROM docs")?,
            chunks: one("SELECT COUNT(*) FROM chunks")?,
            bytes: one("SELECT COALESCE(SUM(bytes),0) FROM docs")?,
            folders: one("SELECT COUNT(*) FROM folders")?,
        })
    }

    // ---- sensitivity labels ---------------------------------------------------------------------------------------
    /// Label one document (`None` removes its own label so a folder rule or the default applies).
    pub fn set_doc_label(&self, path: &str, label: Option<Sensitivity>) -> Result<(), SearchError> {
        let db = self.conn();
        match label {
            Some(l) => db.execute(
                "INSERT INTO doc_label(path,label) VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET label=excluded.label",
                params![path, l.as_str()],
            )?,
            None => db.execute("DELETE FROM doc_label WHERE path=?1", [path])?,
        };
        Ok(())
    }

    /// Label every document under a folder (`None` removes the rule).
    pub fn set_folder_label(&self, folder: &str, label: Option<Sensitivity>) -> Result<(), SearchError> {
        let folder = folder.trim_end_matches(['/', '\\']);
        let db = self.conn();
        match label {
            Some(l) => db.execute(
                "INSERT INTO folder_label(prefix,label) VALUES(?1,?2) ON CONFLICT(prefix) DO UPDATE SET label=excluded.label",
                params![folder, l.as_str()],
            )?,
            None => db.execute("DELETE FROM folder_label WHERE prefix=?1", [folder])?,
        };
        Ok(())
    }

    /// The label that applies to `path` right now.
    pub fn sensitivity_of(&self, path: &str) -> Result<Sensitivity, SearchError> {
        Ok(sensitivity::classify(&self.conn(), &[path])?.first().copied().unwrap_or_default())
    }

    /// Explicit labels: `(documents, folders)`.
    pub fn labels(&self) -> Result<Labels, SearchError> {
        let db = self.conn();
        let read = |sql: &str| -> Result<Vec<(String, Sensitivity)>, SearchError> {
            let mut st = db.prepare(sql)?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.filter_map(Result::ok).filter_map(|(p, l)| Sensitivity::parse(&l).map(|l| (p, l))).collect())
        };
        Ok((
            read("SELECT path, label FROM doc_label ORDER BY path")?,
            read("SELECT prefix, label FROM folder_label ORDER BY prefix")?,
        ))
    }

    // ---- access lists ---------------------------------------------------------------------------------------------
    /// Restrict a document to the given principals, replacing any earlier list. An empty list hides it from everyone.
    pub fn set_acl(&self, path: &str, principals: &[&str]) -> Result<(), SearchError> {
        let mut db = self.conn();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM doc_acl WHERE path=?1", [path])?;
        for p in principals.iter().filter(|p| !p.is_empty() && !p.contains('\0')) {
            tx.execute("INSERT OR IGNORE INTO doc_acl(path, principal) VALUES(?1, ?2)", params![path, p])?;
        }
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM doc_acl WHERE path=?1)", [path], |r| r.get::<_, bool>(0))? {
            tx.execute("INSERT INTO doc_acl(path, principal) VALUES(?1, ?2)", params![path, acl::NOBODY])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a document's access list (it then follows the policy for unlisted documents).
    pub fn clear_acl(&self, path: &str) -> Result<(), SearchError> {
        self.conn().execute("DELETE FROM doc_acl WHERE path=?1", [path])?;
        Ok(())
    }

    /// Every restricted document with its principals (administrative; not filtered).
    pub fn acl_entries(&self) -> Result<Vec<(String, Vec<String>)>, SearchError> {
        let db = self.conn();
        let mut st = db.prepare("SELECT path, principal FROM doc_acl ORDER BY path, principal")?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (path, principal) = r?;
            let principal = if principal == acl::NOBODY { String::new() } else { principal };
            match out.last_mut() {
                Some((p, v)) if *p == path => {
                    if !principal.is_empty() {
                        v.push(principal);
                    }
                }
                _ => out.push((path, if principal.is_empty() { Vec::new() } else { vec![principal] })),
            }
        }
        Ok(out)
    }

    /// [`documents`](Self::documents) limited to what `access` may see. `documents` itself is administrative and unfiltered.
    pub fn documents_as(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
        access: &Access,
    ) -> Result<(Vec<DocInfo>, i64), SearchError> {
        let like = format!("%{}%", query.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let principals = access.clean();
        let vis = acl::visible_sql(access.policy, 4, principals.len());
        let filter = format!("(lower(d.path) LIKE ?1 ESCAPE '\\' OR lower(d.title) LIKE ?1 ESCAPE '\\') AND {vis}");
        let db = self.conn();
        let mut args: Vec<rusqlite::types::Value> = vec![like.clone().into()];
        args.extend(principals.iter().map(|p| rusqlite::types::Value::from(p.clone())));
        // the count query has no limit/offset, so its principals start at ?2: rebuild the predicate for it
        let count_filter = format!(
            "(lower(d.path) LIKE ?1 ESCAPE '\\' OR lower(d.title) LIKE ?1 ESCAPE '\\') AND {}",
            acl::visible_sql(access.policy, 2, principals.len())
        );
        let total: i64 = db.query_row(
            &format!("SELECT COUNT(*) FROM docs d WHERE {count_filter}"),
            rusqlite::params_from_iter(args),
            |r| r.get(0),
        )?;
        let mut st = db.prepare(&format!(
            "SELECT d.id, d.path, d.title, (SELECT COUNT(*) FROM chunks c WHERE c.doc_id=d.id), d.bytes, d.indexed_at FROM docs d \
             WHERE {filter} ORDER BY d.path LIMIT ?2 OFFSET ?3"
        ))?;
        let mut args: Vec<rusqlite::types::Value> =
            vec![like.into(), (limit.clamp(1, 200) as i64).into(), (offset as i64).into()];
        args.extend(principals.iter().map(|p| rusqlite::types::Value::from(p.clone())));
        let rows = st
            .query_map(rusqlite::params_from_iter(args), |r| {
                let path: String = r.get(1)?;
                Ok(DocInfo {
                    id: r.get(0)?,
                    exists: Path::new(&path).exists(),
                    path,
                    title: r.get(2)?,
                    chunks: r.get(3)?,
                    bytes: r.get(4)?,
                    indexed_at: r.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((rows, total))
    }

    /// Documents whose path or title contains `query` (case-insensitive; `%` and `_` are literal).
    pub fn documents(&self, query: &str, offset: usize, limit: usize) -> Result<(Vec<DocInfo>, i64), SearchError> {
        let like = format!("%{}%", query.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let db = self.conn();
        let total: i64 = db.query_row(
            "SELECT COUNT(*) FROM docs WHERE lower(path) LIKE ?1 ESCAPE '\\' OR lower(title) LIKE ?1 ESCAPE '\\'",
            [&like],
            |r| r.get(0),
        )?;
        let mut st = db.prepare(
            "SELECT d.id, d.path, d.title, (SELECT COUNT(*) FROM chunks c WHERE c.doc_id=d.id), d.bytes, d.indexed_at FROM docs d \
             WHERE lower(d.path) LIKE ?1 ESCAPE '\\' OR lower(d.title) LIKE ?1 ESCAPE '\\' ORDER BY d.path LIMIT ?2 OFFSET ?3",
        )?;
        let rows = st
            .query_map(params![like, limit.clamp(1, 200) as i64, offset as i64], |r| {
                let path: String = r.get(1)?;
                Ok(DocInfo {
                    id: r.get(0)?,
                    exists: Path::new(&path).exists(),
                    path,
                    title: r.get(2)?,
                    chunks: r.get(3)?,
                    bytes: r.get(4)?,
                    indexed_at: r.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((rows, total))
    }

    /// Best passages for `query`. AND first (precision), then OR (recall). Terms are quoted, so user text can never inject
    /// FTS syntax. `group` shows each document once (its best passage); `None` uses the setting.
    pub fn search(&self, query: &str, limit: Option<usize>, group: Option<bool>) -> Result<Vec<Hit>, SearchError> {
        self.search_as(query, limit, group, &Access::anonymous())
    }

    /// Like [`search`](Self::search) for a caller holding `access`: documents the caller may not see are excluded inside the
    /// query, before ranking and before the limit is applied.
    pub fn search_as(
        &self,
        query: &str,
        limit: Option<usize>,
        group: Option<bool>,
        access: &Access,
    ) -> Result<Vec<Hit>, SearchError> {
        self.search_with(query, limit, group, access, true)
    }

    /// The general form. With `fuzzy`, a query word that matches nothing is replaced by the closest words in the index, so a
    /// typo still finds the document; correctly spelled words are never changed. Without it, only exact words match.
    pub fn search_with(
        &self,
        query: &str,
        limit: Option<usize>,
        group: Option<bool>,
        access: &Access,
        fuzzy: bool,
    ) -> Result<Vec<Hit>, SearchError> {
        let cfg = self.settings();
        let limit = limit.filter(|l| *l > 0).unwrap_or(usize::try_from(cfg.result_limit).unwrap_or(10)).clamp(1, 50);
        let group = group.unwrap_or(cfg.group_by_document);
        let terms = query_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        // -1 means the version could not be read: never cached
        let version = self.data_version();
        let key = (version >= 0).then(|| crate::cache::Key::new(query, limit, group, fuzzy, &cfg, access, version));
        if let Some(hits) = key.as_ref().and_then(|k| self.cache.get(k)) {
            return Ok(hits);
        }
        let principals = access.clean();
        let fetch = if group { limit * 6 } else { limit };
        let sql = format!(
            "SELECT d.id, d.title, d.path, c.page, snippet(chunks, 0, '<mark>', '</mark>', ' ... ', {}), bm25(chunks, 1.0, 2.0, 1.0) AS s, c.text \
             FROM chunks c JOIN docs d ON d.id = c.doc_id WHERE chunks MATCH ?1 AND {} ORDER BY s LIMIT ?2",
            cfg.snippet_words,
            acl::visible_sql(access.policy, 3, principals.len())
        );
        let mut rows: Vec<(i64, String, String, i64, String, f64, String)> = Vec::new();
        let clauses = {
            let reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
            self.vocab.clauses(&reader, &terms, fuzzy)
        };
        for joiner in [" AND ", " OR "] {
            let m = clauses.join(joiner);
            let mut args: Vec<rusqlite::types::Value> = vec![m.into(), (fetch as i64).into()];
            args.extend(principals.iter().map(|p| rusqlite::types::Value::from(p.clone())));
            let db = self.conn();
            let mut st = db.prepare_cached(&sql)?;
            rows = st
                .query_map(rusqlite::params_from_iter(args), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                })?
                .collect::<Result<_, _>>()?;
            if !rows.is_empty() {
                break;
            }
            if terms.len() == 1 {
                break;
            }
        }
        let mut seen = HashSet::new();
        let mut hits = Vec::new();
        for (doc_id, title, path, page, snippet, score, text) in rows {
            if group && !seen.insert(doc_id) {
                continue;
            }
            hits.push(Hit {
                title,
                path,
                page,
                snippet,
                text,
                sensitivity: Sensitivity::Confidential,
                score: -score,
                doc_id,
            });
            if hits.len() >= limit {
                break;
            }
        }
        let labels = {
            let db = self.conn();
            let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
            sensitivity::classify(&db, &paths)?
        };
        for (h, l) in hits.iter_mut().zip(labels) {
            h.sensitivity = l;
        }
        if let Some(k) = key {
            self.cache.put(k, &hits);
        }
        Ok(hits)
    }
}

const MAX_WORKERS: usize = 4;
const CHANNEL_DEPTH: usize = 16;
/// Bytes (raw file times three, for the text and its forms) being prepared or waiting for the writer at any moment.
const INFLIGHT_BYTES: usize = 32 << 20;
/// New documents in one run that make it a bulk load.
const BULK_DOCS: usize = 1000;
const BATCH_DOCS: usize = 256;
const BATCH_BYTES: usize = 32 << 20;
const BATCH_TIME: Duration = Duration::from_millis(250);

/// A document read, hashed, extracted and chunked, ready for the writer.
struct Prepared {
    key: String,
    title: String,
    sha: String,
    bytes: i64,
    /// `(page, text, alternative word forms)`
    pieces: Vec<(i64, String, String)>,
    charged: usize,
}

struct IndexJob<'a> {
    files: &'a [PathBuf],
    cfg: &'a Settings,
    max_bytes: u64,
    known: &'a HashMap<String, String>,
    next: AtomicUsize,
    done: AtomicUsize,
    abort: AtomicBool,
    gate: Gate,
    stats: Mutex<IndexStats>,
    seen: Mutex<HashSet<String>>,
    progress: Progress<'a>,
}

impl IndexJob<'_> {
    fn count(&self, f: impl FnOnce(&mut IndexStats)) {
        f(&mut self.stats.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// Bounds the bytes held by documents that are being prepared or are waiting to be written. A document larger than the whole
/// allowance is admitted alone.
struct Gate {
    used: Mutex<usize>,
    cv: Condvar,
    cap: usize,
}

impl Gate {
    fn new(cap: usize) -> Self {
        Self { used: Mutex::new(0), cv: Condvar::new(), cap }
    }

    fn acquire(&self, n: usize) -> usize {
        let n = n.min(self.cap);
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        while *used > 0 && *used + n > self.cap {
            used = self.cv.wait(used).unwrap_or_else(PoisonError::into_inner);
        }
        *used += n;
        n
    }

    fn release(&self, n: usize) {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        *used = used.saturating_sub(n);
        self.cv.notify_all();
    }
}

/// Insert or replace one document inside the open transaction. `Ok(false)` for a document with no passages. A failure rolls
/// back only this document.
fn write_doc(tx: &mut rusqlite::Transaction<'_>, p: &Prepared) -> Result<bool, rusqlite::Error> {
    let sp = tx.savepoint()?;
    let existing: Option<i64> = sp.query_row("SELECT id FROM docs WHERE path=?1", [&p.key], |r| r.get(0)).optional()?;
    let doc_id = if let Some(id) = existing {
        sp.execute("DELETE FROM chunks WHERE doc_id=?1", [id])?;
        sp.execute(
            "UPDATE docs SET title=?1, sha=?2, bytes=?3, indexed_at=?4 WHERE id=?5",
            params![p.title, p.sha, p.bytes, now(), id],
        )?;
        id
    } else {
        sp.execute(
            "INSERT INTO docs(path,title,sha,bytes,indexed_at) VALUES(?1,?2,?3,?4,?5)",
            params![p.key, p.title, p.sha, p.bytes, now()],
        )?;
        sp.last_insert_rowid()
    };
    {
        let mut ins = sp.prepare_cached("INSERT INTO chunks(text,title,alt,doc_id,page) VALUES(?1,?2,?3,?4,?5)")?;
        for (page, text, alt) in &p.pieces {
            ins.execute(params![text, p.title, alt, doc_id, page])?;
        }
    }
    sp.commit()?;
    Ok(!p.pieces.is_empty())
}

#[derive(Debug, thiserror::Error)]
enum IndexError {
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Extract(#[from] ExtractError),
}

fn expand(p: &Path) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix("~/")) {
        Some(rest) => std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map_or_else(|| p.to_path_buf(), |h| PathBuf::from(h).join(rest)),
        None => p.to_path_buf(),
    }
}

#[cfg(all(test, unix))]
mod permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_new_index_is_private_to_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let db = data.join("idx.db");
        let store = LiteStore::open(Some(&db), None).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o700, "directory");
        assert_eq!(mode(&db), 0o600, "database");
        store.stats().unwrap();
        for ext in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{ext}", db.display()));
            if side.exists() {
                assert_eq!(mode(&side), 0o600, "{ext}");
            }
        }
    }
}
