//! 7R-E: what the cumulative page of the prompt log must never do (design, "Step 7 revisited"). A line that scrolled out of the view
//! stays in the log; these tests are about what that must not change: a value that became private is in no later request, an
//! off-screen line is judged by what it is now, a removed line is gone and a stale handle clicks nothing else, and a queued action
//! is still checked against what its target was. Every test runs in the default, the compact and the append-log configuration.
//! The redaction itself is tested place by place in `src/agent/layers.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use ibos_llm::ChatRequest;
use serde_json::json;

fn scroll(dir: &str) -> String {
    json!({"a":"scroll","d":dir}).to_string()
}

#[derive(Clone, Copy)]
enum At {
    Page,
    Skip,
    Changed,
    Added,
    Region(usize),
}

/// The page the model has been told of, line by line: the first block's lines with the later blocks' `@=`, `@A..B` and `@+` parts
/// applied (so the lines that scrolled out of view are in it), or, for a stateless prompt, its page.
fn rows(req: &ChatRequest) -> Vec<String> {
    let key = |l: &str| l.split(' ').next().and_then(|w| w.parse::<u32>().ok());
    let outcome = |l: &str| l.split_once(". ").is_some_and(|(n, r)| n.parse::<u32>().is_ok() && r.contains(" -> "));
    let (mut rows, mut at, mut seen) = (Vec::<String>::new(), At::Skip, false);
    for l in req.prompt.tail.lines() {
        if l.starts_with("page: ") {
            (rows, at, seen) = (Vec::new(), At::Page, true);
        } else if !seen
            || l.starts_with("on screen: ")
            || outcome(l)
            || l.starts_with("page changed")
            || l.starts_with("page unchanged")
        {
            at = At::Skip;
        } else if l == "@=" {
            at = At::Changed;
        } else if l == "@+" {
            at = At::Added;
        } else if let Some((a, b)) =
            l.strip_prefix('@').map(|r| r.trim_end_matches(" (none)")).and_then(|r| r.split_once(".."))
        {
            let find = |h: &str| {
                rows.iter()
                    .position(|r| key(r).is_some_and(|k| k.to_string() == h))
                    .unwrap_or_else(|| panic!("no anchor {h}: {l}"))
            };
            let from = if a == "start" { 0 } else { find(a) + 1 };
            let to = if b == "end" { rows.len() } else { find(b) };
            rows.drain(from..to);
            at = At::Region(from);
        } else {
            match at {
                At::Page | At::Added => rows.push(l.to_owned()),
                At::Changed => {
                    let k = key(l).unwrap();
                    let row = rows
                        .iter_mut()
                        .find(|r| key(r) == Some(k))
                        .unwrap_or_else(|| panic!("changed line not on the page: {l}"));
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
    rows
}

/// Some `px` of nothing between two parts of a page: the part below is out of view until the page is scrolled.
fn gap(px: u32) -> String {
    format!("<div style=\"height:{px}px\"></div>")
}

/// Lines of text: a page long enough that a few changed lines are cheaper to write than the page (the log appends). They alternate
/// between two kinds of element, because a run of equal siblings is collapsed into one line.
fn filler(n: u32) -> String {
    use std::fmt::Write as _;
    (0..n).fold(String::new(), |mut out, i| {
        let tag = if i % 2 == 0 { "p" } else { "h4" };
        let _ = write!(out, "<{tag}>filler line {i} with a few more words to make it a line</{tag}>");
        out
    })
}

/// An off-screen button is renamed from `Next` to `Buy now` by a click on a button that is on screen. The model then clicks the one
/// it saw as `Next`. The guard judges it by what it is now.
#[tokio::test(flavor = "multi_thread")]
async fn an_off_screen_button_renamed_from_next_to_buy_now_is_judged_as_buy_now() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "<button id=n onclick=\"window.clicked=1\">Next</button>{}{}<button onclick=\"n.textContent='Buy now'\">Save draft</button>",
        filler(10),
        gap(450)
    );
    let (base, _) = serve(vec![("/p", page("S", &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let (u, next) = (format!("{base}/p"), Arc::new(Mutex::new(0u32)));
        let n2 = Arc::clone(&next);
        let (_, q, asked) = plain(p.clone(), m, "t", false, move |r, n| match n {
            0 => go(&u),
            1 => {
                *n2.lock().unwrap() = h(r, "btn", "Next");
                scroll("down")
            }
            2 => click(h(r, "btn", "Save draft")),
            // a handle that the prompt does not list is first recorded, and refused once
            3 | 4 => click(*n2.lock().unwrap()),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 5, "{}: the script ran to its end ({} requests)", m.0, q.len());
        assert!(asked.iter().any(|a| a.contains("Buy now")), "{}: the guard was asked about {asked:?}", m.0);
        if m.2 {
            // the log lists the line, so the name it was shown with is the one it has now: the guard never sees the old one
            assert!(!asked.iter().any(|a| a.contains("Next")), "{}: and not about the name it had: {asked:?}", m.0);
        }
        assert_eq!(
            p.evaluate("window.clicked").await.unwrap(),
            serde_json::Value::Null,
            "{}: the click was not made",
            m.0
        );
    }
}

/// An off-screen button that is removed from the document is no line of the log any more, and clicking its handle is an error that
/// does not click anything else.
#[tokio::test(flavor = "multi_thread")]
async fn an_off_screen_element_that_is_removed_leaves_the_log_and_its_handle_clicks_nothing_else() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "<button id=x onclick=\"window.other=1\">Old offer</button><button onclick=\"window.other=1\">Other offer</button>{}{}\
         <button onclick=\"x.remove()\">Clean up</button>",
        filler(10),
        gap(450)
    );
    let (base, _) = serve(vec![("/p", page("S", &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let (u, old) = (format!("{base}/p"), Arc::new(Mutex::new(0u32)));
        let o2 = Arc::clone(&old);
        let (r, q, _) = plain(p.clone(), m, "t", true, move |r, n| match n {
            0 => go(&u),
            1 => {
                *o2.lock().unwrap() = h(r, "btn", "Old offer");
                scroll("down")
            }
            2 => click(h(r, "btn", "Clean up")),
            3 => click(*o2.lock().unwrap()),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 5, "{}: the script ran to its end ({} requests)", m.0, q.len());
        let listed = |i: usize| rows(&q[i]).iter().any(|l| l.contains("Old offer"));
        assert!(listed(1), "{}: the page shows it at first", m.0);
        assert_eq!(
            m.2 && listed(2),
            m.2,
            "{}: scrolled out of view, the log still has the line (and a stateless view has not)",
            m.0
        );
        assert!(!listed(3), "{}: removed from the document, it is no line of the page:\n{}", m.0, q[3].prompt.tail);
        let step = &r.steps[3];
        assert!(step.action.starts_with("click ") && step.outcome.starts_with("error"), "{}: {step:?}", m.0);
        assert_eq!(
            p.evaluate("window.other").await.unwrap(),
            serde_json::Value::Null,
            "{}: no other element was clicked",
            m.0
        );
    }
}

/// A queued action is checked against what its target was when the model chose it, also when that target is a line the log only
/// remembers: the first action ticks a box that renames an off-screen button, the second would click it.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_click_on_a_remembered_line_is_still_checked_against_what_it_was() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "<button id=n onclick=\"window.clicked=1\">Archive</button>{}{}<label><input type=checkbox onclick=\"n.textContent='Delete everything'\"> Tick me</label>",
        filler(10),
        gap(450)
    );
    let (base, _) = serve(vec![("/p", page("S", &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let (u, archive) = (format!("{base}/p"), Arc::new(Mutex::new(0u32)));
        let a2 = Arc::clone(&archive);
        let (r, q, asked) = plain(p.clone(), m, "t", false, move |r, n| match n {
            0 => go(&u),
            1 => {
                *a2.lock().unwrap() = h(r, "btn", "Archive");
                scroll("down")
            }
            2 => json!([{"a":"click","h":h(r, "chk", "Tick me")},{"a":"click","h":*a2.lock().unwrap()}]).to_string(),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 4, "{}: ({} requests)", m.0, q.len());
        let all = format!("{:?} {asked:?}", steps(&r));
        assert!(
            all.contains("not what it was")
                || all.contains("was not run: it was not yet recorded")
                || asked.iter().any(|a| a.contains("Delete everything")),
            "{}: the changed target was neither refused nor put to the guard:\n{all}",
            m.0
        );
        assert_eq!(p.evaluate("window.clicked").await.unwrap(), serde_json::Value::Null, "{}: it was not clicked", m.0);
    }
}
