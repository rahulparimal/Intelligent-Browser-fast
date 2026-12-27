#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The batched, parallel indexer: labels stay fast during a run, and a killed process leaves a valid index.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ibos_search::{IndexOptions, IndexStats, LiteStore};

fn write_docs(dir: &Path, n: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        let body: Vec<String> = (0..300).map(|j| format!("word{}", (i * 7 + j * 13) % 997)).collect();
        std::fs::write(dir.join(format!("d{i:05}.txt")), format!("{} marker{i}", body.join(" "))).unwrap();
    }
}

#[test]
fn a_label_write_succeeds_within_a_second_while_indexing() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    write_docs(&docs, 3000);
    let store = Arc::new(LiteStore::open(Some(&t.path().join("i.db")), None).unwrap());
    let runner = {
        let (s, d) = (Arc::clone(&store), docs.clone());
        std::thread::spawn(move || s.index_path(&d, IndexOptions::default(), None).unwrap())
    };
    let mut worst = Duration::ZERO;
    let mut writes = 0;
    while !runner.is_finished() {
        let t0 = Instant::now();
        store.set_doc_label("/x/secret.txt", Some(ibos_search::sensitivity::Sensitivity::Confidential)).unwrap();
        store.set_acl("/x/secret.txt", &["alice"]).unwrap();
        worst = worst.max(t0.elapsed());
        writes += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats = runner.join().unwrap();
    assert_eq!(stats.indexed, 3000);
    assert!(writes > 3, "the indexer finished before the test could write ({writes} writes)");
    assert!(worst < Duration::from_secs(1), "a label write waited {worst:?}");
}

#[test]
fn rescan_and_changes_only_touch_what_changed() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    write_docs(&docs, 50);
    let store = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    assert_eq!(store.index_path(&docs, IndexOptions::default(), None).unwrap().indexed, 50);
    let again = store.index_path(&docs, IndexOptions::default(), None).unwrap();
    assert_eq!((again.indexed, again.unchanged), (0, 50));
    std::fs::write(docs.join("d00003.txt"), "completely different zebra text").unwrap();
    std::fs::remove_file(docs.join("d00004.txt")).unwrap();
    let third = store.index_path(&docs, IndexOptions::default(), None).unwrap();
    assert_eq!((third.indexed, third.unchanged, third.removed), (1, 48, 1));
    assert_eq!(store.search("zebra", None, None).unwrap().len(), 1);
    assert!(
        store.search_with("marker4", None, None, &ibos_search::acl::Access::anonymous(), false).unwrap().is_empty()
    );
}

/// Child half of the crash test: index until killed. Runs only when the parent sets the variable.
#[test]
fn crash_child() {
    let Some(dir) = std::env::var_os("IBOS_CRASH_DIR") else { return };
    let dir = Path::new(&dir);
    let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
    store.index_path(&dir.join("docs"), IndexOptions::default(), None).unwrap();
}

#[test]
fn killing_the_indexer_leaves_a_valid_index_that_the_next_run_completes() {
    if std::env::var_os("IBOS_CRASH_DIR").is_some() {
        return;
    }
    let n = 4000;
    for delay_ms in [60u64, 200, 450] {
        let t = tempfile::tempdir().unwrap();
        write_docs(&t.path().join("docs"), n);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("IBOS_CRASH_DIR", t.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(delay_ms));
        child.kill().unwrap();
        child.wait().unwrap();
        {
            let c = rusqlite::Connection::open(t.path().join("i.db")).unwrap();
            let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
            assert_eq!(ok, "ok", "killed after {delay_ms} ms");
            let docs: i64 = c.query_row("SELECT COUNT(*) FROM docs", [], |r| r.get(0)).unwrap();
            let with_passages: i64 =
                c.query_row("SELECT COUNT(DISTINCT doc_id) FROM chunks", [], |r| r.get(0)).unwrap();
            assert_eq!(docs, with_passages, "a document without its passages after a kill at {delay_ms} ms");
        }
        let store = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
        let stats = store.index_path(&t.path().join("docs"), IndexOptions::default(), None).unwrap();
        assert_eq!(stats.indexed + stats.unchanged, n, "after a kill at {delay_ms} ms: {stats:?}");
        assert_eq!(store.stats().unwrap().documents, n as i64);
        assert_eq!(store.search("marker3999", None, None).unwrap().len(), 1);
    }
}

/// Index `files` small documents on another thread while `load` runs in a loop on `threads` threads. The load only stops when
/// indexing ends, or after `limit`, when the test fails instead of hanging.
fn index_under_load(files: usize, threads: usize, limit: Duration, load: impl Fn(&LiteStore) + Sync) -> IndexStats {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    for i in 0..files {
        std::fs::write(docs.join(format!("n{i}.md")), format!("Note number {i}: budget plans for team {i}.")).unwrap();
    }
    let s = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    let stop = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    load(&s);
                }
            });
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (s, docs) = (&s, &docs);
        scope.spawn(move || tx.send(s.index_path(docs, IndexOptions::default(), None)));
        let result = rx.recv_timeout(limit);
        stop.store(true, Ordering::Relaxed);
        result
    });
    result.expect("indexing did not finish while the index was being read").unwrap()
}

/// The indexer used to wait between batches until nobody wanted the connection, which never happens while enough threads keep
/// reading.
#[test]
fn indexing_finishes_while_many_threads_read_without_a_pause() {
    let st = index_under_load(60, 8, Duration::from_secs(20), |s| {
        s.stats().unwrap();
    });
    assert_eq!((st.indexed, st.failed), (60, 0));
}

/// Another connection is writing when a batch starts, and commits: the batch must wait and then succeed. It used to read first,
/// which left it unable to write after that commit, and every document of the batch was counted as failed.
#[test]
fn no_document_is_lost_when_another_connection_commits_as_a_batch_starts() {
    let t = tempfile::tempdir().unwrap();
    let docs = t.path().join("docs");
    write_docs(&docs, 40);
    let s = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    let other = rusqlite::Connection::open(s.path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE; INSERT INTO meta(k, v) VALUES('other', '1')").unwrap();
    let st = std::thread::scope(|scope| {
        let run = scope.spawn(|| s.index_path(&docs, IndexOptions::default(), None).unwrap());
        std::thread::sleep(Duration::from_millis(700));
        other.execute_batch("COMMIT").unwrap();
        run.join().unwrap()
    });
    assert_eq!((st.indexed, st.failed), (40, 0));
}

/// Storing the word list for the next process is optional work: a typo query must not wait for a writer to do it.
#[test]
fn a_typo_query_does_not_wait_for_a_writer() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("a.md"), "The quarterly budget was approved by finance.").unwrap();
    let s = LiteStore::open(Some(&t.path().join("i.db")), None).unwrap();
    s.index_path(&t.path().join("a.md"), IndexOptions::default(), None).unwrap();
    let writer = rusqlite::Connection::open(s.path()).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let t0 = Instant::now();
    assert_eq!(s.search("budgat", None, None).unwrap().len(), 1);
    assert!(t0.elapsed() < Duration::from_secs(2), "the query waited {:?}", t0.elapsed());
}
