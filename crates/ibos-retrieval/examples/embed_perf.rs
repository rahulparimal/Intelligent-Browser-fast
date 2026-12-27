//! Embedding time and peak memory (Performance design, step 12), in separate processes so the peak is the sync alone.
//! `embed_perf prepare DIR [docs]` builds an index (default 12,000 documents = 60,000 passages);
//! `embed_perf sync DIR` embeds everything; `embed_perf edit DIR` changes one paragraph of one document and syncs again.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout, clippy::cast_precision_loss)]

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use ibos_mem::MemoryBudget;
use ibos_retrieval::{HashingEmbedder, Retriever};
use ibos_search::{IndexOptions, LiteStore};

fn doc(i: usize, edited: bool) -> String {
    (0..5)
        .map(|p| {
            let tag = if edited && p == 2 { "EDITED" } else { "plain" };
            format!(
                "Section {p} {tag} of document {i}: {}",
                format!("alpha{} beta{} gamma{i} delta ", p, i % 97).repeat(30)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn rss(key: &str) -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
        / 1024.0
}

fn sync(dir: &Path) {
    let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
    let r =
        Retriever::open(&store, Some(Arc::new(HashingEmbedder::default())), MemoryBudget::new(256 << 20, 512 << 20))
            .unwrap();
    let t = Instant::now();
    let s = r.sync_vectors(None).unwrap();
    println!("sync: {s:?} in {:.2} s; peak RSS {:.1} MB", t.elapsed().as_secs_f64(), rss("VmHWM:"));
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[2]);
    match a[1].as_str() {
        "prepare" => {
            let n: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(12_000);
            std::fs::create_dir_all(dir.join("docs")).unwrap();
            for i in 0..n {
                std::fs::write(dir.join("docs").join(format!("d{i:06}.txt")), doc(i, false)).unwrap();
            }
            let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
            store.index_path(&dir.join("docs"), IndexOptions::default(), None).unwrap();
            println!("prepared {:?}", store.stats().unwrap());
        }
        "sync" => sync(dir),
        "edit" => {
            std::fs::write(dir.join("docs").join("d000000.txt"), doc(0, true)).unwrap();
            let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
            store.index_path(&dir.join("docs"), IndexOptions::default(), None).unwrap();
            drop(store);
            sync(dir);
        }
        other => panic!("unknown command {other}"),
    }
}
