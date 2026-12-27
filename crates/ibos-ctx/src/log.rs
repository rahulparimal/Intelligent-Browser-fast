//! The prompt as an append-only log: what to add when the page changes, and whether adding beats starting again.
//!
//! A log is one block with the whole page, then one block per step. A step's block says what the action did and what changed on
//! the page, in up to three parts, always in this order:
//!
//! - `@=`: lines that changed where they stand, found by their handle (a ticked box, a renamed button);
//! - `@A..B`: a *region*: the lines between the line with handle A and the line with handle B are now these. Anchors are lines that
//!   did not change and have a handle, so a region can be found without line numbers. Plain text that changed or went away is
//!   covered by the region around it;
//! - `@+`: lines added after the last line (what scrolling down reveals).
//!
//! The page the log describes is cumulative: it keeps lines that have scrolled out of the view (see `engine`).

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::observe::ViewRow;

/// What the provider charges for cached prompt text, relative to ordinary input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheTerms {
    /// Smallest prefix the provider caches. `None`: no caching is assumed.
    pub min_prefix: Option<usize>,
    /// Price of reading cached tokens (ordinary input is 1.0).
    pub read: f64,
    /// Price of writing tokens to the cache.
    pub write: f64,
}

impl CacheTerms {
    /// No discount assumed: every request costs its raw tokens, and the log always restarts.
    pub const NONE: Self = Self { min_prefix: None, read: 1.0, write: 1.0 };

    /// Whether a prefix of `tokens` is cached.
    pub fn caches(&self, tokens: usize) -> bool {
        self.min_prefix.is_some_and(|m| tokens >= m)
    }

    /// Whether reading from the cache is cheaper than sending the text again.
    pub fn discounted(&self) -> bool {
        self.min_prefix.is_some() && self.read < 1.0
    }

    /// Price-weighted tokens of a request of `prefix` tokens already cached before it and `fresh` new tokens after it.
    fn price(&self, prefix: usize, fresh: usize) -> f64 {
        if !self.caches(prefix + fresh) {
            return (prefix + fresh) as f64;
        }
        let read = if self.caches(prefix) { self.read } else { 1.0 };
        prefix as f64 * read + fresh as f64 * self.write
    }
}

/// Weighted size of the next two requests if the log grows by a block of `delta` tokens, against starting again with a whole page of
/// `full` tokens. `fixed` is the system prompt and task block (always cached when long enough), `log` the blocks sent so far.
/// The next step is assumed to add a block as large as this one.
pub fn append_is_cheaper(terms: &CacheTerms, fixed: usize, log: usize, delta: usize, full: usize) -> bool {
    if !terms.discounted() {
        return false;
    }
    let append = terms.price(fixed + log, delta) + terms.price(fixed + log + delta, delta);
    let restart = terms.price(fixed, full) + terms.price(fixed + full, delta);
    append < restart
}

/// A kept line this short is written again rather than used as an anchor between two changed stretches (a region header costs about this much).
const KEPT_LINE_CHARS: usize = 40;

/// One replaced stretch of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    /// Handle of the unchanged line before the stretch; `None`: the start of the page.
    pub from: Option<u32>,
    /// Handle of the unchanged line after it; `None`: the end of the page.
    pub to: Option<u32>,
    /// What stands there now.
    pub lines: Vec<ViewRow>,
}

/// What changed between two views, written for the model by [`Delta::render`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delta {
    pub regions: Vec<Region>,
    /// Lines that changed where they stand (same handle).
    pub changed: Vec<ViewRow>,
    /// Lines added after the last line.
    pub added: Vec<ViewRow>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.changed.is_empty() && self.added.is_empty()
    }

    pub fn render(&self) -> String {
        let end = |h: Option<u32>, none: &str| h.map_or_else(|| none.to_owned(), |h| h.to_string());
        let mut out = String::new();
        if !self.changed.is_empty() {
            out.push_str("@=\n");
            for l in &self.changed {
                out.push_str(&l.text);
                out.push('\n');
            }
        }
        for r in &self.regions {
            let _ = write!(out, "@{}..{}", end(r.from, "start"), end(r.to, "end"));
            if r.lines.is_empty() {
                out.push_str(" (none)");
            }
            out.push('\n');
            for l in &r.lines {
                out.push_str(&l.text);
                out.push('\n');
            }
        }
        if !self.added.is_empty() {
            out.push_str("@+\n");
            for l in &self.added {
                out.push_str(&l.text);
                out.push('\n');
            }
        }
        out
    }
}

/// The delta that turns `prev` into `cur`, or `None` if the views cannot be told apart that way (a line that starts with `@`, or a
/// handle that occurs twice).
pub fn diff(prev: &[ViewRow], cur: &[ViewRow]) -> Option<Delta> {
    // lines that are still there with the same handle but another text are written once, where they stand
    let now: HashMap<u32, &ViewRow> = cur.iter().filter_map(|r| Some((r.key?, r))).collect();
    let mut changed = Vec::new();
    let base: Vec<ViewRow> = prev
        .iter()
        .map(|r| match r.key.and_then(|k| now.get(&k)) {
            Some(&n) if n != r => {
                changed.push(n.clone());
                n.clone()
            }
            _ => r.clone(),
        })
        .collect();
    let mut d = diff_added(&base, cur)?;
    // a line that also moved is written by the region that moves it: not twice
    changed.retain(|c| !d.regions.iter().any(|r| r.lines.contains(c)));
    d.changed = changed;
    Some(d)
}

/// Whatever stands in `cur` after the last line of `prev` is added at the end; the rest is regions.
fn diff_added(prev: &[ViewRow], cur: &[ViewRow]) -> Option<Delta> {
    if let Some(last) = prev.last() {
        // where the last line of `prev` stands in `cur`: the place that agrees with `prev` over the longest stretch before it
        let tail = (0..cur.len()).rev().filter(|&i| cur[i] == *last).max_by_key(|&i| {
            (0..=i.min(prev.len() - 1)).take_while(|&k| cur[i - k] == prev[prev.len() - 1 - k]).count()
        });
        if let Some(i) = tail.filter(|&i| i + 1 < cur.len()) {
            if cur[i + 1..].iter().any(|r| r.text.starts_with('@')) {
                return None;
            }
            let mut d = diff_regions(prev, &cur[..=i])?;
            d.added = cur[i + 1..].to_vec();
            return Some(d);
        }
    }
    diff_regions(prev, cur)
}

fn diff_regions(prev: &[ViewRow], cur: &[ViewRow]) -> Option<Delta> {
    if prev.iter().chain(cur).any(|r| r.text.starts_with('@')) {
        return None;
    }
    let mut at: HashMap<u32, usize> = HashMap::new();
    for (i, r) in prev.iter().enumerate() {
        if let Some(k) = r.key
            && at.insert(k, i).is_some()
        {
            return None;
        }
    }
    let mut seen = std::collections::HashSet::new();
    // lines kept as they are: same handle, same text, in the same order in both views
    let mut anchors: Vec<(usize, usize)> = Vec::new();
    for (ci, r) in cur.iter().enumerate() {
        let Some(k) = r.key else { continue };
        if !seen.insert(k) {
            return None;
        }
        if let Some(&pi) = at.get(&k)
            && prev[pi] == *r
            && anchors.last().is_none_or(|&(_, last)| pi > last)
        {
            anchors.push((ci, pi));
        }
    }
    // A short kept line between two stretches that changed is cheaper to write again than to point at: the two stretches become one.
    loop {
        let differs = |anchors: &[(usize, usize)], k: usize| {
            let (c0, p0) = if k == 0 { (-1, -1) } else { (anchors[k - 1].0 as isize, anchors[k - 1].1 as isize) };
            let (c1, p1) = if k == anchors.len() {
                (cur.len() as isize, prev.len() as isize)
            } else {
                (anchors[k].0 as isize, anchors[k].1 as isize)
            };
            cur[(c0 + 1) as usize..c1 as usize] != prev[(p0 + 1) as usize..p1 as usize]
        };
        let Some(k) = (0..anchors.len()).find(|&k| {
            cur[anchors[k].0].text.len() <= KEPT_LINE_CHARS && differs(&anchors, k) && differs(&anchors, k + 1)
        }) else {
            break;
        };
        anchors.remove(k);
    }
    let mut delta = Delta::default();
    // sentinels: before the first line, after the last
    let mut bounds: Vec<(isize, isize)> = vec![(-1, -1)];
    bounds.extend(anchors.iter().map(|&(c, p)| (c as isize, p as isize)));
    bounds.push((cur.len() as isize, prev.len() as isize));
    for w in bounds.windows(2) {
        let (c0, p0) = w[0];
        let (c1, p1) = w[1];
        let (cg, pg) = (&cur[(c0 + 1) as usize..c1 as usize], &prev[(p0 + 1) as usize..p1 as usize]);
        if cg != pg {
            let key =
                |i: isize, rows: &[ViewRow]| usize::try_from(i).ok().and_then(|i| rows.get(i)).and_then(|r| r.key);
            delta.regions.push(Region { from: key(c0, cur), to: key(c1, cur), lines: cg.to_vec() });
        }
    }
    Some(delta)
}

/// Apply `delta` to `rows`, as the model does when it reads the log. `false` if an anchor is missing or out of order.
pub fn apply(rows: &mut Vec<ViewRow>, delta: &Delta) -> bool {
    for c in &delta.changed {
        let Some(r) = rows.iter_mut().find(|r| r.key.is_some() && r.key == c.key) else { return false };
        *r = c.clone();
    }
    for r in &delta.regions {
        let find = |k: Option<u32>, none: usize, rows: &[ViewRow]| match k {
            None => Some(none),
            Some(k) => rows.iter().position(|row| row.key == Some(k)),
        };
        let Some(from) = r.from.map_or(Some(0), |k| find(Some(k), 0, rows).map(|i| i + 1)) else { return false };
        let Some(to) = find(r.to, rows.len(), rows) else { return false };
        if from > to {
            return false;
        }
        rows.splice(from..to, r.lines.iter().cloned());
    }
    rows.extend(delta.added.iter().cloned());
    true
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn row(key: Option<u32>, text: &str) -> ViewRow {
        ViewRow { key, text: text.to_owned() }
    }

    #[test]
    fn nothing_changed_is_an_empty_delta() {
        let v = vec![row(Some(1), "1 btn Go"), row(None, "text")];
        assert!(diff(&v, &v).unwrap().is_empty());
    }

    #[test]
    fn a_ticked_checkbox_is_one_changed_line() {
        let prev = vec![
            row(Some(1), "1 a Home"),
            row(Some(2), "2 chk Select ~"),
            row(None, "Hana"),
            row(Some(3), "3 a Lunch"),
        ];
        let mut cur = prev.clone();
        cur[1] = row(Some(2), "2 chk Select ~ [checked]");
        let d = diff(&prev, &cur).unwrap();
        assert_eq!(d.render(), "@=\n2 chk Select ~ [checked]\n");
        let mut rebuilt = prev.clone();
        assert!(apply(&mut rebuilt, &d));
        assert_eq!(rebuilt, cur);
    }

    #[test]
    fn lines_after_the_last_line_are_added_and_a_change_a_move_and_a_removal_mix_with_them() {
        let prev = vec![
            row(Some(1), "1 a Home"),
            row(Some(2), "2 btn Next"),
            row(None, "price 5"),
            row(Some(3), "3 a Lunch with a name long enough to stay an anchor"),
        ];
        // 2 is renamed, the plain line goes, two lines are added at the end
        let cur = vec![
            row(Some(1), "1 a Home"),
            row(Some(2), "2 btn Buy now"),
            row(Some(3), "3 a Lunch with a name long enough to stay an anchor"),
            row(Some(9), "9 a Weekly report"),
            row(None, "12 Dec"),
        ];
        let d = diff(&prev, &cur).unwrap();
        assert_eq!(d.render(), "@=\n2 btn Buy now\n@2..3 (none)\n@+\n9 a Weekly report\n12 Dec\n", "{}", d.render());
        let mut rebuilt = prev.clone();
        assert!(apply(&mut rebuilt, &d));
        assert_eq!(rebuilt, cur);
        // a delta whose changed line is missing from the page cannot be applied
        let mut other = vec![row(Some(7), "7 a Elsewhere")];
        assert!(!apply(&mut other, &d));
    }

    #[test]
    fn a_line_that_starts_with_the_marker_in_the_added_part_cannot_be_told_apart() {
        let prev = vec![row(Some(1), "1 a Home")];
        let cur = vec![row(Some(1), "1 a Home"), row(None, "@+ is what this line says")];
        assert!(diff(&prev, &cur).is_none());
    }

    #[test]
    fn a_line_that_starts_with_the_marker_cannot_be_told_apart() {
        let v = vec![row(None, "@someone wrote this")];
        assert!(diff(&v, &[]).is_none());
    }

    #[test]
    fn the_cost_model_restarts_without_a_discount_and_appends_with_one() {
        let claude = CacheTerms { min_prefix: Some(512), read: 0.05, write: 1.25 };
        assert!(!append_is_cheaper(&CacheTerms::NONE, 400, 3000, 50, 3000), "no discount: always restart");
        assert!(append_is_cheaper(&claude, 400, 3000, 50, 3000), "a small change after a big cached log");
        assert!(!append_is_cheaper(&claude, 400, 3000, 4000, 600), "a delta larger than the page it replaces");
        // below the smallest cacheable prefix nothing is discounted: the shorter prompt wins
        assert!(!append_is_cheaper(&claude, 100, 200, 150, 120));
    }

    fn arb_view() -> impl Strategy<Value = Vec<ViewRow>> {
        // handles are unique in a view, lines come from a small vocabulary so that views overlap
        prop::collection::vec((any::<bool>(), 0u32..14, 0usize..4), 0..14).prop_map(|v| {
            let mut seen = std::collections::HashSet::new();
            v.into_iter()
                .filter_map(|(actionable, h, t)| {
                    if actionable {
                        seen.insert(h)
                            .then(|| ViewRow { key: Some(h), text: format!("{h} btn {}", ["a", "b", "c", "d"][t]) })
                    } else {
                        Some(ViewRow { key: None, text: ["plain", "other", "$5", "(+3 more below)"][t].to_owned() })
                    }
                })
                .collect()
        })
    }

    proptest! {
        /// The model rebuilds the current view, order included, from the old view and the delta.
        #[test]
        fn old_view_plus_delta_is_the_new_view(prev in arb_view(), cur in arb_view()) {
            let d = diff(&prev, &cur).unwrap();
            let mut rebuilt = prev.clone();
            prop_assert!(apply(&mut rebuilt, &d), "{}", d.render());
            prop_assert_eq!(rebuilt, cur);
        }

        #[test]
        fn a_view_against_itself_adds_nothing(v in arb_view()) {
            prop_assert!(diff(&v, &v).unwrap().is_empty());
        }
    }
}
