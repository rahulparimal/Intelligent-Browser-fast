//! Regression tests for the second critic round (C54, C55): vectors left over from a deleted passage, and a document that becomes
//! confidential while its vectors are being made.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::many_single_char_names)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use ibos_mem::MemoryBudget;
use ibos_retrieval::{EmbedError, Embedder, Mode, Query, Retriever};
use ibos_search::{IndexOptions, LiteStore, sensitivity::Sensitivity};

type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// An embedder that records every text it is given. `hook` runs once, during the first call (to change things mid-sync).
#[derive(Clone)]
struct E {
    local: bool,
    seen: Arc<Mutex<Vec<String>>>,
    hook: Hook,
}

impl std::fmt::Debug for E {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("E")
    }
}

impl E {
    fn new(local: bool) -> Self {
        Self { local, seen: Arc::default(), hook: Arc::default() }
    }
}

impl Embedder for E {
    fn id(&self) -> String {
        "m".into()
    }
    fn dim(&self) -> usize {
        4
    }
    fn is_local(&self) -> bool {
        self.local
    }
    fn embed(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.seen.lock().unwrap().extend(t.iter().map(|x| (*x).to_string()));
        let hook = self.hook.lock().unwrap().take();
        if let Some(h) = hook {
            h();
        }
        Ok(t.iter().map(|_| vec![1.0, 0.5, 0.5, 0.25]).collect())
    }
}

fn open(d: &Path, e: &E) -> (LiteStore, Retriever) {
    let s = LiteStore::open(Some(&d.join("i.db")), None).unwrap();
    let r = Retriever::open(&s, Some(Arc::new(e.clone())), MemoryBudget::new(1 << 24, 1 << 26)).unwrap();
    (s, r)
}

fn q(t: &str, mode: Mode) -> Query {
    let mut q = Query::new(t);
    q.mode = mode;
    q
}

#[test]
fn a_restricted_passage_never_comes_back_through_a_vector_left_by_a_deleted_one() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    // index in a fixed order: secret first, pad, then public (the last passage, so its row id is freed first)
    let e = E::new(true);
    let (s, r) = open(t.path(), &e);
    for (n, x) in [
        ("secret.txt", "salary table draft"),
        ("pad.txt", "canteen menu soup"),
        ("public.txt", "opening hours of the shop"),
    ] {
        std::fs::write(docs.join(n), x).unwrap();
        s.index_path(&docs, IndexOptions::default(), None).unwrap();
    }
    let sec = docs.canonicalize().unwrap().join("secret.txt").to_string_lossy().into_owned();
    r.set_acl(&sec, &["hr"]).unwrap();
    r.sync_vectors(None).unwrap();
    // delete the public document and edit the secret one, without syncing vectors in between
    std::fs::remove_file(docs.join("public.txt")).unwrap();
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    std::fs::write(docs.join("secret.txt"), "salary of the CEO is 900000 CANARY").unwrap();
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    for mode in [Mode::Dense, Mode::Hybrid, Mode::Lexical] {
        let o = r.search(&q("hours", mode)).unwrap();
        assert!(
            o.passages.iter().all(|p| !p.text.contains("CANARY") && !p.path.ends_with("secret.txt")),
            "{mode:?} gave an anonymous caller the restricted passage: {:?}",
            o.passages.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
    }
    // the person the list names still sees it
    let o = r.search(&q("salary", Mode::Hybrid).principals(["hr"])).unwrap();
    assert!(o.passages.iter().any(|p| p.text.contains("CANARY")));
    // and the stale vector is gone from the table, not only hidden
    r.sync_vectors(None).unwrap();
    let o = r.search(&q("hours", Mode::Dense)).unwrap();
    assert!(o.passages.iter().all(|p| !p.text.contains("CANARY")));
}

#[test]
fn an_access_list_set_after_the_index_applies_at_the_next_search_with_vectors_already_loaded() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "quarterly bonus plan details").unwrap();
    let e = E::new(true);
    let (s, r) = open(t.path(), &e);
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    r.sync_vectors(None).unwrap();
    assert!(!r.search(&q("bonus", Mode::Dense)).unwrap().passages.is_empty());
    let p = docs.canonicalize().unwrap().join("a.txt").to_string_lossy().into_owned();
    r.set_acl(&p, &["hr"]).unwrap();
    assert!(r.search(&q("bonus", Mode::Dense)).unwrap().passages.is_empty());
    assert!(r.search(&q("bonus", Mode::Hybrid)).unwrap().passages.is_empty());
}

fn many_docs(docs: &Path) {
    std::fs::create_dir_all(docs).unwrap();
    for i in 0..600 {
        std::fs::write(
            docs.join(format!("d{i:04}.txt")),
            format!("ordinary document number {i} {}", if i == 599 { "CANARYSECRET merger" } else { "" }),
        )
        .unwrap();
    }
}

#[test]
fn a_document_that_becomes_confidential_during_a_sync_is_not_sent_to_a_hosted_embedder() {
    for how in ["relabel", "new-doc"] {
        let t = tempfile::tempdir().unwrap();
        let docs = t.path().join("docs");
        many_docs(&docs);
        let e = E::new(false);
        let (s, r) = open(t.path(), &e);
        s.index_path(&docs, IndexOptions::default(), None).unwrap();
        let root = docs.canonicalize().unwrap();
        for i in 0..600 {
            s.set_doc_label(&root.join(format!("d{i:04}.txt")).to_string_lossy(), Some(Sensitivity::HostedAllowed))
                .unwrap();
        }
        let s = Arc::new(s);
        let (s2, d2, r2) = (s.clone(), docs.clone(), root.clone());
        *e.hook.lock().unwrap() = Some(Box::new(move || {
            if how == "relabel" {
                s2.set_doc_label(&r2.join("d0599.txt").to_string_lossy(), Some(Sensitivity::Confidential)).unwrap();
            } else {
                std::fs::write(d2.join("znew.txt"), "brand new unlabelled NEWCANARY plan").unwrap();
                s2.index_path(&d2, IndexOptions::default(), None).unwrap();
            }
        }));
        r.sync_vectors(None).unwrap();
        let seen = e.seen.lock().unwrap().join("\n");
        let needle = if how == "relabel" { "CANARYSECRET" } else { "NEWCANARY" };
        assert!(!seen.contains(needle), "{how}: confidential text reached the hosted embedder");
        // other documents were embedded as usual
        assert!(seen.contains("ordinary document number 5"), "{how}");
    }
}

#[test]
fn a_hosted_embedder_keeps_no_vector_of_a_document_relabelled_while_its_batch_was_in_flight() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "plan alpha with details").unwrap();
    let e = E::new(false);
    let (s, r) = open(t.path(), &e);
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    let p = docs.canonicalize().unwrap().join("a.txt").to_string_lossy().into_owned();
    s.set_doc_label(&p, Some(Sensitivity::HostedAllowed)).unwrap();
    let s = Arc::new(s);
    let (s2, p2) = (s.clone(), p.clone());
    *e.hook.lock().unwrap() = Some(Box::new(move || {
        s2.set_doc_label(&p2, Some(Sensitivity::Confidential)).unwrap();
    }));
    r.sync_vectors(None).unwrap();
    assert_eq!(r.vector_count().unwrap(), 0, "the document was confidential before the vector was stored");
}
