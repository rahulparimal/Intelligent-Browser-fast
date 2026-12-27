//! Regression test for the third critic round (C101): vectors belong to the model that made them.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use ibos_mem::MemoryBudget;
use ibos_retrieval::{EmbedError, Embedder, Mode, Query, Retriever};
use ibos_search::{IndexOptions, LiteStore};

/// Model "A" puts `cat` on axis 0 and `dog` on axis 1; model "B" swaps the axes. Both have 4 dimensions.
#[derive(Clone)]
struct M {
    id: &'static str,
    axis: usize,
    fail: Arc<Mutex<bool>>,
}

impl std::fmt::Debug for M {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("M")
    }
}

impl Embedder for M {
    fn id(&self) -> String {
        self.id.into()
    }
    fn dim(&self) -> usize {
        4
    }
    fn is_local(&self) -> bool {
        true
    }
    fn embed(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if *self.fail.lock().unwrap() {
            return Err(EmbedError::Request("down".into()));
        }
        Ok(t.iter()
            .map(|x| {
                let mut v = vec![0.01; 4];
                if x.contains("cat") {
                    v[self.axis] = 1.0;
                }
                if x.contains("dog") {
                    v[1 - self.axis] = 1.0;
                }
                v
            })
            .collect())
    }
}

fn dense(r: &Retriever, text: &str) -> (Vec<String>, Vec<String>) {
    let mut q = Query::new(text);
    q.mode = Mode::Dense;
    let o = r.search(&q.rerank(false)).unwrap();
    (o.passages.iter().map(|p| p.text.clone()).collect(), o.notes)
}

#[test]
fn c101_vectors_of_another_model_are_not_compared_with_this_models_query_and_a_failed_swap_says_so() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("c.txt"), "the cat sleeps on the warm red sofa all day").unwrap();
    std::fs::write(docs.join("d.txt"), "the dog barks at the postman every morning").unwrap();
    let s = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    let a = M { id: "A", axis: 0, fail: Arc::default() };
    let b = M { id: "B", axis: 1, fail: Arc::default() };
    let mk = |m: &M| Retriever::open(&s, Some(Arc::new(m.clone())), MemoryBudget::new(1 << 24, 1 << 26)).unwrap();
    let ra = mk(&a);
    ra.sync_vectors(None).unwrap();
    let (found, _) = dense(&ra, "cat");
    assert!(found[0].contains("cat"), "{found:?}");
    // B is configured and has not synced: A's vectors say nothing about B's query vector
    let rb = mk(&b);
    let (found, notes) = dense(&rb, "cat");
    assert!(found.is_empty(), "the old model's vectors were used: {found:?}");
    assert!(notes.iter().any(|n| n.contains("another embedding model")), "no note: {notes:?}");
    // the sync of B fails: no vectors, and the search says so (the old model's resident vectors are not used)
    *b.fail.lock().unwrap() = true;
    assert!(rb.sync_vectors(None).is_err());
    *b.fail.lock().unwrap() = false;
    let (found, notes) = dense(&rb, "cat");
    assert!(found.is_empty(), "{found:?}");
    assert!(notes.iter().any(|n| n.contains("no vectors available")), "no note: {notes:?}");
    // the sync succeeds: B finds the cat
    rb.sync_vectors(None).unwrap();
    let (found, notes) = dense(&rb, "cat");
    assert!(found[0].contains("cat"), "{found:?} {notes:?}");
}
