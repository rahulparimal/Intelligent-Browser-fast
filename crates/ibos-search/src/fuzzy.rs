//! Typo tolerance: a query word that matches nothing is replaced by the nearest words that are in the index.
//!
//! Only words with no match at all are touched, so correctly spelled queries behave exactly as before. A word of 5 to 7 letters may
//! be one letter off, a longer one two; shorter words are left alone (too many false matches). Up to three candidates are
//! used, the most frequent first. The index's vocabulary (`fts5vocab`) is kept in memory, grouped by length, and also stored as one
//! row in the index file, tagged with the FTS5 structure record, which changes with every write by any process. A new process loads
//! the row instead of scanning the vocabulary, and a change made by another program (the Python indexer) is noticed.

use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::Connection;

/// Create the vocabulary view over the passages table and the table that keeps the word list between processes. Safe to call
/// repeatedly.
pub const VOCAB_SCHEMA: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS chunks_vocab USING fts5vocab(chunks, 'row');
     CREATE TABLE IF NOT EXISTS vocab_cache(k INTEGER PRIMARY KEY, state BLOB NOT NULL, words BLOB NOT NULL);";

/// Longest word the bit-parallel distance handles (one machine word).
const MAX_BITS: usize = 64;

/// Edit distance, exact up to `max`; anything larger comes back as `max + 1` (or a little more: callers only compare with `max`).
///
/// ASCII words of up to 64 letters use Myers' bit-parallel algorithm; anything else uses the plain dynamic programme. Both
/// return the same value.
pub fn edit_distance(a: &str, b: &str, max: usize) -> usize {
    if a.len().abs_diff(b.len()) > max && a.is_ascii() && b.is_ascii() {
        return max + 1;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.is_ascii() && long.is_ascii() && short.len() <= MAX_BITS && !short.is_empty() {
        return Pattern::new(short.as_bytes()).distance(long.as_bytes()).min(max + 1);
    }
    edit_distance_scalar(a, b, max)
}

/// The reference implementation: one row of the dynamic programme at a time, over characters.
pub fn edit_distance_scalar(a: &str, b: &str, max: usize) -> usize {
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

/// Myers' bit-vector edit distance (Hyyrö's form) of a fixed pattern of 1 to 64 bytes against many texts.
struct Pattern {
    peq: [u64; 256],
    len: usize,
}

impl Pattern {
    fn new(p: &[u8]) -> Self {
        let mut peq = [0u64; 256];
        for (i, c) in p.iter().enumerate() {
            peq[usize::from(*c)] |= 1 << i;
        }
        Self { peq, len: p.len() }
    }

    fn distance(&self, text: &[u8]) -> usize {
        let high = 1u64 << (self.len - 1);
        let (mut pv, mut mv, mut score) = (!0u64, 0u64, self.len);
        for c in text {
            let eq = self.peq[usize::from(*c)];
            let xv = eq | mv;
            let xh = (eq & pv).wrapping_add(pv) ^ pv | eq;
            let mut ph = mv | !(xh | pv);
            let mut mh = pv & xh;
            if ph & high != 0 {
                score += 1;
            } else if mh & high != 0 {
                score -= 1;
            }
            ph = (ph << 1) | 1;
            mh <<= 1;
            pv = mh | !(xv | ph);
            mv = ph & xv;
        }
        score
    }
}

/// Words of one length, ASCII, stored back to back.
#[derive(Debug, Default)]
struct Group {
    len: usize,
    words: Vec<u8>,
    docs: Vec<u32>,
}

/// The index's words. ASCII words of up to 64 letters sit in flat per-length groups; the rest (rare) are kept as strings.
#[derive(Debug, Default)]
struct Vocab {
    state: Vec<u8>,
    groups: Vec<Group>,
    other: Vec<(String, u32)>,
}

const MAGIC: &[u8; 4] = b"IV01";

impl Vocab {
    fn from_terms(state: Vec<u8>, terms: impl Iterator<Item = (String, i64)>) -> Self {
        let mut v = Self { state, groups: Vec::new(), other: Vec::new() };
        for (w, docs) in terms {
            let docs = u32::try_from(docs.max(0)).unwrap_or(u32::MAX);
            if w.is_ascii() && !w.is_empty() && w.len() <= MAX_BITS {
                let at = match v.groups.binary_search_by_key(&w.len(), |g| g.len) {
                    Ok(i) => i,
                    Err(i) => {
                        v.groups.insert(i, Group { len: w.len(), ..Group::default() });
                        i
                    }
                };
                v.groups[at].words.extend_from_slice(w.as_bytes());
                v.groups[at].docs.push(docs);
            } else {
                v.other.push((w, docs));
            }
        }
        v
    }

    fn encode(&self) -> Vec<u8> {
        let put =
            |out: &mut Vec<u8>, n: usize| out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes());
        let mut out = MAGIC.to_vec();
        put(&mut out, self.groups.len());
        for g in &self.groups {
            put(&mut out, g.len);
            put(&mut out, g.docs.len());
            out.extend_from_slice(&g.words);
            for d in &g.docs {
                out.extend_from_slice(&d.to_le_bytes());
            }
        }
        put(&mut out, self.other.len());
        for (w, d) in &self.other {
            put(&mut out, w.len());
            out.extend_from_slice(w.as_bytes());
            out.extend_from_slice(&d.to_le_bytes());
        }
        out
    }

    /// `None` if the bytes are not a word list written by [`encode`](Self::encode) (a stale or damaged row is simply rebuilt).
    fn decode(state: Vec<u8>, bytes: &[u8]) -> Option<Self> {
        struct Cur<'a>(&'a [u8]);
        impl<'a> Cur<'a> {
            fn take(&mut self, n: usize) -> Option<&'a [u8]> {
                let (head, rest) = self.0.split_at_checked(n)?;
                self.0 = rest;
                Some(head)
            }
            fn u32(&mut self) -> Option<u32> {
                Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
            }
        }
        let mut cur = Cur(bytes);
        if cur.take(4)? != MAGIC {
            return None;
        }
        let mut vocab = Self { state, groups: Vec::new(), other: Vec::new() };
        for _ in 0..cur.u32()? {
            let len = usize::try_from(cur.u32()?).ok()?;
            let n = usize::try_from(cur.u32()?).ok()?;
            if len == 0 || len > MAX_BITS {
                return None;
            }
            let words = cur.take(len.checked_mul(n)?)?.to_vec();
            let docs = cur.take(n.checked_mul(4)?)?.as_chunks::<4>().0.iter().map(|d| u32::from_le_bytes(*d)).collect();
            vocab.groups.push(Group { len, words, docs });
        }
        for _ in 0..cur.u32()? {
            let n = usize::try_from(cur.u32()?).ok()?;
            let w = String::from_utf8(cur.take(n)?.to_vec()).ok()?;
            vocab.other.push((w, cur.u32()?));
        }
        cur.0.is_empty().then_some(vocab)
    }

    /// Up to three words within `max` edits of `term`: fewest edits first, then most documents, then alphabetical.
    fn nearest(&self, term: &str, max: usize) -> Vec<String> {
        let len = term.chars().count();
        let mut found: Vec<(usize, i64, String)> = Vec::new();
        let fast = term.is_ascii() && len <= MAX_BITS;
        let pattern = fast.then(|| Pattern::new(term.as_bytes()));
        for g in &self.groups {
            if g.len.abs_diff(len) > max {
                continue;
            }
            for (i, w) in g.words.chunks_exact(g.len).enumerate() {
                let d = match &pattern {
                    Some(p) => p.distance(w),
                    None => edit_distance_scalar(term, std::str::from_utf8(w).unwrap_or(""), max),
                };
                if d <= max {
                    found.push((d, -i64::from(g.docs[i]), String::from_utf8_lossy(w).into_owned()));
                }
            }
        }
        for (w, docs) in &self.other {
            if w.chars().count().abs_diff(len) <= max {
                let d = edit_distance(term, w, max);
                if d <= max {
                    found.push((d, -i64::from(*docs), w.clone()));
                }
            }
        }
        found.sort_unstable();
        found.into_iter().take(3).map(|f| f.2).collect()
    }
}

/// Changes whenever the passages index changes, whichever process changed it: the FTS5 structure record lists the segments and
/// counts every write. Empty if it cannot be read.
fn index_state(db: &Connection) -> Vec<u8> {
    db.query_row("SELECT block FROM chunks_data WHERE id = 10", [], |r| r.get::<_, Vec<u8>>(0)).unwrap_or_default()
}

/// In-memory copy of the index's words. One per connection that searches.
#[derive(Debug, Default)]
pub struct VocabCache(Mutex<Option<Arc<Vocab>>>);

fn quote(term: &str) -> String {
    format!("\"{}\"", term.replace('"', ""))
}

/// Does the index contain at least one passage matching this (already quoted) term?
fn term_matches(db: &Connection, quoted: &str) -> bool {
    db.query_row("SELECT 1 FROM chunks WHERE chunks MATCH ?1 LIMIT 1", [quoted], |_| Ok(())).is_ok()
}

impl VocabCache {
    /// The word list for the index as it is now: from memory, else from the row stored in the index file, else read from the
    /// vocabulary view (and stored, if the file is not busy).
    fn current(&self, db: &Connection) -> Arc<Vocab> {
        let state = index_state(db);
        {
            let cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(v) = cache.as_ref().filter(|v| v.state == state) {
                return Arc::clone(v);
            }
        }
        let vocab = Arc::new(Self::load(db, state));
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&vocab));
        vocab
    }

    fn load(db: &Connection, state: Vec<u8>) -> Vocab {
        let stored: Option<Vec<u8>> =
            db.query_row("SELECT words FROM vocab_cache WHERE k = 1 AND state = ?1", [&state], |r| r.get(0)).ok();
        if let Some(v) = stored.and_then(|b| Vocab::decode(state.clone(), &b)) {
            return v;
        }
        let vocab = Self::read_terms(db, state);
        // best effort: the indexer or another process may hold the write lock. A query does not wait for it (it would keep the
        // reader from every other query for up to the busy timeout); the next one that needs the list tries again
        if db.busy_timeout(std::time::Duration::ZERO).is_ok() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO vocab_cache(k, state, words) VALUES(1, ?1, ?2)",
                rusqlite::params![vocab.state, vocab.encode()],
            );
        }
        let _ = db.busy_timeout(crate::store::BUSY_TIMEOUT);
        vocab
    }

    fn read_terms(db: &Connection, state: Vec<u8>) -> Vocab {
        let Ok(mut st) = db.prepare("SELECT term, doc FROM chunks_vocab") else {
            return Vocab { state, ..Vocab::default() };
        };
        let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
            return Vocab { state, ..Vocab::default() };
        };
        Vocab::from_terms(state, rows.flatten())
    }

    /// Store the current word list in the index file now (after a bulk load), so the first typo query in a new process finds it.
    pub fn persist(&self, db: &Connection) {
        let _ = self.current(db);
    }

    /// Up to three indexed words close to `term` (see the module note).
    pub fn nearest(&self, db: &Connection, term: &str) -> Vec<String> {
        let max = match term.chars().count() {
            0..=4 => return Vec::new(),
            5..=7 => 1,
            _ => 2,
        };
        self.current(db).nearest(term, max)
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
    use super::{Vocab, edit_distance, edit_distance_scalar};
    use proptest::prelude::*;

    /// The two agree on every distance up to `max`, and on whether it is above it.
    fn same(a: &str, b: &str, max: usize) -> bool {
        edit_distance(a, b, max).min(max + 1) == edit_distance_scalar(a, b, max).min(max + 1)
    }

    #[test]
    fn edit_distance_counts_insertions_deletions_and_substitutions() {
        assert_eq!(edit_distance("invoice", "invoise", 2), 1);
        assert_eq!(edit_distance("payment", "paymnt", 2), 1);
        assert_eq!(edit_distance("abc", "xyz", 1), 2);
        assert_eq!(edit_distance("a", "abcdef", 2), 3);
    }

    #[test]
    fn long_and_non_ascii_words_use_the_plain_programme() {
        let long = "a".repeat(70);
        assert_eq!(edit_distance(&long, &format!("{long}b"), 2), 1);
        assert_eq!(edit_distance("café", "cafe", 2), 1);
    }

    proptest! {
        #[test]
        fn bit_parallel_matches_the_plain_programme(a in "[a-d]{0,40}", b in "[a-d]{0,40}", max in 0usize..4) {
            prop_assert!(same(&a, &b, max), "{a} {b} {max}");
        }

        #[test]
        fn matches_on_words_up_to_64_letters(a in "[a-z]{1,64}", b in "[a-z]{1,66}", max in 1usize..3) {
            prop_assert!(same(&a, &b, max), "{a} {b} {max}");
        }

        #[test]
        fn mixed_text_matches(a in "[a-zé]{0,12}", b in "[a-zé]{0,12}", max in 0usize..3) {
            prop_assert!(same(&a, &b, max), "{a} {b} {max}");
        }

        #[test]
        fn stored_word_list_round_trips(words in proptest::collection::vec(("[a-z]{1,70}|[a-zé]{1,9}", 0i64..1000), 0..60)) {
            let v = Vocab::from_terms(vec![1, 2], words.into_iter());
            let back = Vocab::decode(vec![1, 2], &v.encode()).expect("decodes");
            prop_assert_eq!(back.encode(), v.encode());
        }
    }

    #[test]
    fn damaged_word_list_is_refused() {
        let v = Vocab::from_terms(Vec::new(), [("invoice".to_owned(), 3)].into_iter());
        let b = v.encode();
        assert!(Vocab::decode(Vec::new(), &b[..b.len() - 1]).is_none());
        assert!(Vocab::decode(Vec::new(), b"nope").is_none());
    }
}
