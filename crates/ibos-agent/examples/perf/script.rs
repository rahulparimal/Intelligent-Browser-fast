//! The ten scripted tasks. A scripted "model" reads handles from the prompt it was given, in either page syntax.

use std::sync::{Arc, Mutex};

use ibos_llm::ChatRequest;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One action per reply (59 calls on the old design).
    Single,
    /// Batches where the page allows it.
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    Json,
    Line,
}

pub enum A {
    Go(String),
    Click(u32),
    Type(u32, String),
    Scroll,
    ScrollUp,
    More(u32, String, usize),
    Done(String),
}

impl A {
    fn json(&self) -> Value {
        match self {
            Self::Go(u) => json!({"a": "go", "url": u}),
            Self::Click(h) => json!({"a": "click", "h": h}),
            Self::Type(h, t) => json!({"a": "type", "h": h, "t": t}),
            Self::Scroll => json!({"a": "scroll", "d": "down"}),
            Self::ScrollUp => json!({"a": "scroll", "d": "up"}),
            Self::More(h, q, n) => json!({"a": "more", "h": h, "q": q, "n": n}),
            Self::Done(t) => json!({"a": "done", "t": t, "ok": true}),
        }
    }

    fn line(&self) -> String {
        match self {
            Self::Go(u) => format!("go {u}"),
            Self::Click(h) => format!("click {h}"),
            Self::Type(h, t) => format!("type {h} {t}"),
            Self::Scroll => "scroll down".into(),
            Self::ScrollUp => "scroll up".into(),
            Self::More(h, q, _) => format!("more {h} {q}"),
            Self::Done(t) => format!("done ok {t}"),
        }
    }
}

fn reply(actions: &[A], syntax: Syntax) -> String {
    match (syntax, actions) {
        (Syntax::Json, [a]) => a.json().to_string(),
        (Syntax::Json, many) => Value::Array(many.iter().map(A::json).collect()).to_string(),
        (Syntax::Line, many) => many.iter().map(A::line).collect::<Vec<_>>().join("\n"),
    }
}

/// The ends of the runs of lines in view: `9, 76.."First words of", 132 (+4 more below)`.
fn runs(line: &str) -> Vec<(String, String)> {
    let (mut out, mut rest) = (Vec::new(), line);
    let mut from: Option<String> = None;
    loop {
        let len = if let Some(quoted) = rest.strip_prefix('"') {
            quoted.find('"').map_or(0, |i| i + 2)
        } else {
            rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())
        };
        if len == 0 {
            return out;
        }
        let end = rest[..len].to_owned();
        rest = &rest[len..];
        if let Some(r) = rest.strip_prefix("..") {
            (from, rest) = (Some(end), r);
            continue;
        }
        out.push((from.take().unwrap_or_else(|| end.clone()), end));
        let Some(r) = rest.strip_prefix(", ") else { return out };
        rest = r;
    }
}

/// The page as it is now: the lines of the last whole page (`page:` header) with the regions of the later blocks applied. A region
/// whose anchor is not in the page is a panic, so the harness also checks the log format. Without a `page:` line (a prompt that is
/// not a log) every line is returned as it stands.
pub fn current_lines(tail: &str) -> Vec<String> {
    #[derive(Clone, Copy)]
    enum At {
        Page,
        Skip,
        /// `@=`: the lines that follow replace the ones with the same handle.
        Changed,
        /// `@+`: the lines that follow are added at the end.
        Added,
        Region(usize),
    }
    let key = |l: &str| {
        let mut w = l.split(' ');
        let h = w.next()?.parse::<u32>().ok()?;
        w.next().is_some_and(crate::names::is_role).then_some(h)
    };
    let outcome = |l: &str| l.split_once(". ").is_some_and(|(n, r)| n.parse::<u32>().is_ok() && r.contains(" -> "));
    let mut rows: Vec<String> = Vec::new();
    let mut at = At::Skip;
    let mut seen_page = false;
    let mut screen: Option<Vec<(String, String)>> = None;
    for l in tail.lines() {
        if l.starts_with("page: ") {
            rows.clear();
            (seen_page, at, screen) = (true, At::Page, None);
        } else if let Some(r) = l.strip_prefix("on screen: ").filter(|_| seen_page) {
            screen = Some(runs(r));
            at = At::Skip;
        } else if !seen_page {
        } else if outcome(l) || l.starts_with("page changed") || l.starts_with("page unchanged") {
            at = At::Skip;
        } else if l == "@=" {
            at = At::Changed;
        } else if l == "@+" {
            at = At::Added;
        } else if let Some((a, b)) = l.strip_prefix('@').and_then(|r| r.trim_end_matches(" (none)").split_once("..")) {
            let find = |h: &str| rows.iter().position(|r| key(r).is_some_and(|k| k.to_string() == h));
            let from = if a == "start" { 0 } else { find(a).unwrap_or_else(|| panic!("missing anchor {a}")) + 1 };
            let to = if b == "end" { rows.len() } else { find(b).unwrap_or_else(|| panic!("missing anchor {b}")) };
            assert!(from <= to, "region {a}..{b} out of order");
            rows.drain(from..to);
            at = At::Region(from);
        } else {
            match at {
                At::Page | At::Added => rows.push(l.to_owned()),
                At::Changed => {
                    let k = key(l).unwrap_or_else(|| panic!("a changed line without a handle: {l}"));
                    let row = rows
                        .iter_mut()
                        .find(|r| key(r) == Some(k))
                        .unwrap_or_else(|| panic!("a changed line that is not on the page: {l}"));
                    l.clone_into(row);
                }
                At::Region(i) => {
                    rows.insert(i, l.to_owned());
                    at = At::Region(i + 1);
                }
                At::Skip => {}
            }
        }
    }
    if let Some(runs) = screen {
        // the model reads what is on screen, not the lines it has scrolled past
        let at = |end: &str| {
            let words = end.trim_matches('"').to_owned() + " ";
            rows.iter()
                .position(|r| match key(r) {
                    Some(k) if !end.starts_with('"') => k.to_string() == end,
                    _ => end.starts_with('"') && (r.replace('"', "'") + " ").starts_with(&words),
                })
                .unwrap_or_else(|| panic!("missing screen anchor {end}"))
        };
        return runs.iter().flat_map(|(a, b)| rows[at(a)..=at(b)].to_vec()).collect();
    }
    if seen_page { rows } else { tail.lines().map(str::to_owned).collect() }
}

/// `(handle, role, text)` of every element line of the prompt's tail, in the old (`[12]<btn> text`) or the compact
/// (`12 btn text`) syntax.
pub fn view(req: &ChatRequest) -> Vec<(u32, String, String)> {
    let mut out: Vec<(u32, String, String)> = Vec::new();
    // lines whose text ends in `~` stand for the name of the row's link, which may come later: fill them in when it does
    let mut waiting: Vec<usize> = Vec::new();
    let mut last_link = String::new();
    for l in current_lines(&req.prompt.tail) {
        let l = l.as_str();
        if let Some(rest) = l.strip_prefix('[')
            && let Some((h, rest)) = rest.split_once("]<")
            && let (Ok(h), Some((r, t))) = (h.parse(), rest.split_once("> "))
        {
            out.push((h, r.to_owned(), t.to_owned()));
        } else if let Some((h, rest)) = l.split_once(' ')
            && let Ok(h) = h.parse::<u32>()
            && let Some((r, t)) = rest.split_once(' ')
        {
            let mut t = t.to_owned();
            if r == "a" {
                for i in waiting.drain(..) {
                    out[i].2 = out[i].2.replace('~', &t);
                }
                last_link.clone_from(&t);
            } else if t.contains('~') {
                if r == "chk" {
                    waiting.push(out.len());
                } else {
                    t = t.replace('~', &last_link);
                }
            }
            out.push((h, r.to_owned(), t));
        }
    }
    out
}

fn find(req: &ChatRequest, role: &str, needle: &str) -> Option<u32> {
    view(req).into_iter().find(|(_, r, t)| r == role && t.contains(needle)).map(|(h, _, _)| h)
}

#[derive(Default)]
pub struct State;

type PlainScript = fn(&ChatRequest, usize, &str, Mode, Syntax, &Arc<Mutex<State>>) -> String;

pub type ScriptFn = Arc<dyn Fn(&ChatRequest, usize, &str, Mode, Syntax, &Arc<Mutex<State>>) -> String + Send + Sync>;

pub struct Task {
    pub name: &'static str,
    pub path: &'static str,
    pub script: ScriptFn,
}

fn fail(syntax: Syntax) -> String {
    reply(&[A::Done("the scripted model could not find its target".into())], syntax)
        .replace("\"ok\":true", "\"ok\":false")
}

macro_rules! need {
    ($e:expr, $s:expr) => {
        match $e {
            Some(v) => v,
            None => return fail($s),
        }
    };
}

fn done(syntax: Syntax) -> String {
    reply(&[A::Done("done".into())], syntax)
}

/// The first element with `role` whose text contains `needle`, or a scroll when it is not on the page (so the number of steps
/// does not depend on what the viewport happens to show).
fn click_or_scroll(req: &ChatRequest, role: &str, needle: &str) -> A {
    find(req, role, needle).map_or(A::Scroll, A::Click)
}

fn nth_or_scroll(req: &ChatRequest, role: &str, needle: &str, nth: usize) -> A {
    view(req)
        .into_iter()
        .filter(|(_, r, t)| r == role && t.contains(needle))
        .nth(nth)
        .map_or(A::Scroll, |v| A::Click(v.0))
}

pub fn tasks() -> Vec<Task> {
    let t = |name, path, f: PlainScript| Task { name, path, script: Arc::new(f) };
    let scrolls = |n: usize, k: usize, url: &str, s: Syntax| match n {
        0 => reply(&[A::Go(url.into())], s),
        n if n <= k => reply(&[A::Scroll], s),
        _ => done(s),
    };
    let _ = scrolls;
    vec![
        t("login", "/login.html", |req, n, url, _m, s, _| match n {
            0 => reply(&[A::Go(url.into())], s),
            1 => reply(&[A::Type(need!(find(req, "input", "Email"), s), "me@x.com".into())], s),
            _ => done(s),
        }),
        t("form_single", "/form.html", |req, n, url, m, s, _| match n {
            0 => reply(&[A::Go(url.into())], s),
            1 if m == Mode::Batch => reply(&form_fields(req), s),
            1..=3 if m == Mode::Single => reply(&form_fields(req)[n - 1..n], s),
            _ => done(s),
        }),
        t("form_batch", "/form.html", |req, n, url, _m, s, _| match n {
            0 => reply(&[A::Go(url.into())], s),
            1 => reply(&form_fields(req), s),
            _ => done(s),
        }),
        t("products", "/products.html", |req, n, url, _m, s, _| match n {
            0 => reply(&[A::Go(url.into())], s),
            1 => reply(&[A::More(need!(find(req, "+", "more"), s), "model 50".into(), 25)], s),
            _ => done(s),
        }),
        t("shop", "/shop.html", |req, n, url, _m, s, _| match n {
            0 => reply(&[A::Go(url.into())], s),
            1 => reply(&[A::Type(need!(find(req, "input", "Search"), s), "steel kettle".into())], s),
            2 => reply(&[click_or_scroll(req, "btn", "Search")], s),
            3..=5 => reply(&[A::Scroll], s),
            6 | 7 => reply(&[nth_or_scroll(req, "btn", "Add to cart", n - 6)], s),
            8 => reply(&[A::ScrollUp], s),
            _ => done(s),
        }),
        t("inbox", "/inbox.html", |req, n, url, m, s, _| {
            let ids = || -> Vec<u32> {
                let mut ids: Vec<u32> = Vec::new();
                for (h, r, t) in view(req) {
                    if r == "chk" && t.contains("Invoice") && !ids.contains(&h) {
                        ids.push(h);
                    }
                }
                ids.truncate(8);
                ids
            };
            match n {
                0 => reply(&[A::Go(url.into())], s),
                1 if m == Mode::Batch => reply(&ids().into_iter().map(A::Click).collect::<Vec<_>>(), s),
                1..=8 if m == Mode::Single => {
                    // a checked box stays listed, so the next one still unchecked is the one to click
                    let all: Vec<u32> = view(req)
                        .into_iter()
                        .filter(|v| v.1 == "chk" && v.2.contains("Invoice") && !v.2.contains("[checked"))
                        .map(|v| v.0)
                        .collect();
                    reply(&[A::Click(need!(all.first().copied(), s))], s)
                }
                2 if m == Mode::Batch => reply(&[A::Click(need!(find(req, "btn", "Archive"), s))], s),
                9 if m == Mode::Single => reply(&[A::Click(need!(find(req, "btn", "Archive"), s))], s),
                _ => done(s),
            }
        }),
        t("news", "/news.html", |_r, n, url, _m, s, _| scroll_task(n, 6, url, s)),
        t("dash", "/dash.html", |_r, n, url, _m, s, _| scroll_task(n, 3, url, s)),
        t("article", "/article.html", |_r, n, url, _m, s, _| scroll_task(n, 3, url, s)),
        t("rustdoc", "/rustdoc.html", |_r, n, url, _m, s, _| scroll_task(n, 4, url, s)),
    ]
}

fn scroll_task(n: usize, k: usize, url: &str, s: Syntax) -> String {
    match n {
        0 => reply(&[A::Go(url.into())], s),
        n if n <= k => reply(&[A::Scroll], s),
        _ => done(s),
    }
}

fn form_fields(req: &ChatRequest) -> Vec<A> {
    let get = |role: &str, needle: &str| find(req, role, needle).unwrap_or(0);
    vec![
        A::Type(get("input", "Full name"), "Ada Lovel".into()),
        A::Type(get("input", "Email"), "ada@x.org".into()),
        A::Type(get("input", "Cover letter"), "Hello you".into()),
    ]
}
