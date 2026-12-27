//! Vectors are reused by model and full content hash, never across the confidentiality boundary.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use ibos_mem::MemoryBudget;
use ibos_retrieval::{EmbedError, Embedder, Retriever};
use ibos_search::sensitivity::Sensitivity;
use ibos_search::{IndexOptions, LiteStore};

#[derive(Debug, Clone)]
struct Counting {
    id: &'static str,
    local: bool,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Counting {
    fn new(id: &'static str, local: bool) -> Self {
        Self { id, local, seen: Arc::default() }
    }
}

impl Embedder for Counting {
    fn id(&self) -> String {
        self.id.into()
    }

    fn dim(&self) -> usize {
        4
    }

    fn is_local(&self) -> bool {
        self.local
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.seen.lock().unwrap().extend(texts.iter().map(|t| (*t).to_owned()));
        Ok(texts.iter().map(|t| vec![1.0, t.len() as f32 % 7.0, 0.5, 0.25]).collect())
    }
}

fn paragraphs(tag: &str, changed: Option<usize>) -> String {
    (0..8)
        .map(|i| {
            let word = if changed == Some(i) { "EDITED" } else { tag };
            format!("Paragraph {i} {word}: {}", format!("lorem{i} ipsum dolor sit amet ").repeat(22))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn open(dir: &Path, e: &Counting) -> (LiteStore, Retriever) {
    let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
    let r = Retriever::open(&store, Some(Arc::new(e.clone())), MemoryBudget::new(1 << 24, 1 << 26)).unwrap();
    (store, r)
}

#[test]
fn editing_one_paragraph_embeds_only_that_passage() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), paragraphs("same", None)).unwrap();
    // a second document keeps the row ids of the first from being reused when it is re-indexed
    std::fs::write(docs.join("b.txt"), paragraphs("other", None)).unwrap();
    let e = Counting::new("local-model", true);
    let (store, r) = open(t.path(), &e);
    store.index_path(&docs, IndexOptions::default(), None).unwrap();
    let first = r.sync_vectors(None).unwrap();
    assert_eq!(first.embedded, 16, "{first:?}");

    std::fs::write(docs.join("a.txt"), paragraphs("same", Some(3))).unwrap();
    store.index_path(&docs, IndexOptions::default(), None).unwrap();
    let before = e.seen.lock().unwrap().len();
    let second = r.sync_vectors(None).unwrap();
    // Only the edited passage is embedded. The other seven of the edited document are either copied by hash (when they got new row
    // ids) or kept in place (when the indexer, which works in parallel, gave the document the highest ids and SQLite handed the same
    // ids out again): both leave the embedder idle, so the split between the two is not part of the promise.
    assert_eq!((second.embedded, second.reused + second.kept), (1, 15), "{second:?}");
    assert_eq!(e.seen.lock().unwrap().len() - before, 1);
    assert_eq!(r.vector_count().unwrap(), 16, "the old row ids are gone");
    let third = r.sync_vectors(None).unwrap();
    assert_eq!((third.embedded, third.reused, third.removed), (0, 0, 0), "{third:?}");
}

#[test]
fn a_different_model_never_reuses_vectors() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), paragraphs("same", None)).unwrap();
    let (store, r) = open(t.path(), &Counting::new("model-one", true));
    store.index_path(&docs, IndexOptions::default(), None).unwrap();
    r.sync_vectors(None).unwrap();
    let two = Counting::new("model-two", true);
    let (_, r2) = open(t.path(), &two);
    let s = r2.sync_vectors(None).unwrap();
    assert_eq!((s.embedded, s.reused), (8, 0), "{s:?}");
}

#[test]
fn identical_text_in_a_confidential_document_never_reaches_a_remote_embedder_or_keeps_a_vector() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    let text = "The shared clause says payment is due in thirty days after delivery of the goods to the buyer.";
    std::fs::write(docs.join("public.txt"), text).unwrap();
    std::fs::write(docs.join("secret.txt"), text).unwrap();
    let remote = Counting::new("hosted-model", false);
    let (store, r) = open(t.path(), &remote);
    store.index_path(&docs, IndexOptions::default(), None).unwrap();
    store.set_doc_label(&docs.join("public.txt").to_string_lossy(), Some(Sensitivity::HostedAllowed)).unwrap();
    let s = r.sync_vectors(None).unwrap();
    assert_eq!((s.embedded, s.skipped_confidential), (1, 1), "{s:?}");
    assert_eq!(remote.seen.lock().unwrap().len(), 1);
    assert_eq!(r.vector_count().unwrap(), 1, "the confidential copy has no vector");

    // releasing the second copy later reuses the first vector: nothing more is sent
    store.set_doc_label(&docs.join("secret.txt").to_string_lossy(), Some(Sensitivity::HostedAllowed)).unwrap();
    let s = r.sync_vectors(None).unwrap();
    assert_eq!((s.embedded, s.reused), (0, 1), "{s:?}");
    assert_eq!(remote.seen.lock().unwrap().len(), 1);

    // making it confidential again drops its vector
    store.set_doc_label(&docs.join("secret.txt").to_string_lossy(), Some(Sensitivity::Confidential)).unwrap();
    r.sync_vectors(None).unwrap();
    assert_eq!(r.vector_count().unwrap(), 1);
}
