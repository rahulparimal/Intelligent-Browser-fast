//! One test per place where text is cleaned (critic C104). In a real run several places see the same text, so that taking one out
//! changes nothing that a test of the whole agent could see. Here all of them are off except one:
//!
//! 1. with every place off, the scenario does put the value where it must not be (or the test would prove nothing);
//! 2. with only the one place on, the value is not there. Take the cleaning out of that place, and this fails.
//!
//! The switch (`Redaction::only`) exists in the unit tests of this crate and nowhere else.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::many_single_char_names)]

#[path = "../../tests/common/mod.rs"]
mod common;

use std::sync::{Arc, Mutex};

use common::*;
use ibos_llm::ChatRequest;
use serde_json::json;

use super::Agent;
use crate::redact::Layer;
use crate::{Guard, GuardConfig};

/// Where a value must not turn up.
#[derive(Clone, Copy, Debug)]
enum Sink {
    /// Prompts, from this one on (0 is the first).
    Prompts(usize),
    Audit,
    Steps,
    /// The questions put to the user.
    Questions,
}

struct Scene {
    task: &'static str,
    pages: Pages,
    /// Runs in the page while the model thinks about its reply number `.0`.
    meanwhile: (usize, &'static str),
    /// The replies: `(request, number of the reply, address of the site)`.
    model: fn(&ChatRequest, usize, &str) -> String,
    needles: &'static [&'static str],
}

fn scene(body: &str, model: fn(&ChatRequest, usize, &str) -> String, needles: &'static [&'static str]) -> Scene {
    Scene { task: "t", pages: vec![("/p", page("T", body))], meanwhile: (usize::MAX, ""), model, needles }
}

/// Everything `s` produced with only the layers `on`. The user approves typing private values and nothing else.
async fn run(p: &ibos_cdp::Page, base: &str, m: (&'static str, bool, bool), s: &Scene, on: &[Layer]) -> Out {
    p.navigate("about:blank").await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let audit = d.path().join("a.jsonl");
    let asked = Arc::new(Mutex::new(String::new()));
    let a = asked.clone();
    let guard = Guard::new(
        GuardConfig { audit_path: Some(audit.clone()), ..Default::default() },
        Box::new(move |r| {
            a.lock().unwrap().push_str(r);
            r.starts_with("types private")
        }),
    );
    let (model, base) = (s.model, base.to_owned());
    let llm =
        Arc::new(Thinking::new(p.clone(), s.meanwhile.0, s.meanwhile.1, move |r: &ChatRequest, n| model(r, n, &base)));
    let v = vault(d.path());
    v.lock().unwrap().set("short_secret", "Zk7#pQ9w", &["127.0.0.1"], true).unwrap();
    v.lock().unwrap().set("url_token", "tokCanary4471XYZ", &["127.0.0.1"], true).unwrap();
    let mut agent = Agent::new(p.clone(), llm.clone(), cfg(m), guard).with_vault(v);
    agent.red.only = Some(on.to_vec());
    let r = agent.run(s.task).await;
    let approvals = asked.lock().unwrap().clone();
    Out {
        prompts: llm.inner.requests().iter().map(|r| r.prompt.flatten()).collect(),
        audit: std::fs::read_to_string(&audit).unwrap(),
        steps: format!("{:?}", r.steps),
        approvals,
    }
}

fn found(o: &Out, sink: Sink, needles: &[&str]) -> Vec<String> {
    let text = match sink {
        Sink::Prompts(from) => o.prompts.iter().skip(from).cloned().collect::<Vec<_>>().join("\n"),
        Sink::Audit => o.audit.clone(),
        Sink::Steps => o.steps.clone(),
        Sink::Questions => o.approvals.clone(),
    };
    let text = without_ports(&text);
    needles.iter().filter(|n| text.contains(**n)).map(|n| (*n).to_owned()).collect()
}

/// `layer` alone keeps the value out of `sinks`, in every configuration; without any layer it is in each of them.
async fn alone(layer: Layer, s: Scene, sinks: &[Sink]) {
    together(&[layer], s, sinks).await;
}

/// The same for the places that clean together (a value that was shown before its label was used needs the page and the history).
async fn together(layers: &[Layer], s: Scene, sinks: &[Sink]) {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(s.pages.clone()).await;
    for m in MODES {
        let none = run(&p, &base, m, &s, &[]).await;
        let one = run(&p, &base, m, &s, layers).await;
        for sink in sinks {
            assert!(
                !found(&none, *sink, s.needles).is_empty(),
                "{}: the scenario does not reach {sink:?} with every layer off:\n{}\n{}\n{:?}",
                m.0,
                none.steps,
                none.approvals,
                none.prompts.last()
            );
            let left = found(&one, *sink, s.needles);
            assert!(left.is_empty(), "{}: {layers:?} left {left:?} in {sink:?}:\n{}\n{}", m.0, one.steps, one.audit);
        }
    }
}

const WHOLE: &[&str] = &["S3cr3t", "Canary 4471", "nary 4471"];

fn open_then_done(_: &ChatRequest, n: usize, base: &str) -> String {
    if n == 0 { go(&format!("{base}/p")) } else { done() }
}

/// Opens the page, clicks the button named `Go on`, finishes.
fn click_then_done(r: &ChatRequest, n: usize, base: &str) -> String {
    match n {
        0 => go(&format!("{base}/p")),
        1 => click(h(r, "btn", "Go on")),
        _ => done(),
    }
}

/// Opens the page and asks for the rows that the view does not show.
fn list_rows(r: &ChatRequest, n: usize, base: &str) -> String {
    match n {
        0 => go(&format!("{base}/p")),
        1 => json!({"a":"more","h":h(r, "+", "more similar")}).to_string(),
        _ => done(),
    }
}

/// Fourteen buttons, of which the view shows the first ones; `more` lists the rest and button `row nine` is clicked.
fn hidden_row(r: &ChatRequest, n: usize, base: &str) -> String {
    match n {
        0 => go(&format!("{base}/p")),
        1 => json!({"a":"more","h":h(r, "+", "more similar")}).to_string(),
        2 => click(h(r, "btn", "row nine")),
        _ => done(),
    }
}

fn rows(nine: &str, ten: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("<ul>");
    for i in 0..14 {
        let name = match i {
            9 => format!("Delete row nine {nine}"),
            10 => format!("{ten} row ten"),
            _ => format!("Delete item {i}"),
        };
        let _ = write!(out, "<li><button>{name}</button></li>");
    }
    out + "</ul>"
}

const PW_HTML: &str = "S3cr3t&amp;Canary 4471";

/// A page whose title is the password: `opened S3cr3t...` is the outcome of the step.
fn titled() -> Scene {
    Scene { pages: vec![("/p", page(PW_HTML, "<p>ok</p>"))], ..scene("", open_then_done, WHOLE) }
}

macro_rules! alone {
    ($($name:ident: $layer:ident, $scene:expr, $sinks:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() { alone(Layer::$layer, $scene, $sinks).await; }
    )*};
}

alone! {
    // what goes to the model
    the_task: Task, Scene { task: "log in with S3cr3t&Canary 4471", ..scene("<p>ok</p>", open_then_done, WHOLE) },
        &[Sink::Prompts(0)];
    page_text: Page, scene(&format!("<p>code {PW_HTML}</p>"), open_then_done, WHOLE), &[Sink::Prompts(0)];
    page_title: Page,
        Scene {
            meanwhile: (1, "document.title='S3cr3t&Canary 4471'"),
            ..scene("<p>ok</p>", |_, n, base| match n {
                0 => go(&format!("{base}/p")),
                1 => json!({"a":"scroll","d":"down"}).to_string(),
                _ => done(),
            }, WHOLE)
        },
        &[Sink::Prompts(0)];
    page_text_over_elements: PageAcross,
        scene("<p>S3cr3t&amp;Ca</p><p>nary 4471</p>", open_then_done, WHOLE), &[Sink::Prompts(0)];
    page_text_before_it_is_cut: Distiller,
        scene(&format!("<p>{}{PW_HTML} end</p>", "word ".repeat(45)), open_then_done, WHOLE), &[Sink::Prompts(0)];
    the_note_of_more: Note, scene(&rows(PW_HTML, "Delete"), list_rows, WHOLE), &[Sink::Prompts(0)];
    more_over_elements: MoreAcross, scene(&rows("S3cr3t&amp;Ca", "nary 4471"), list_rows, WHOLE), &[Sink::Prompts(0)];
    more_before_it_is_cut: Distiller, scene(&rows(PW_HTML, "Delete"), list_rows, WHOLE), &[Sink::Prompts(0)];
    earlier_history: History,
        Scene {
            pages: vec![
                ("/t", page("Welcome Ada Canaryson", "<p>ok</p>")),
                ("/p", page("Form", "<label>Full name <input id=n></label>")),
            ],
            ..scene("", |r, n, base| match n {
                0 => go(&format!("{base}/t")),
                1 => go(&format!("{base}/p")),
                2 => typ(h(r, "input", "Full name"), "{{private:full_name}}"),
                _ => done(),
            }, &["Ada Canaryson"])
        },
        &[Sink::Prompts(3)];

    // what is asked
    a_looked_up_name: Lookup, scene(&rows(PW_HTML, "Delete"), hidden_row, WHOLE), &[Sink::Questions];
    a_looked_up_name_over_elements: LookupAcross,
        scene(&rows("S3cr3t&amp;Ca", "nary 4471"), hidden_row, WHOLE), &[Sink::Questions];
    // what is logged
    // 4 and 4 characters of a value of 8: neither half is looked for on its own, only the two messages together show it
    dialogs_together: Dialogs,
        scene("<button onclick=\"alert('Zk7#');alert('pQ9w')\">Go on</button>", click_then_done, &["Zk7#", "pQ9w"]),
        &[Sink::Audit, Sink::Steps, Sink::Prompts(0)];
    why_the_guard_refused: Denied,
        scene(&format!("<button>Go on, delete {PW_HTML}</button>"), click_then_done, WHOLE), &[Sink::Audit, Sink::Steps];
    why_a_value_was_not_typed: NotPrepared,
        scene("<input aria-label=Field>", |r, n, base| match n {
            0 => go(&format!("{base}/p")),
            1 => typ(h(r, "input", "Field"), "{{private:S3cr3t&Canary 4471}}"),
            _ => done(),
        }, WHOLE),
        &[Sink::Audit, Sink::Steps];
    the_text_of_a_step: StepText, titled(), &[Sink::Audit, Sink::Steps];
    the_step_log: StepLog, titled(), &[Sink::Steps];
    the_audit_line: Audit, titled(), &[Sink::Audit];
    the_action: ActionText,
        scene("<p>ok</p>", |_, n, base| {
            if n == 0 { go(&format!("{base}/p?t=tokCanary4471XYZ")) } else { done() }
        }, &["tokCanary4471XYZ"]),
        &[Sink::Audit, Sink::Steps];
}

/// A button that was scrolled out of view gets another name; the model clicks it by the handle it remembers. The stateless views do not
/// show it any more, so only the name it has now, which the guard is told, holds the value. (The log goes on listing it, and its line
/// is cleaned with the page.)
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_changed_out_of_view() {
    static HANDLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    use std::sync::atomic::Ordering::SeqCst;
    let body = format!("<button>Go on</button>{}", "<p style=\"height:300px\">a line of text</p>".repeat(12));
    let s = Scene {
        meanwhile: (1, "document.querySelector('button').textContent='Delete S3cr3t&Canary 4471'"),
        ..scene(
            &body,
            |r, n, base| match n {
                0 => go(&format!("{base}/p")),
                1 => {
                    HANDLE.store(h(r, "btn", "Go on"), SeqCst);
                    r#"{"a":"scroll","d":"down"}"#.into()
                }
                2 | 3 => click(HANDLE.load(SeqCst)),
                _ => done(),
            },
            WHOLE,
        )
    };
    together(&[Layer::TargetName, Layer::Page], s, &[Sink::Questions]).await;
}

/// The browser errors that end a run while an action is carried out hold no page text today, so this one is asked directly.
#[tokio::test(flavor = "multi_thread")]
async fn the_error_that_ends_a_run() {
    let Some((_b, p)) = browser().await else { return };
    let d = tempfile::tempdir().unwrap();
    let llm = Arc::new(ibos_llm::FnLlm::new(|_: &ChatRequest, _| done()));
    let agent =
        Agent::new(p, llm, cfg(MODES[0]), Guard::deny_risky(GuardConfig::default())).with_vault(vault(d.path()));
    let e = ibos_cdp::CdpError::Connect("ws://x/?k=S3cr3t&Canary 4471".into());
    let text = agent.stop_text(&e, &std::collections::HashSet::new());
    assert!(text.contains("could not connect") && !text.contains("S3cr3t"), "{text}");
}

// ---- the cumulative page of the prompt log (7R-E) -----------------------------------------------------------------------

const ADA: &[&str] = &["Ada Canaryson", "Canaryson"];

fn scroll_json(dir: &str) -> String {
    json!({"a":"scroll","d":dir}).to_string()
}

fn gap(px: u32) -> String {
    format!("<div style=\"height:{px}px\"></div>")
}

/// Lines of text, alternating between two kinds of element (a run of equal siblings is collapsed into one line): a page long
/// enough that a few changed lines are cheaper to write than the page, so that the log appends.
fn filler(n: u32) -> String {
    use std::fmt::Write as _;
    (0..n).fold(String::new(), |mut out, i| {
        let tag = if i % 2 == 0 { "p" } else { "h4" };
        let _ = write!(out, "<{tag}>filler line {i} with a few more words to make it a line</{tag}>");
        out
    })
}

/// The page shows a value at the top, the model scrolls it out of the view, then types the label of that value (it is private from
/// then on), then looks at the top again.
fn shown_scrolled_off_then_private(r: &ChatRequest, n: usize, base: &str) -> String {
    match n {
        0 => go(&format!("{base}/p")),
        1 => scroll_json("down"),
        2 => typ(h(r, "input", "Full name"), "{{private:full_name}}"),
        3 => scroll_json("up"),
        _ => done(),
    }
}

/// The first block shows the value (it is not a secret yet), the page is scrolled and the log keeps the line, the value becomes
/// private: no request after that holds it, not in a block of the old log (which must be gone) and not in a line that the log
/// remembers of the page when the model looks at the top again (the line is cleaned like every other).
#[tokio::test(flavor = "multi_thread")]
async fn a_value_shown_in_the_first_block_then_scrolled_off_and_made_private_is_in_no_later_request() {
    together(
        &[Layer::Page, Layer::History],
        scene(
            &format!(
                "<p>Welcome back, Ada Canaryson</p>{}{}<label>Full name <input id=n></label>",
                filler(10),
                gap(450)
            ),
            shown_scrolled_off_then_private,
            ADA,
        ),
        &[Sink::Prompts(3)],
    )
    .await;
}

/// A field that is out of the view when the page puts a private value into it is cleaned when it comes back as a changed line
/// (`@=`) of the log, and when it is on screen again in a stateless prompt.
#[tokio::test(flavor = "multi_thread")]
async fn an_off_screen_field_that_gains_a_private_value_is_cleaned_in_the_changed_lines_of_the_log() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "<label>Full name <input id=a></label><label>Confirm <input id=b></label>{}{}<button onclick=\"b.value=a.value\">Copy</button>",
        filler(10),
        gap(450)
    );
    let s = Scene {
        pages: vec![("/p", page("T", &body))],
        ..scene(
            "",
            |r, n, base| match n {
                0 => go(&format!("{base}/p")),
                1 => typ(h(r, "input", "Full name"), "{{private:full_name}}"),
                2 => scroll_json("down"),
                3 => click(h(r, "btn", "Copy")),
                4 => scroll_json("up"),
                _ => done(),
            },
            ADA,
        )
    };
    let (base, _) = serve(s.pages.clone()).await;
    for m in MODES {
        let none = run(&p, &base, m, &s, &[]).await;
        let hits = found(&none, Sink::Prompts(0), s.needles);
        assert!(!hits.is_empty(), "{}: the scenario does not put the value in a prompt with every layer off", m.0);
        if m.2 {
            // in the log it is a changed line: the nearest line above the value that starts with `@` is `@=`
            let flat = none
                .prompts
                .iter()
                .find(|q| q.contains("Canaryson") && q.contains("@="))
                .expect("a request with an @= block");
            let lines: Vec<&str> = flat.lines().collect();
            let at = lines.iter().rposition(|l| l.contains("Canaryson")).unwrap();
            let marker = lines[..at].iter().rev().find(|l| l.starts_with('@')).copied();
            assert_eq!(marker, Some("@="), "{}: the value came back as {marker:?}", m.0);
        }
        let one = run(&p, &base, m, &s, &[Layer::Page]).await;
        let left = found(&one, Sink::Prompts(0), s.needles);
        assert!(left.is_empty(), "{}: the page layer alone left {left:?}:\n{:?}", m.0, one.prompts.last());
    }
}
