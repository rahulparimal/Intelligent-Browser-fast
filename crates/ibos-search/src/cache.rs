//! A small result cache for repeated searches (the web page asks the same question on every keystroke pause and refresh).
//!
//! What makes an entry reusable, all of it part of the key: the query text, the limit, grouping, typo tolerance, the settings
//! that shape results, the **principals and policy of the caller**, and SQLite's `data_version` of the index file. Two callers
//! with different principals, or the same caller after any change to the index, a label or an access list (by this process or
//! another program), never meet the same entry: the whole cache is dropped as soon as `data_version` moves.
//!
//! The cache lives in memory only. Entries hold the passages that were returned (the same text the caller received), so they
//! are bounded in number (256), in size (4 MB, paid for from a [`MemoryBudget`]) and in age (5 minutes), and are dropped
//! whenever that budget reports pressure.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ibos_mem::{MemoryBudget, Pressure, Reservation};

use crate::acl::{Access, Policy};
use crate::settings::Settings;
use crate::store::Hit;

const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 4 << 20;
const MAX_AGE: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    query: String,
    limit: usize,
    group: bool,
    fuzzy: bool,
    /// The settings that change what a search returns.
    settings: (i64, bool, i64),
    /// Sorted and de-duplicated: the order a caller lists them in changes nothing.
    principals: Vec<String>,
    closed: bool,
    data_version: i64,
}

impl Key {
    pub(crate) fn new(
        query: &str,
        limit: usize,
        group: bool,
        fuzzy: bool,
        cfg: &Settings,
        access: &Access,
        data_version: i64,
    ) -> Self {
        let mut principals = access.clean();
        principals.sort_unstable();
        principals.dedup();
        Self {
            query: query.to_owned(),
            limit,
            group,
            fuzzy,
            settings: (cfg.result_limit, cfg.group_by_document, cfg.snippet_words),
            principals,
            closed: access.policy == Policy::Closed,
            data_version,
        }
    }

    fn bytes(&self) -> usize {
        self.query.len() + self.principals.iter().map(String::len).sum::<usize>() + 96
    }
}

#[derive(Debug)]
struct Entry {
    hits: Vec<Hit>,
    stamp: u64,
    at: Instant,
    bytes: usize,
    _paid: Reservation,
}

#[derive(Debug)]
struct Inner {
    version: i64,
    map: HashMap<Key, Entry>,
    bytes: usize,
    tick: u64,
    hits: u64,
    misses: u64,
}

/// Counters, for tests and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub hits: u64,
    pub misses: u64,
}

#[derive(Debug)]
pub(crate) struct ResultCache {
    inner: Mutex<Inner>,
    budget: Mutex<MemoryBudget>,
    max_age: Mutex<Duration>,
}

impl Default for ResultCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner { version: -1, map: HashMap::new(), bytes: 0, tick: 0, hits: 0, misses: 0 }),
            // private until the host hands over the process-wide budget; pressure only if something else fills it
            budget: Mutex::new(MemoryBudget::new(MAX_BYTES * 2, MAX_BYTES * 2)),
            max_age: Mutex::new(MAX_AGE),
        }
    }
}

fn hit_bytes(h: &Hit) -> usize {
    h.title.len() + h.path.len() + h.snippet.len() + h.text.len() + 128
}

impl ResultCache {
    pub(crate) fn set_budget(&self, budget: MemoryBudget) {
        self.clear();
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner) = budget;
    }

    pub(crate) fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.map.clear();
        g.bytes = 0;
    }

    pub(crate) fn stats(&self) -> CacheStats {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        CacheStats { entries: g.map.len(), bytes: g.bytes, hits: g.hits, misses: g.misses }
    }

    pub(crate) fn get(&self, key: &Key) -> Option<Vec<Hit>> {
        let pressure = self.budget.lock().unwrap_or_else(PoisonError::into_inner).pressure();
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if pressure != Pressure::Green || g.version != key.data_version {
            g.map.clear();
            g.bytes = 0;
            g.version = key.data_version;
        }
        g.tick += 1;
        let tick = g.tick;
        let max_age = *self.max_age.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = g.map.get_mut(key).filter(|e| e.at.elapsed() < max_age).map(|e| {
            e.stamp = tick;
            e.hits.clone()
        });
        if fresh.is_some() {
            g.hits += 1;
        } else {
            g.misses += 1;
            if let Some(old) = g.map.remove(key) {
                g.bytes -= old.bytes;
            }
        }
        fresh
    }

    pub(crate) fn put(&self, key: Key, hits: &[Hit]) {
        let bytes = key.bytes() + hits.iter().map(hit_bytes).sum::<usize>();
        if bytes > MAX_BYTES / 4 {
            return; // one answer must not push everything else out
        }
        let budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if budget.pressure() != Pressure::Green {
            self.clear();
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if g.version != key.data_version {
            // the index moved while this search ran: its answer may already be stale
            return;
        }
        // entries past their age are dropped now, not only when their own key is asked for again
        let max_age = *self.max_age.lock().unwrap_or_else(PoisonError::into_inner);
        let before = g.map.len();
        g.map.retain(|_, e| e.at.elapsed() < max_age);
        if g.map.len() != before {
            g.bytes = g.map.values().map(|e| e.bytes).sum();
        }
        while g.map.len() >= MAX_ENTRIES || g.bytes + bytes > MAX_BYTES {
            let Some(oldest) = g.map.iter().min_by_key(|(_, e)| e.stamp).map(|(k, _)| k.clone()) else { break };
            if let Some(e) = g.map.remove(&oldest) {
                g.bytes -= e.bytes;
            }
        }
        let Some(paid) = budget.reserve(bytes) else { return };
        g.tick += 1;
        let stamp = g.tick;
        g.bytes += bytes;
        g.map.insert(key, Entry { hits: hits.to_vec(), stamp, at: Instant::now(), bytes, _paid: paid });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(q: &str, v: i64) -> Key {
        Key::new(q, 10, false, true, &Settings::default(), &Access::anonymous(), v)
    }

    #[test]
    fn expired_entries_are_dropped_when_another_is_added_not_only_when_asked_for_again() {
        let c = ResultCache::default();
        assert!(c.get(&key("a", 1)).is_none()); // sets the data version
        *c.max_age.lock().unwrap() = Duration::from_millis(20);
        c.put(key("a", 1), &[]);
        c.put(key("b", 1), &[]);
        assert_eq!(c.stats().entries, 2);
        std::thread::sleep(Duration::from_millis(40));
        c.put(key("c", 1), &[]);
        let s = c.stats();
        assert_eq!(s.entries, 1, "the two expired entries are gone from memory");
        assert_eq!(s.bytes, key("c", 1).bytes());
    }
}
