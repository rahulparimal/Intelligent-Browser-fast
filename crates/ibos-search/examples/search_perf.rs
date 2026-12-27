//! Indexing and query latency on a Zipf corpus (Performance design steps 10 and 11).
//! `cargo run --release -p ibos-search --example search_perf -- [documents] [--keep DIR]`
//! With `--query-only DIR` it opens an existing index in a new process and times the first typo query.
#![allow(
    clippy::many_single_char_names,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss
)]

use std::path::Path;
use std::time::Instant;

use ibos_search::acl::Access;
use ibos_search::{IndexOptions, LiteStore};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }
}

const SYL: &[&str] =
    &["ba", "ko", "ri", "tu", "sen", "mal", "dor", "vi", "qua", "lex", "nor", "pel", "zan", "hu", "fro", "gri"];

fn vocab(n: usize) -> Vec<String> {
    (0..n).map(|i| (0..4).map(|d| SYL[(i >> (4 * d)) % 16]).collect::<String>()).collect()
}

fn rss_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
        .unwrap_or(0)
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

fn typo(w: &str, rng: &mut Rng) -> String {
    let mut c: Vec<char> = w.chars().collect();
    let i = 1 + (rng.next() as usize) % (c.len() - 2);
    c.swap(i, i + 1);
    c.into_iter().collect()
}

fn timed(store: &LiteStore, qs: &[String]) -> (f64, f64, f64) {
    let mut t: Vec<f64> = qs
        .iter()
        .map(|q| {
            let s = Instant::now();
            store.search_with(q, Some(10), None, &Access::anonymous(), true).unwrap();
            s.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    (pct(&mut t, 0.5), pct(&mut t, 0.95), pct(&mut t, 0.99))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--query-only") {
        let dir = Path::new(&args[i + 1]);
        let store = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
        let q = std::fs::read_to_string(dir.join("typo.txt")).unwrap();
        let s = Instant::now();
        let hits = store.search_with(q.trim(), Some(10), None, &Access::anonymous(), true).unwrap();
        println!(
            "first typo query in a new process: {:.1} ms ({} hits)",
            s.elapsed().as_secs_f64() * 1000.0,
            hits.len()
        );
        return;
    }
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let qonly = args.iter().position(|a| a == "--queries-only").map(|i| args[i + 1].clone());
    let keep = qonly.clone().or_else(|| args.iter().position(|a| a == "--keep").map(|i| args[i + 1].clone()));
    let tmp = tempfile::tempdir().unwrap();
    let root = keep.as_ref().map_or_else(|| tmp.path().to_path_buf(), std::path::PathBuf::from);
    std::fs::create_dir_all(&root).unwrap();
    let docs = root.join("c");
    std::fs::create_dir_all(&docs).unwrap();
    let words = vocab(60_000);
    let h: f64 = (1..=words.len()).map(|r| 1.0 / r as f64).sum();
    let mut rng = Rng(42);
    // precompute cumulative table for speed
    let mut cum = Vec::with_capacity(words.len());
    let mut acc = 0.0;
    for r in 1..=words.len() {
        acc += 1.0 / r as f64;
        cum.push(acc);
    }
    let draw = |rng: &mut Rng| cum.partition_point(|c| *c < rng.unit() * h).min(words.len() - 1);
    for i in (0..n).filter(|_| qonly.is_none()) {
        let body: Vec<&str> = (0..380).map(|_| words[draw(&mut rng)].as_str()).collect();
        std::fs::write(docs.join(format!("d{i:06}.txt")), body.join(" ")).unwrap();
    }
    let store = LiteStore::open(Some(&root.join("i.db")), None).unwrap();
    if qonly.is_none() {
        let t = Instant::now();
        let st = store.index_path(&docs, IndexOptions::default(), None).unwrap();
        let e = t.elapsed().as_secs_f64();
        let stats = store.stats().unwrap();
        println!(
            "index: {} docs, {} passages in {e:.2} s = {:.0} docs/s; peak RSS {:.1} MB",
            st.indexed,
            stats.chunks,
            st.indexed as f64 / e,
            rss_kb("VmHWM:") as f64 / 1024.0
        );
        let t = Instant::now();
        store.index_path(&docs, IndexOptions::default(), None).unwrap();
        println!("unchanged rescan: {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    }
    let mut qrng = Rng(7);
    let mut mk = |k: usize, lo: usize, hi: usize, bad: bool| -> Vec<String> {
        (0..200)
            .map(|_| {
                (0..k)
                    .map(|j| {
                        let w = &words[lo + (qrng.next() as usize) % (hi - lo)];
                        if bad && j == 0 { typo(w, &mut qrng) } else { w.clone() }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    };
    let groups = [
        ("three common words", mk(3, 0, 30, false)),
        ("two mid words", mk(2, 300, 3000, false)),
        ("rare words", mk(2, 20_000, 59_000, false)),
        ("one typo", mk(2, 300, 20_000, true)),
    ];
    let first = groups[3].1[0].clone();
    std::fs::write(root.join("typo.txt"), &first).unwrap();
    let store = if std::env::var_os("REOPEN").is_some() {
        drop(store);
        LiteStore::open(Some(&root.join("i.db")), None).unwrap()
    } else {
        store
    };
    for (name, qs) in &groups {
        let (a, b, c) = timed(&store, qs);
        println!("{name:20} p50 {a:6.2}  p95 {b:6.2}  p99 {c:6.2} ms");
    }
    let repeat = vec![groups[0].1[0].clone(); 200];
    let (a, b, c) = timed(&store, &repeat);
    println!("{:20} p50 {a:6.3}  p95 {b:6.3}  p99 {c:6.3} ms", "repeated query");
    // a label write while an index runs is measured by the tests, not here
    if keep.is_some() {
        println!("kept at {}", root.display());
    }
}
