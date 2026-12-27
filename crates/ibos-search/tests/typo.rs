#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The stored word list for typo tolerance: reused by a new process, and refreshed when another program changes the index.

use ibos_search::acl::Access;
use ibos_search::{IndexOptions, LiteStore};

fn typo_hits(s: &LiteStore, q: &str) -> usize {
    s.search_with(q, None, None, &Access::anonymous(), true).unwrap().len()
}

#[test]
fn the_word_list_is_stored_once_and_reused_by_a_new_process() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "the quarterly budget was approved by finance").unwrap();
    let db = t.path().join("i.db");
    {
        let s = LiteStore::open(Some(&db), None).unwrap();
        s.index_path(&docs, IndexOptions::default(), None).unwrap();
        assert_eq!(typo_hits(&s, "budgat"), 1);
    }
    let raw = rusqlite::Connection::open(&db).unwrap();
    let rows: i64 = raw.query_row("SELECT COUNT(*) FROM vocab_cache", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 1);
    let state: Vec<u8> = raw.query_row("SELECT state FROM vocab_cache", [], |r| r.get(0)).unwrap();
    assert!(!state.is_empty(), "the FTS5 structure record is what tags the word list");
    drop(raw);
    let s = LiteStore::open(Some(&db), None).unwrap();
    assert_eq!(typo_hits(&s, "budgat"), 1, "a new process answers from the stored list");
}

#[test]
fn an_index_changed_by_another_program_is_noticed() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "the quarterly budget was approved").unwrap();
    let s = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    assert_eq!(typo_hits(&s, "zeppelin"), 0);
    assert_eq!(typo_hits(&s, "budgat"), 1);
    // what the Python indexer does: its own connection, its own transaction
    let other = rusqlite::Connection::open(t.path().join("i.db")).unwrap();
    other.execute("INSERT INTO docs(path,title,sha) VALUES('/p/z.txt','z','x')", []).unwrap();
    let id = other.last_insert_rowid();
    other
        .execute("INSERT INTO chunks(text,title,alt,doc_id,page) VALUES('a big zeppelin hangar','z','',?1,1)", [id])
        .unwrap();
    drop(other);
    assert_eq!(typo_hits(&s, "zeppelen"), 1, "the new word is found despite the typo");
}
