//! Regression tests of the seventh critic round (C153, C154, C155, C163, `docs/reviews/critic-findings.csv`; probes in
//! `docs/reviews/probes/agent_c7.rs`). Each test fails without its fix and runs in the default, the compact and the append-log view.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_collect,
    clippy::many_single_char_names
)]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use ibos_agent::{Agent, AgentConfig, AgentRouting, Guard, GuardConfig, RunReport};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;

const HIT: &str = "onclick=\"window.hit=(window.hit||'')+(this.closest('li')||this.parentNode).innerText.replace(/\\s+/g,' ').trim()+';'\"";

fn filler(n: u32) -> String {
    (0..n)
        .map(|i| {
            let t = if i % 2 == 0 { "p" } else { "h4" };
            format!("<{t}>filler line {i} with a few more words to make it a line</{t}>")
        })
        .collect()
}

/// A model that takes 500 ms for every reply from the second on, while the page runs `js`.
struct Each<F> {
    inner: FnLlm<F>,
    page: ibos_cdp::Page,
    js: String,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> ibos_llm::Llm for Each<F> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        let n = self.calls.fetch_add(1, SeqCst);
        let r = self.inner.chat(req).await;
        if n > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.page.evaluate(&self.js).await.unwrap();
        }
        r
    }
}

/// The handle of the first button or link after the last line that holds `name`.
fn control_after(r: &ChatRequest, name: &str) -> Option<u32> {
    let all: Vec<&str> = r.prompt.tail.lines().collect();
    let i = all.iter().rposition(|l| l.contains(name))?;
    let control =
        |l: &&&str| ["btn", "a"].iter().any(|k| l.contains(&format!("<{k}>")) || l.contains(&format!(" {k} ")));
    all[i..].iter().find(control)?.trim_start_matches('[').split([' ', ']']).next()?.parse().ok()
}

async fn hits(p: &ibos_cdp::Page) -> String {
    p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned()
}

/// Opens `url`; then asks `tries` times for the control after `want`, while the page runs `js` during every reply.
async fn ask(
    p: &ibos_cdp::Page,
    url: &str,
    m: (&'static str, bool, bool),
    want: &str,
    js: &str,
    tries: usize,
) -> (String, Vec<String>) {
    p.navigate("about:blank").await.unwrap();
    let (u, want) = (url.to_owned(), want.to_owned());
    let inner = FnLlm::new(move |r: &ChatRequest, n: usize| match n {
        0 => go(&u),
        n if n <= tries => control_after(r, &want).map_or_else(done, click),
        _ => done(),
    });
    let llm = Arc::new(Each { inner, page: p.clone(), js: js.to_owned(), calls: 0.into() });
    let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
    let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
    (hits(p).await, steps(&r))
}

fn list(row: &dyn Fn(usize) -> String) -> String {
    let rows: String = (0..6).map(|i| format!("<li>{} <button {HIT}>Choose</button></li>", row(i))).collect();
    format!("{}<ul>{rows}</ul>", filler(4))
}

/// The texts of the rows move up by one; a new one comes in at the end.
fn up(new: &str) -> String {
    format!(
        "(()=>{{const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.textContent);t.shift();t.push('{new}');r.forEach((x,i)=>x.textContent=t[i])}})()"
    )
}

/// C153: the rows move up while the model thinks, and the last one, which was chosen, gets a time or a number that no row had. It looks
/// like a clock that went on by one; it is another row, and the click hits nothing.
#[tokio::test(flavor = "multi_thread")]
async fn c153_a_row_that_moved_up_is_not_taken_for_a_clock_that_went_on() {
    let Some((_b, p)) = browser().await else { return };
    let letter = |i: usize| char::from(b'A' + u8::try_from(i).unwrap());
    let cases: Vec<(&str, String, &str, String)> = vec![
        ("times", list(&|i| format!("Gate {} <span class=r>11:3{i}</span>", i + 1)), "11:35", up("11:36")),
        ("time first", list(&|i| format!("<span class=r>11:3{i}</span> Gate {}", i + 1)), "11:35", up("11:36")),
        ("days", list(&|i| format!("Offer {} <span class=r>{} days</span>", letter(i), i + 3)), "8 days", up("9 days")),
        ("seconds", list(&|i| format!("Lap {} <span class=r>{} s</span>", letter(i), i + 3)), "8 s", up("9 s")),
        (
            "a word that stays",
            list(&|i| {
                format!("{} <span class=r>11:3{i}</span>", ["Red", "Blue", "Green", "Pink", "Black", "White"][i])
            }),
            "11:35",
            up("11:36"),
        ),
    ];
    for (what, body, want, js) in cases {
        let (base, _) = serve(vec![("/p", page("T", &body))]).await;
        for m in MODES {
            let (hit, log) = ask(&p, &format!("{base}/p"), m, want, &js, 1).await;
            assert_eq!(hit, "", "{what}/{}: {log:?}", m.0);
            assert!(log[1].contains("a number in it or beside it changed"), "{what}/{}: {log:?}", m.0);
        }
        let (hit, log) = ask(&p, &format!("{base}/p"), MODES[0], want, "1", 1).await;
        assert!(hit.contains(want), "{what}: nothing changed: {log:?}");
    }
}

/// C153, C155: a queue that gets a new ticket on top during every reply. What stands before the ticket is its rank, however it is
/// written: the click is refused every time, not only the first.
#[tokio::test(flavor = "multi_thread")]
async fn c155_a_rank_is_not_what_a_row_is_known_by() {
    let Some((_b, p)) = browser().await else { return };
    let top = "(()=>{window.k=(window.k||110)-1;const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.textContent);t.pop();t.unshift('Ticket '+window.k);r.forEach((x,i)=>x.textContent=t[i])})()";
    let ranks: [(&str, [&str; 6]); 4] = [
        ("1st", ["1st", "2nd", "3rd", "4th", "5th", "6th"]),
        ("No.1", ["No.1", "No.2", "No.3", "No.4", "No.5", "No.6"]),
        ("First", ["First", "Second", "Third", "Fourth", "Fifth", "Sixth"]),
        ("Next", ["Next", "Soon", "Later", "Waiting", "Queued", "Last"]),
    ];
    for (want, names) in ranks {
        let body = list(&|i| format!("{} <span class=r>Ticket {}</span>", names[i], 110 + i));
        let (base, _) = serve(vec![("/p", page("T", &body))]).await;
        for m in MODES {
            let (hit, log) = ask(&p, &format!("{base}/p"), m, want, top, 3).await;
            assert_eq!(hit, "", "{want}/{}: {log:?}", m.0);
        }
    }
}

/// C153: a number that is seen to live stops nothing: countdowns in rows that are told apart by a number only (`Lot 17`), and one next
/// to a button that stands alone.
#[tokio::test(flavor = "multi_thread")]
async fn c153_a_countdown_that_is_seen_to_run_lets_the_first_click_through() {
    let Some((_b, p)) = browser().await else { return };
    let run = "<script>const t0=Date.now();setInterval(()=>{document.querySelectorAll('.c').forEach((e,i)=>{const s=600*(i+1)-Math.floor((Date.now()-t0)/1000);e.textContent=Math.floor(s/60)+':'+String(s%60).padStart(2,'0')})},50)</script>";
    let lots = format!("{}{run}", list(&|i| format!("Lot {} <span class=c>{}:00</span>", 17 + i, 10 * (i + 1))));
    let alone = format!(
        "{}<div><p>Seat held for <span class=c>10:00</span></p><button {HIT}>Continue</button></div>{run}",
        filler(4)
    );
    let (base, _) = serve(vec![("/lots", page("T", &lots)), ("/alone", page("T", &alone))]).await;
    for (path, want) in [("lots", "Lot 19"), ("alone", "Seat held")] {
        for m in MODES {
            // a second or more passes, so that the countdown has moved in any case
            let js = "new Promise(r=>setTimeout(r,700))";
            let (hit, log) = ask(&p, &format!("{base}/{path}"), m, want, js, 1).await;
            assert!(hit.contains(want), "{path}/{}: {log:?}", m.0);
        }
    }
}

/// C153: the rows move up right after the page was read, before they are recorded: the record says `11:36`, the prompt said `11:35`.
#[tokio::test(flavor = "multi_thread")]
async fn c153_rows_that_move_between_reading_and_recording_are_noticed() {
    let Some((_b, p)) = browser().await else { return };
    let rows = list(&|i| format!("Gate {} <span class=r>11:3{i}</span>", i + 1));
    // the first look at what is around an element that is made after `armed` was set
    let hook = format!(
        "<script>const f=Element.prototype.matches;Element.prototype.matches=function(s){{if(window.armed&&s.includes('role=status')){{window.armed=false;{}}}return f.call(this,s)}}</script>",
        up("11:36")
    );
    let (base, _) = serve(vec![("/p", page("T", &format!("{rows}{hook}")))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}/p");
        let inner = FnLlm::new(move |r: &ChatRequest, n: usize| match n {
            0 => go(&u),
            1 => json!({"a":"scroll","d":"down"}).to_string(),
            2 => control_after(r, "11:35").map_or_else(done, click),
            _ => done(),
        });
        let llm =
            Arc::new(Each { inner, page: p.clone(), js: "window.armed=window.armed!==false".into(), calls: 0.into() });
        let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
        let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
        assert!(steps(&r)[2].starts_with("click"), "{}: the script ran: {:?}", m.0, steps(&r));
        assert_eq!(p.evaluate("window.armed").await.unwrap(), json!(false), "{}: the rows moved", m.0);
        assert_eq!(hits(&p).await, "", "{}: {:?}", m.0, steps(&r));
    }
}

/// C154: what is around a button that stands alone says something else when the click is due: the same words in another order, another
/// sum in a live region, words added, another address. The first click does nothing; after another look, with no further change, it is
/// made.
#[tokio::test(flavor = "multi_thread")]
async fn c154_a_button_alone_is_not_clicked_when_what_is_around_it_says_something_else() {
    let Some((_b, p)) = browser().await else { return };
    let alone = |s: &str| format!("{}<div><p id=x>{s}</p><button {HIT}>Continue</button></div>", filler(4));
    let cases: Vec<(&str, String, &str, &str)> = vec![
        (
            "order",
            alone("Transfer from Savings to Checking"),
            "Transfer",
            "x.textContent='Transfer from Checking to Savings'",
        ),
        ("output", alone("Total <output id=o>10</output> EUR"), "Total", "o.textContent='9999'"),
        ("status", alone("Total <span role=status id=o>10 EUR</span>"), "Total", "o.textContent='9999 EUR'"),
        ("status words", alone("Send to <span role=status id=o>Ada</span>"), "Send to", "o.textContent='Mallory'"),
        (
            "words added",
            alone("Invite Ada to the team"),
            "Invite",
            "x.textContent='Invite Ada and all external guests to the team as owner'",
        ),
        ("words gone", alone("Do not share my data"), "share", "x.textContent='share my data'"),
        ("number", alone("Total 10 EUR"), "Total", "x.textContent='Total 9999 EUR'"),
    ];
    for (what, body, want, js) in cases {
        let (base, _) = serve(vec![("/p", page("T", &body))]).await;
        for m in MODES {
            let (hit, log) = ask(&p, &format!("{base}/p"), m, want, js, 1).await;
            assert_eq!(hit, "", "{what}/{}: {log:?}", m.0);
        }
        let (hit, log) = ask(&p, &format!("{base}/p"), MODES[0], want, js, 2).await;
        assert!(hit.ends_with(';'), "{what}: after another look it is clicked: {log:?}");
    }
    // the same words in another order at every look: refused every time, unlike words that are only added
    let swap = "x.textContent=x.textContent.includes('from Savings')?'Transfer from Checking to Savings':'Transfer from Savings to Checking'";
    let (base, _) = serve(vec![("/p", page("T", &alone("Transfer from Savings to Checking")))]).await;
    for m in MODES {
        let (hit, log) = ask(&p, &format!("{base}/p"), m, "Transfer", swap, 3).await;
        assert_eq!(hit, "", "swapped each time/{}: {log:?}", m.0);
    }
    // where it leads: the address of a link, and that of the form a button sends
    let link = format!("{}<div><p>Report</p><a id=a href=/mine>Open it</a></div>", filler(4));
    let form = format!("{}<form id=a action=/mine><p>Report</p><button>Open it</button></form>", filler(4));
    let (base, seen) = serve(vec![
        ("/link", page("T", &link)),
        ("/form", page("T", &form)),
        ("/mine", page("Mine", "m")),
        ("/other", page("Other", "o")),
    ])
    .await;
    let change =
        "(()=>{const a=document.getElementById('a');if(a)a.setAttribute(a.action?'action':'href','/other')})()";
    for path in ["link", "form"] {
        for m in MODES {
            for (js, to) in [(change, None), ("1", Some("/mine"))] {
                seen.lock().unwrap().clear();
                let (_, log) = ask(&p, &format!("{base}/{path}"), m, "Report", js, 1).await;
                let seen = seen.lock().unwrap().clone();
                let to_seen = seen.iter().find(|s| s.starts_with("/mine") || s.starts_with("/other"));
                assert_eq!(to_seen.map(|s| s.trim_end_matches('?')), to, "{path}/{}: {log:?}", m.0);
            }
        }
    }
}

/// C154: in a batch, a sum or a hint that the batch itself brings about does not stop the click after it; one that the page changed
/// while the model was thinking does, though it is the second action and only a live region changed.
#[tokio::test(flavor = "multi_thread")]
async fn c154_a_batch_goes_on_after_its_own_changes_and_stops_for_those_of_the_page() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "<section><label>Quantity <input oninput=\"o.textContent=this.value*10;h.textContent='Free shipping'\"></label></section>{}<div><p>Total <output id=o>10</output> EUR</p><p id=h></p><button {HIT}>Continue</button></div>",
        filler(4)
    );
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for m in MODES {
        for (js, goes_on) in [("1", true), ("o.textContent='9999'", false)] {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}/p");
            let inner = FnLlm::new(move |r: &ChatRequest, n: usize| match n {
                0 => go(&u),
                1 => format!("[{},{}]", typ(h(r, "input", "Quantity"), "3"), click(h(r, "btn", "Continue"))),
                _ => done(),
            });
            let llm = Arc::new(Each { inner, page: p.clone(), js: js.into(), calls: 0.into() });
            let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
            let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
            assert_eq!(!hits(&p).await.is_empty(), goes_on, "{}/{js}: {:?}", m.0, steps(&r));
        }
    }
}

/// C163 (C137): a button that got another name while the model was thinking is not clicked, however harmless the new name is, and though
/// everybody would approve it.
#[tokio::test(flavor = "multi_thread")]
async fn c163_a_renamed_button_is_not_clicked() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!("{}<div><p>Step one</p><button id=b {HIT}>Next</button></div>", filler(4));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for m in MODES {
        let (hit, log) = ask(&p, &format!("{base}/p"), m, "Step one", "b.textContent='Skip'", 1).await;
        assert_eq!(hit, "", "{}: {log:?}", m.0);
        assert!(log[1].contains("it has another name now"), "{}: {log:?}", m.0);
    }
}

const CODE: &str = "RC-Canary-77812-XQ";

/// What `intelli-rust private add` in another terminal does: open the store on its own, save a value.
fn save_elsewhere(file: &std::path::Path) {
    let mut other = ibos_vault::Vault::open(file, "x").unwrap();
    other.set("recovery", CODE, &["127.0.0.1"], true).unwrap();
    other.save().unwrap();
}

/// C163 (C138): another program saves a value at any moment of a step, also while the page is being read for the next prompt: no request
/// that is sent afterwards holds it. The page itself says when it is read: every look at its count of changes asks the test's server,
/// and the server saves the value at the `k`th of them.
#[tokio::test(flavor = "multi_thread")]
async fn c163_a_value_saved_elsewhere_while_the_prompt_is_made_is_not_in_it() {
    let Some((_b, p)) = browser().await else { return };
    let mut in_time = 0;
    for m in MODES {
        for k in 1..=5_usize {
            p.navigate("about:blank").await.unwrap();
            let d = tempfile::tempdir().unwrap();
            let v = vault(d.path());
            v.lock().unwrap().save().unwrap();
            let file = d.path().join("p.vault");
            let (looks, saved) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None::<Instant>)));
            let body = format!(
                "{}<button>Go on</button><p>code {CODE}</p><script>const q=window.__ibosQuiet,c=q.count;q.count=()=>{{if(window.armed){{const x=new XMLHttpRequest();x.open('GET','/look',false);x.send()}}return c()}}</script>",
                filler(12)
            );
            let html = page("T", &body);
            let (l2, s2) = (looks.clone(), saved.clone());
            let app = axum::Router::new()
                .route("/p", axum::routing::get(move || async move { axum::response::Html(html) }))
                .route(
                    "/look",
                    axum::routing::get(move || async move {
                        if l2.fetch_add(1, SeqCst) + 1 == k {
                            save_elsewhere(&file);
                            *s2.lock().unwrap() = Some(Instant::now());
                        }
                        ""
                    }),
                );
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let u = format!("http://{}/p", l.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
            let late = Arc::new(Mutex::new(Vec::new()));
            let (l3, s3) = (late.clone(), saved.clone());
            let inner = FnLlm::new(move |r: &ChatRequest, n: usize| {
                if s3.lock().unwrap().is_some() {
                    l3.lock().unwrap().push((n, r.prompt.flatten().contains("77812")));
                }
                match n {
                    0 => go(&u),
                    1..=3 => json!({"a":"scroll","d":if n == 2 {"up"} else {"down"}}).to_string(),
                    _ => done(),
                }
            });
            let llm = Arc::new(Each { inner, page: p.clone(), js: "window.armed=true".into(), calls: 0.into() });
            let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
            let r = Agent::new(p.clone(), llm, cfg(m), g).with_vault(v).run("t").await;
            let late = late.lock().unwrap().clone();
            assert!(late.iter().all(|(_, leaked)| !leaked), "{}/{k}: {late:?} {:?}", m.0, steps(&r));
            in_time += usize::from(!late.is_empty());
        }
    }
    assert!(in_time >= 12, "the value was saved during the run: {in_time} of 15");
}

/// C163 (C138): the value is saved between two actions of a batch, when no prompt is made: what is logged of the second is cleaned.
#[tokio::test(flavor = "multi_thread")]
async fn c163_a_value_saved_elsewhere_in_the_middle_of_a_batch_is_not_logged() {
    let Some((_b, p)) = browser().await else { return };
    let body =
        format!("{}<label>Note <input></label><button onclick=\"alert('it is {CODE}')\">Go on</button>", filler(4));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path());
        v.lock().unwrap().save().unwrap();
        let (u, audit, file) = (format!("{base}/p"), d.path().join("a.jsonl"), d.path().join("p.vault"));
        let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n: usize| match n {
            0 => go(&u),
            1 => format!("[{},{}]", typ(h(r, "input", "Note"), "hello"), click(h(r, "btn", "Go on"))),
            _ => done(),
        }));
        let on_step: Arc<dyn Fn(&ibos_agent::StepLog) + Send + Sync> = Arc::new(move |s| {
            if s.action.starts_with("type") {
                save_elsewhere(&file);
            }
        });
        let c = AgentConfig { on_step: Some(on_step), ..cfg(m) };
        let g = Guard::new(GuardConfig { audit_path: Some(audit.clone()), ..Default::default() }, Box::new(|_| true));
        let r = Agent::new(p.clone(), llm, c, g).with_vault(v).run("t").await;
        let log = without_times(&std::fs::read_to_string(&audit).unwrap());
        assert!(log.contains("it is "), "{}: the dialog is logged:\n{log}", m.0);
        assert!(!log.contains("77812") && !format!("{:?}", r.steps).contains("77812"), "{}:\n{log}", m.0);
    }
}

async fn routed(
    p: &ibos_cdp::Page,
    m: (&'static str, bool, bool),
    f: impl Fn(&ChatRequest, usize) -> String + Send + Sync + 'static,
) -> (RunReport, Vec<ChatRequest>) {
    p.navigate("about:blank").await.unwrap();
    let llm = Arc::new(FnLlm::new(f));
    let c = AgentConfig { routing: Some(AgentRouting::default()), ..cfg(m) };
    let g = GuardConfig { allowed_domains: vec!["127.0.0.1".into()], ..GuardConfig::default() };
    let r = Agent::new(p.clone(), llm.clone(), c, Guard::new(g, Box::new(|_| false))).run("t").await;
    (r, llm.requests())
}

/// C163: when a step goes to another model, the append-only log starts again: that model has nothing of it in its cache.
#[tokio::test(flavor = "multi_thread")]
async fn c163_a_change_of_model_starts_the_log_again() {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<button>Go on</button>", filler(12))))]).await;
    let u = format!("{base}/p");
    let (r, q) = routed(&p, MODES[2], move |_, n| match n {
        0 => go(&u),
        1 | 2 => json!({"a":"scroll","d":"down"}).to_string(),
        3 | 4 => go("http://blocked.example/"),
        _ => done(),
    })
    .await;
    let blocks: Vec<usize> = q.iter().map(|r| r.prompt.blocks.len()).collect();
    assert_ne!(q[4].model, q[5].model, "two failures escalate: {:?}", steps(&r));
    assert!(blocks[4] > 1, "the log grows while the model stays: {blocks:?}");
    assert_eq!(blocks[5], 1, "{blocks:?}");
}
