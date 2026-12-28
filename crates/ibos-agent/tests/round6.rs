//! Regression tests of the sixth critic round (C137, C138, C151, `docs/reviews/critic-findings.csv`; probes in
//! `docs/reviews/probes/agent_c6.rs`). Each test fails without its fix and runs in the default, the compact and the append-log view.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_collect,
    clippy::many_single_char_names
)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use ibos_agent::{Agent, Guard, GuardConfig};
use ibos_llm::ChatRequest;

fn filler(n: u32) -> String {
    (0..n)
        .map(|i| {
            let t = if i % 2 == 0 { "p" } else { "h4" };
            format!("<{t}>filler line {i} with a few more words to make it a line</{t}>")
        })
        .collect()
}

/// Writes the text of the rows into each other, in reverse: the elements stay, their rows are others.
const REVERSE: &str = "(()=>{const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.innerHTML).reverse();r.forEach((x,i)=>x.innerHTML=t[i])})()";

/// The handle of the first control after the last line that holds `name`.
fn control_after(r: &ChatRequest, name: &str) -> Option<u32> {
    let all: Vec<&str> = r.prompt.tail.lines().collect();
    let i = all.iter().rposition(|l| l.contains(name))?;
    let control =
        |l: &&&str| ["btn", "chk"].iter().any(|k| l.contains(&format!("<{k}>")) || l.contains(&format!(" {k} ")));
    all[i..].iter().find(control)?.trim_start_matches('[').split([' ', ']']).next()?.parse().ok()
}

async fn hits(p: &ibos_cdp::Page) -> String {
    p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned()
}

/// One click on the control after `want`; the page runs `js` while the model thinks about it. If the click was refused, the model
/// looks again and clicks again. Returns what was hit by the first click and by both, and the steps.
async fn clicked_twice(
    p: &ibos_cdp::Page,
    url: &str,
    m: (&'static str, bool, bool),
    want: &str,
    js: &'static str,
) -> (String, String, Vec<String>) {
    p.navigate("about:blank").await.unwrap();
    let (u, want, first) = (url.to_owned(), want.to_owned(), Arc::new(Mutex::new(None)));
    let (f2, p2) = (first.clone(), p.clone());
    let look = move |r: &ChatRequest, n: usize| match n {
        0 => go(&u),
        1 | 2 if n == 1 || f2.lock().unwrap().as_deref() == Some("") => {
            control_after(r, &want).map_or_else(done, click)
        }
        _ => done(),
    };
    let llm = Peek { inner: Thinking::new(p.clone(), 1, js, look), page: p2, first: first.clone(), calls: 0.into() };
    let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
    let r = Agent::new(p.clone(), Arc::new(llm), cfg(m), g).run("t").await;
    let one = first.lock().unwrap().clone().unwrap_or_default();
    (one, hits(p).await, steps(&r))
}

/// Notes, before the third reply, what the page was clicked on so far.
struct Peek<L> {
    inner: L,
    page: ibos_cdp::Page,
    first: Arc<Mutex<Option<String>>>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl<L: ibos_llm::Llm> ibos_llm::Llm for Peek<L> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
            let h = hits(&self.page).await;
            *self.first.lock().unwrap() = Some(h);
        }
        // a page that changes by itself does so during every reply
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        self.inner.chat(req).await
    }
}

/// C137: rows that a re-sort while the model thinks writes into each other. What tells them apart is one letter, a symbol, a `<time>`,
/// a number beside a rank that stays, a picture, a heading; the rows are list items, table rows, `div`s, or held together by nothing.
/// The first click hits nothing; after another look the wanted row is reached. With no change the first click is made.
#[tokio::test(flavor = "multi_thread")]
async fn c137_a_resorted_row_never_takes_the_click_whatever_tells_the_rows_apart() {
    let Some((_b, p)) = browser().await else { return };
    let btn = |label: &str, up: &str| {
        format!("<button onclick=\"window.hit=(window.hit||'')+({up}).textContent.trim()+';'\">{label}</button>")
    };
    let li = "this.closest('li').querySelector('.r')";
    let list = |cells: Vec<String>| -> String {
        let rows: String = cells.iter().map(|c| format!("<li>{c} {}</li>", btn("Choose", li))).collect();
        format!("<ul>{rows}</ul>")
    };
    let r = |s: String| format!("<span class=r>{s}</span>");
    let six = |f: &dyn Fn(usize) -> String| (0..6).map(f).collect::<Vec<String>>();
    let letter = |i: usize| char::from(b'A' + i as u8);
    let ticket = |i: usize| format!("Ticket {}", 110 + i);
    let cases: Vec<(&str, String, &str)> = vec![
        ("rank", list(six(&|i| format!("Place {} {}", i + 1, r(ticket(i))))), "Ticket 112"),
        ("letter", list(six(&|i| r(format!("Seat {}", letter(i))))), "Seat C"),
        ("sizes", list(["S", "M", "L", "X"].iter().map(|c| r(format!("Size {c}"))).collect()), "Size M"),
        ("time", list(six(&|i| r(format!("Slot <time>{}:30</time>", 9 + i)))), "11:30"),
        ("minutes", list(six(&|i| format!("Slot {} {}", letter(i), r(format!("<time>11:3{i}</time>"))))), "11:32"),
        ("live", list(six(&|i| r(format!("Slot <output>gate {}</output>", letter(i))))), "gate C"),
        ("stars", list((1..6).map(|i| r(format!("Rated ({})", "★".repeat(i)))).collect()), "Rated (★★)"),
        ("sign", list(["-7", "+5", "-5", "+7"].iter().map(|c| r(format!("Change {c}"))).collect()), "Change +5"),
        (
            "table",
            format!(
                "<table>{}</table>",
                six(&|i| format!(
                    "<tr><td>{}</td><td>{}</td><td>x {}</td><td>x <button>Delete {}</button></td></tr>",
                    i + 1,
                    r(ticket(i)),
                    btn(&format!("Edit {}", i + 1), "this.closest('tr').querySelector('.r')"),
                    i + 1
                ))
                .concat()
            ),
            "Ticket 112",
        ),
        (
            "row number in the name",
            format!(
                "<div>{}</div>",
                six(&|i| format!(
                    "<div>{} <input type=checkbox aria-label=\"Select row {}\" onclick=\"window.hit=(window.hit||'')+this.parentNode.querySelector('.r').textContent+';'\"></div>",
                    r(format!("Seat {}", letter(i))),
                    i + 1
                ))
                .concat()
            ),
            "Seat C",
        ),
        (
            "flat",
            six(&|i| {
                format!("<p class=r>Seat {}</p>{}", letter(i), btn("Choose", "this.previousElementSibling"))
            })
            .concat(),
            "Seat C",
        ),
        (
            "heading over a group",
            six(&|i| {
                format!(
                    "<section><h3 class=r>Order {}</h3><div>{} <button>Track</button></div></section>",
                    110 + i,
                    btn("Cancel", "this.closest('section').querySelector('.r')")
                )
            })
            .concat(),
            "Order 112",
        ),
        (
            "heading beside a group",
            six(&|i| {
                format!(
                    "<h3 class=r>Order {}</h3><div>{} <button>Track</button></div>",
                    110 + i,
                    btn("Cancel", "this.parentNode.previousElementSibling")
                )
            })
            .concat(),
            "Order 112",
        ),
    ];
    for (what, body, want) in cases {
        let (base, _) = serve(vec![("/p", page("T", &format!("{}{body}", filler(4))))]).await;
        let url = format!("{base}/p");
        for m in MODES {
            let (first, all, log) = clicked_twice(&p, &url, m, want, REVERSE).await;
            assert_eq!(first, "", "{what}/{}: wanted {want}: {log:?}", m.0);
            // (the log shows only the lines that changed, and the script reads no further back)
            let unread = m.2 && all.is_empty();
            assert!(
                unread || all.ends_with(&format!("{want};")),
                "{what}/{}: after another look {want} is hit, not {all:?}: {log:?}",
                m.0
            );
            let (first, _, log) = clicked_twice(&p, &url, m, want, "1").await;
            assert!(first.ends_with(&format!("{want};")), "{what}/{}: nothing changed, {first:?}: {log:?}", m.0);
        }
    }
}

/// C137: what changes in a row by itself does not make it another row for good. A countdown is let through at once; a price that
/// changes with every look is refused once, not always; the row of a ticket that nobody has seen is refused each time.
#[tokio::test(flavor = "multi_thread")]
async fn c137_a_countdown_or_a_live_price_in_a_row_does_not_block_it() {
    let Some((_b, p)) = browser().await else { return };
    let rows = |f: &dyn Fn(usize) -> String| -> String {
        (0..4).map(|i| format!("<li>{} <button onclick=\"window.hit=(window.hit||'')+this.closest('li').id+';'\">Bid</button></li>", f(i)).replacen("<li>", &format!("<li id=n{i}>"), 1)).collect()
    };
    let name = |i: usize| ["Kettle", "Lamp", "Chair", "Table"][i];
    let every = |js: &str| format!("<script>let k=0;setInterval(()=>{{k++;{js}}},100)</script>");
    let countdown = format!(
        "<ul>{}</ul><script>const t0=Date.now();setInterval(()=>{{document.querySelectorAll('.c').forEach((e,i)=>{{const s=600*(i+1)-Math.floor((Date.now()-t0)/1000);e.textContent=Math.floor(s/60)+':'+String(s%60).padStart(2,'0')}})}},50)</script>",
        rows(&|i| format!("{} <span class=c>{}:00</span>", name(i), 10 * (i + 1)))
    );
    let price = format!(
        "<ul>{}</ul>{}",
        rows(&|i| format!("{} <span class=c>{}</span>", name(i), 1000 * (i + 1))),
        every("document.querySelectorAll('.c').forEach((e,i)=>{e.textContent=1000*(i+1)+k})")
    );
    let tickets = format!(
        "<ul>{}</ul>{}",
        rows(&|i| format!("Place {} <span class=c>Ticket {}</span>", i + 1, 1000 * (i + 1))),
        every("document.querySelectorAll('.c').forEach((e,i)=>{e.textContent='Ticket '+(1000*(i+1)+k)})")
    );
    let (base, _) = serve(vec![
        ("/countdown", page("T", &countdown)),
        ("/price", page("T", &price)),
        ("/tickets", page("T", &tickets)),
    ])
    .await;
    for (path, want, first_hits, then_hits) in
        [("countdown", "Lamp", "n1;", "n1;"), ("price", "Lamp", "", "n1;"), ("tickets", "Place 2", "", "")]
    {
        for m in MODES {
            let (first, all, log) = clicked_twice(&p, &format!("{base}/{path}"), m, want, "1").await;
            assert_eq!((first.as_str(), all.as_str()), (first_hits, then_hits), "{path}/{}: {log:?}", m.0);
        }
    }
}

/// C137: the user takes their time to approve a click, and the page re-sorts meanwhile: what they said yes to is not clicked any more.
#[tokio::test(flavor = "multi_thread")]
async fn c137_a_resort_while_the_user_is_asked_stops_the_approved_click() {
    let Some((_b, p)) = browser().await else { return };
    let rows: String = ["A", "B", "C", "D"]
        .iter()
        .map(|c| format!("<li><span class=r>Seat {c}</span> <button onclick=\"window.hit=(window.hit||'')+this.closest('li').textContent.trim()+';'\">Buy now</button></li>"))
        .collect();
    let script = format!(
        "<script>addEventListener('load',()=>setTimeout(()=>{{window.go=1}},0));window.sort=()=>{REVERSE}</script>"
    );
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<ul>{rows}</ul>{script}", filler(4))))]).await;
    for m in MODES {
        for resort in [true, false] {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}/p");
            let llm = Arc::new(ibos_llm::FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1 => click(control_after(r, "Seat B").unwrap()),
                _ => done(),
            }));
            let (p2, rt) = (p.clone(), tokio::runtime::Handle::current());
            let ask = move |_: &str| {
                let js = if resort { "sort()" } else { "1" };
                let p3 = p2.clone();
                tokio::task::block_in_place(|| {
                    rt.block_on(async {
                        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                        p3.evaluate(js).await.unwrap();
                    });
                });
                true
            };
            let g = Guard::new(GuardConfig::default(), Box::new(ask));
            let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
            let hit = hits(&p).await;
            if resort {
                assert_eq!(hit, "", "{}: {:?}", m.0, steps(&r));
            } else {
                assert!(hit.contains("Seat B"), "{}: {hit:?} {:?}", m.0, steps(&r));
            }
        }
    }
}

/// C151: why `c129_a_resort_between_reading_the_page_and_recording_the_rows_is_noticed` failed now and then. Its page re-sorts inside
/// the script that takes the first identity, and the count of changes was read in that same script, before the observer had been told:
/// the new row went out under the old count and passed for the row that was shown. It took the clicked row to be the one recorded first,
/// which the order of up to 24 calls at once decides. Here the page re-sorts exactly when the clicked row is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn c151_a_resort_in_the_middle_of_recording_the_clicked_row_is_noticed() {
    let Some((_b, p)) = browser().await else { return };
    let rows: String = ["Ada", "Bob", "Cleo", "Dora", "Eve"]
        .iter()
        .map(|c| format!("<li><span class=r>Customer {c}</span> <button onclick=\"window.hit=(window.hit||'')+this.closest('li').textContent.trim()+';'\">Archive</button></li>"))
        .collect();
    let hook = format!(
        "<script>const f=Element.prototype.matches;let on=true;Element.prototype.matches=function(s){{const li=this.closest('li');if(on&&s.includes('role=status')&&li&&li.textContent.includes('Bob')){{on=false;{REVERSE}}}return f.call(this,s)}}</script>"
    );
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<ul>{rows}</ul>{hook}", filler(4))))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}/p");
        // the reply takes a while: the rows are recorded beside it
        let llm = Arc::new(Thinking::new(p.clone(), 1, "1", move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => click(control_after(r, "Customer Bob").unwrap()),
            _ => done(),
        }));
        let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
        let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
        assert!(steps(&r)[1].contains("was not run"), "{}: {:?}", m.0, steps(&r));
        assert_eq!(hits(&p).await, "", "{}: {:?}", m.0, steps(&r));
    }
}

const CODE: &str = "RC-Canary-77812-XQ";

/// What `intelli-rust private add` in another terminal does: open the store on its own, save a value.
fn save_elsewhere(file: &std::path::Path, value: &str) {
    let mut other = ibos_vault::Vault::open(file, "x").unwrap();
    other.set("recovery", value, &["127.0.0.1"], true).unwrap();
    other.save().unwrap();
}

/// C138: a value that another program saves in the store while the model thinks is in no later prompt, also when the task and the
/// history hold it, and not in what is logged of that step.
#[tokio::test(flavor = "multi_thread")]
async fn c138_a_value_saved_by_another_program_during_the_run_is_in_no_later_prompt() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "{}<button onclick=\"alert('it is {CODE}')\">Go on</button><button>Say {CODE}</button><p>code {CODE}</p>",
        filler(12)
    );
    let (base, _) = serve(vec![("/p", page(&format!("T {CODE}"), &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path());
        v.lock().unwrap().save().unwrap();
        let file = d.path().join("p.vault");
        assert!(file.exists());
        let (u, audit) = (format!("{base}/p"), d.path().join("a.jsonl"));
        let llm = Arc::new(ibos_llm::FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => {
                save_elsewhere(&file, CODE);
                click(h(r, "btn", "Go on"))
            }
            2 | 3 => click(h(r, "btn", "Go on")),
            _ => done(),
        }));
        let g = Guard::new(GuardConfig { audit_path: Some(audit.clone()), ..Default::default() }, Box::new(|_| true));
        let r = Agent::new(p.clone(), llm.clone(), cfg(m), g).with_vault(v).run(&format!("t, use {CODE}")).await;
        let q: Vec<String> = llm.requests().iter().map(|r| r.prompt.flatten()).collect();
        assert_eq!(q.len(), 5, "{}: {:?}", m.0, steps(&r));
        assert!(q[1].contains("77812"), "{}: it is shown before it is saved", m.0);
        for (i, q) in q.iter().enumerate().skip(2) {
            assert!(!q.contains("77812"), "{}: request {i} holds the value:\n{q}", m.0);
            assert!(q.contains("[private:recovery]"), "{}: request {i} shows the page", m.0);
        }
        // the dialog of the click that was asked for when the value was saved
        let log = without_times(&std::fs::read_to_string(&audit).unwrap());
        let late: Vec<&str> = log.lines().filter(|l| l.contains("it is ")).collect();
        assert!(!late.is_empty() && late.iter().all(|l| !l.contains("77812")), "{}: {late:?}", m.0);
    }
}

/// C138: what cannot be read any more (another store under the same name) ends the run: no prompt goes out that may hold a value.
#[tokio::test(flavor = "multi_thread")]
async fn c138_a_store_that_cannot_be_read_any_more_ends_the_run() {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(vec![("/p", page("T", "<button>Go on</button>"))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path());
        v.lock().unwrap().save().unwrap();
        let (u, file) = (format!("{base}/p"), d.path().join("p.vault"));
        let llm = Arc::new(ibos_llm::FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => {
                std::fs::remove_file(&file).unwrap();
                ibos_vault::Vault::create(&file, "y", ibos_vault::KdfParams::light()).unwrap();
                click(h(r, "btn", "Go on"))
            }
            _ => done(),
        }));
        let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
        let r = Agent::new(p.clone(), llm.clone(), cfg(m), g).with_vault(v).run("t").await;
        assert!(matches!(r.stop, ibos_agent::StopReason::PrivateData(_)), "{}: {:?}", m.0, r.stop);
        assert_eq!(llm.requests().len(), 2, "{}", m.0);
    }
}

/// C149: a page tells the saved password in pieces, one per dialog, with words before each: no request, and no audit log, holds every
/// piece. Dialogs that spell nothing are told as before. The same when the value is saved only after the dialogs were shown.
#[tokio::test(flavor = "multi_thread")]
async fn c149_pieces_of_a_value_in_dialogs_with_words_before_them_are_not_all_told() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!(
        "{}<button onclick=\"window.i=(window.i||0)+1;alert('Part '+i+': '+P[i-1])\">Go on</button><script>P=['S3cr3t','&Canar','y 4471','thank you']</script>",
        filler(12)
    );
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    let pieces = ["S3cr3t", "&Canar", "y 4471"];
    for m in MODES {
        for late in [false, true] {
            p.navigate("about:blank").await.unwrap();
            let d = tempfile::tempdir().unwrap();
            let v = if late {
                let light = ibos_vault::KdfParams::light();
                Arc::new(Mutex::new(ibos_vault::Vault::create(&d.path().join("p.vault"), "x", light).unwrap()))
            } else {
                vault(d.path())
            };
            let (u, audit, v2) = (format!("{base}/p"), d.path().join("a.jsonl"), v.clone());
            let llm = Arc::new(ibos_llm::FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1..=4 => click(h(r, "btn", "Go on")),
                5 if late => {
                    v2.lock().unwrap().set("password", PW, &["127.0.0.1"], true).unwrap();
                    json_scroll()
                }
                _ => done(),
            }));
            let g =
                Guard::new(GuardConfig { audit_path: Some(audit.clone()), ..Default::default() }, Box::new(|_| true));
            let r = Agent::new(p.clone(), llm.clone(), cfg(m), g).with_vault(v).run("t").await;
            let q: Vec<String> = llm.requests().iter().map(|r| r.prompt.flatten()).collect();
            let all = |s: &String| pieces.iter().all(|x| s.contains(x));
            assert_eq!(q.len(), if late { 7 } else { 6 }, "{}: {:?}", m.0, steps(&r));
            if late {
                assert!(all(&q[5]), "{}: the script shows them", m.0);
                assert!(!all(&q[6]), "{}: the value is private now:\n{}", m.0, q[6]);
            } else {
                let bad: Vec<usize> = (0..q.len()).filter(|&i| all(&q[i])).collect();
                assert!(bad.is_empty(), "{}: every piece in {bad:?}:\n{}", m.0, q[bad[0]]);
                assert!(!all(&std::fs::read_to_string(&audit).unwrap()), "{}: every piece in the audit log", m.0);
                assert!(q[5].contains("Part 4: thank you"), "{}: other dialogs are told:\n{}", m.0, q[5]);
            }
        }
    }
}

fn json_scroll() -> String {
    r#"{"a":"scroll","d":"down"}"#.into()
}
