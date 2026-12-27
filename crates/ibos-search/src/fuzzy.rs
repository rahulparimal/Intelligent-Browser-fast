//! Typo tolerance: a query word that matches nothing is replaced by the nearest words that are in the index.
//!
//! Only words with no match at all are touched, so correctly spelled queries behave exactly as before. A word of 5 to 7 letters may
//! be one letter off, a longer one two; shorter words are left alone (too many false matches). Up to three candidates are
//! used, the most frequent first. The index's vocabulary (`fts5vocab`) is read once into memory, grouped by length, and rebuilt
//! when another connection (the indexer) commits, which `PRAGMA data_version` reports.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use rusqlite::Connection;

/// Create the vocabulary view over the passages table. Safe to call repeatedly.
pub const VOCAB_SCHEMA: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS chunks_vocab USING fts5vocab(chunks, 'row');";

/// Edit distance, giving up (returning `max + 1`) once it must exceed `max`.
pub fn edit_distance(a: &str, b: &str, max: usize) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return max + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        if cur.iter().all(|d| *d > max) {
            return max + 1;
        }
        prev = cur;
    }
    prev[b.len()]
}

#[derive(Debug)]
struct Vocab {
    version: i64,
    by_len: HashMap<usize, Vec<(String, i64)>>,
}

/// In-memory copy of the index's words. One per connection that searches.
#[derive(Debug, Default)]
pub struct VocabCache(Mutex<Option<Vocab>>);

fn quote(term: &str) -> String {
    format!("\"{}\"", term.replace('"', ""))
}

/// Does the index contain at least one passage matching this (already quoted) term?
fn term_matches(db: &Connection, quoted: &str) -> bool {
    db.query_row("SELECT 1 FROM chunks WHERE chunks MATCH ?1 LIMIT 1", [quoted], |_| Ok(())).is_ok()
}

impl VocabCache {
    /// Up to three indexed words close to `term` (see the module note).
    pub fn nearest(&self, db: &Connection, term: &str) -> Vec<String> {
        let len = term.chars().count();
        let max = match len {
            0..=4 => return Vec::new(),
            5..=7 => 1,
            _ => 2,
        };
        let version: i64 = db.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap_or(-1);
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.as_ref().is_none_or(|v| v.version != version) {
            let mut by_len: HashMap<usize, Vec<(String, i64)>> = HashMap::new();
            if let Ok(mut st) = db.prepare("SELECT term, doc FROM chunks_vocab")
                && let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            {
                for (w, docs) in rows.flatten() {
                    by_len.entry(w.chars().count()).or_default().push((w, docs));
                }
            }
            *cache = Some(Vocab { version, by_len });
        }
        let Some(vocab) = cache.as_ref() else { return Vec::new() };
        let mut found: Vec<(usize, i64, &str)> = Vec::new();
        for l in len.saturating_sub(max)..=len + max {
            for (cand, docs) in vocab.by_len.get(&l).into_iter().flatten() {
                let d = edit_distance(term, cand, max);
                if d <= max {
                    found.push((d, -docs, cand));
                }
            }
        }
        found.sort_unstable();
        found.into_iter().take(3).map(|f| f.2.to_owned()).collect()
    }

    /// One FTS5 clause per query term, quoted so user text can never inject FTS syntax. With `fuzzy`, a term that matches nothing
    /// becomes `("near1" OR "near2" ...)` when the index has close words.
    pub fn clauses(&self, db: &Connection, terms: &[String], fuzzy: bool) -> Vec<String> {
        terms
            .iter()
            .map(|t| {
                let quoted = quote(t);
                if !fuzzy || term_matches(db, &quoted) {
                    return quoted;
                }
                let near = self.nearest(db, t);
                if near.is_empty() {
                    quoted
                } else {
                    format!("({})", near.iter().map(|n| quote(n)).collect::<Vec<_>>().join(" OR "))
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::edit_distance;

    #[test]
    fn edit_distance_counts_insertions_deletions_and_substitutions() {
        assert_eq!(edit_distance("invoice", "invoise", 2), 1);
        assert_eq!(edit_distance("payment", "paymnt", 2), 1);
        assert_eq!(edit_distance("abc", "xyz", 1), 2);
        assert_eq!(edit_distance("a", "abcdef", 2), 3);
    }
}
