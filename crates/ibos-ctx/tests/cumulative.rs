//! 7R-D: the model rebuilds the cumulative page, and where it is looking, from the blocks of the log alone.
//!
//! A scripted "document" changes at random (lines added, removed, moved and changed; the viewport moves); the engine writes
//! each step as it would for a model; a reader that knows only the notation (`@=`, `@A..B`, `@+`, `on screen:`) rebuilds the page.
//! After every step what it rebuilt must be the lines the engine meant (`doc_rows`), in order, and the viewport it was told must be
//! the one the page has.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::sync::Arc;

use ibos_ctx::history::StepRecord;
use ibos_ctx::observe::{doc_rows, doc_view};
use ibos_ctx::{ApproxTokenizer, CacheTerms, ContextConfig, ContextEngine, Elem, Snapshot, StepInputs};
use proptest::prelude::*;

/// One line of the page: a handle, whether it is a link (a line with a handle) or plain text, and its text.
#[derive(Clone, Debug)]
struct Line {
    handle: u32,
    link: bool,
    text: String,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Add(usize),
    Remove(usize),
    Move(usize, usize),
    Change(usize),
    Scroll(usize),
}

fn snapshot(doc: &[Line], known: &HashSet<u32>, lo: usize, rows_on_screen: usize) -> Snapshot {
    let hi = (lo + rows_on_screen).min(doc.len());
    let mut s = Snapshot { url: "https://x.test/p".into(), title: "T".into(), ..Snapshot::default() };
    for (i, l) in doc.iter().enumerate() {
        let on = (lo..hi).contains(&i);
        if on || known.contains(&l.handle) {
            let mut e = Elem::new(if l.link { "a" } else { "text" }, l.text.clone());
            e.off = !on;
            s.elems.insert(l.handle, e);
        }
    }
    s.more_below = u32::try_from(doc.len().saturating_sub(hi)).unwrap();
    s
}

/// The reader: knows only the notation.
#[derive(Default)]
struct Reader {
    rows: Vec<String>,
    /// Which of `rows` it was told are in view, by position.
    screen: Option<Vec<usize>>,
}

/// The ends of the runs of an `on screen:` line: `9, 76.."First words of", 132`.
fn runs(line: &str) -> Vec<(String, String)> {
    let (mut out, mut ends, mut rest) = (Vec::new(), Vec::new(), line);
    loop {
        let len = if let Some(quoted) = rest.strip_prefix('"') {
            quoted.find('"').unwrap() + 2
        } else {
            rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())
        };
        if len == 0 {
            return out; // `nothing listed`, `+3 more runs`
        }
        ends.push(rest[..len].to_owned());
        rest = &rest[len..];
        if let Some(r) = rest.strip_prefix("..") {
            rest = r;
            continue;
        }
        out.push((ends[0].clone(), ends.last().unwrap().clone()));
        ends.clear();
        let Some(r) = rest.strip_prefix(", ") else { return out };
        rest = r;
    }
}

fn key(l: &str) -> Option<u32> {
    let mut w = l.split(' ');
    let h = w.next()?.parse().ok()?;
    matches!(w.next(), Some("a")).then_some(h)
}

impl Reader {
    fn first_block(&mut self, block: &str) {
        self.rows = block
            .lines()
            .skip_while(|l| !l.starts_with("page: "))
            .skip(1)
            .take_while(|l| !l.starts_with("(+"))
            .map(str::to_owned)
            .collect();
        self.screen = None;
    }

    fn later_block(&mut self, block: &str) {
        #[derive(Clone, Copy)]
        enum At {
            Skip,
            Changed,
            Added,
            Region(usize),
        }
        let mut at = At::Skip;
        let mut inside = false;
        for l in block.lines() {
            if l.starts_with("page changed") {
                inside = true;
            } else if !inside {
            } else if let Some(r) = l.strip_prefix("on screen: ") {
                // the line is the last of the page part of a block: the rows are what it speaks of
                let find = |end: &str| {
                    let words = end.trim_matches('"');
                    let all: Vec<usize> = (0..self.rows.len())
                        .filter(|&i| match key(&self.rows[i]) {
                            Some(k) => k.to_string() == end,
                            None => {
                                end.starts_with('"') && (self.rows[i].clone() + " ").starts_with(&format!("{words} "))
                            }
                        })
                        .collect();
                    assert_eq!(all.len(), 1, "{end} in {l}: {all:?}");
                    all[0]
                };
                self.screen = Some(runs(r).iter().flat_map(|(a, b)| find(a)..=find(b)).collect());
                at = At::Skip;
            } else if l.starts_with("(+") && l.contains("more below)") {
                at = At::Skip; // nothing listed in view: only how much lies below
            } else if l == "@=" {
                at = At::Changed;
            } else if l == "@+" {
                at = At::Added;
            } else if let Some((a, b)) =
                l.strip_prefix('@').map(|r| r.trim_end_matches(" (none)")).and_then(|r| r.split_once(".."))
            {
                let find = |h: &str| {
                    self.rows
                        .iter()
                        .position(|r| key(r).is_some_and(|k| k.to_string() == h))
                        .unwrap_or_else(|| panic!("no anchor {h} for {l}"))
                };
                let from = if a == "start" { 0 } else { find(a) + 1 };
                let to = if b == "end" { self.rows.len() } else { find(b) };
                assert!(from <= to, "{l}");
                self.rows.drain(from..to);
                at = At::Region(from);
            } else {
                match at {
                    At::Skip => {}
                    At::Added => self.rows.push(l.to_owned()),
                    At::Changed => {
                        let k = key(l).unwrap_or_else(|| panic!("a changed line without a handle: {l}"));
                        let row = self
                            .rows
                            .iter_mut()
                            .find(|r| key(r) == Some(k))
                            .unwrap_or_else(|| panic!("changed line not on the page: {l}"));
                        l.clone_into(row);
                    }
                    At::Region(i) => {
                        self.rows.insert(i, l.to_owned());
                        at = At::Region(i + 1);
                    }
                }
            }
        }
    }
}

fn engine() -> ContextEngine {
    ContextEngine::new(
        ContextConfig {
            system: "SYSTEM ".repeat(300),
            token_budget: 10_000_000,
            compact_view: true,
            append_log: true,
            cache: CacheTerms { min_prefix: Some(512), read: 0.05, write: 1.25 },
            ..ContextConfig::default()
        },
        Arc::new(ApproxTokenizer),
    )
}

fn arb_ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec((0u8..5, 0usize..1000, 0usize..1000), 1..14).prop_map(|v| {
        v.into_iter()
            .map(|(k, a, b)| match k {
                0 => Op::Add(a),
                1 => Op::Remove(a),
                2 => Op::Move(a, b),
                3 => Op::Change(a),
                _ => Op::Scroll(a),
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn the_reader_rebuilds_the_cumulative_page_and_the_viewport_over_random_steps(ops in arb_ops(), rows_on_screen in 5usize..25) {
        let mut next = 1000u32;
        let mut doc: Vec<Line> = (0..60)
            .map(|i| {
                next += 1;
                Line { handle: next, link: i % 3 != 0, text: format!("item number {i} with a name of some length to be worth a line") }
            })
            .collect();
        let (mut e, mut reader, mut lo) = (engine(), Reader::default(), 0usize);
        for step in 0..=ops.len() {
            if step > 0 {
                match ops[step - 1] {
                    Op::Add(a) => {
                        next += 1;
                        let at = a % (doc.len() + 1);
                        doc.insert(at, Line { handle: next, link: a % 2 == 0, text: if a % 6 == 1 { "the same words on several lines".into() } else { format!("new line {next} that appeared on the page") } });
                    }
                    Op::Remove(a) if doc.len() > 3 => { doc.remove(a % doc.len()); }
                    Op::Move(a, b) if doc.len() > 3 => { let l = doc.remove(a % doc.len()); doc.insert(b % (doc.len() + 1), l); }
                    Op::Change(a) if !doc.is_empty() => { let i = a % doc.len(); doc[i].text = format!("{} edited {step}", doc[i].text); }
                    Op::Scroll(a) => lo = a % doc.len().saturating_sub(1).max(1),
                    _ => {}
                }
            }
            let snap = snapshot(&doc, &e.known(), lo, rows_on_screen);
            let want: Vec<String> = doc_rows(&snap).into_iter().map(|r| r.text).collect();
            let built = e.next(StepInputs { task: "t", snapshot: snap.clone(), note: None });
            e.record_step(StepRecord { n: step as u32 + 1, action: "scroll down".into(), outcome: "scrolled".into() });
            let blocks = &built.prompt.blocks;
            if blocks.len() == 1 {
                reader.first_block(&blocks[0]);
                // a log starts from what is on screen: those are the lines
                let screen: Vec<String> = ibos_ctx::observe::screen_rows(&snap).into_iter().map(|r| r.text).collect();
                prop_assert_eq!(&reader.rows, &screen, "step {}: first block", step);
                reader.screen = None;
            } else {
                reader.later_block(blocks.last().unwrap());
                prop_assert_eq!(&reader.rows, &want, "step {}: block\n{}", step, blocks.last().unwrap());
                // the runs are printed only when they changed: if printed they are right. Nothing is said to be in view that is
                // not; every line with a handle that is in view is said to be; plain text is left out only if its words are not its own
                if let Some(told) = reader.screen.take() {
                    let (rows, seen) = doc_view(&snap);
                    for i in 0..rows.len() {
                        let twin = rows[i].key.is_none() && rows.iter().filter(|r| r.text == rows[i].text).count() > 1;
                        prop_assert!(told.contains(&i) == seen[i] || (seen[i] && twin), "step {step}, line {i}: {:?}\n{}", rows[i], blocks.last().unwrap());
                    }
                }
            }
        }
    }
}
