//! Round 6 probes (critic): the fixes for C117-C135. Copy to crates/ibos-agent/tests/c6.rs and run
//! `INTELLI_NO_SANDBOX=1 cargo test -p ibos-agent --test c6 -- --nocapture --test-threads 1`.
//! The probes print what they find; they do not assert.
#![allow(dead_code, unused, clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
mod common;
use common::*;
use ibos_agent::{Agent, Guard, GuardConfig};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn filler(n: u32) -> String {
    (0..n).map(|i| { let t = if i % 2 == 0 { "p" } else { "h4" };
        format!("<{t}>filler line {i} with a few more words to make it a line</{t}>") }).collect()
}
const HIT: &str = "onclick=\"window.hit=(window.hit||'')+this.closest('li').textContent.trim()+';'\"";
const REVERSE: &str = "(()=>{const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.innerHTML).reverse();r.forEach((x,i)=>x.innerHTML=t[i])})()";

/// The page runs `js` 1.2 s into the second reply (the identities beside the reply are taken by then).
struct Slow<F> { inner: FnLlm<F>, page: ibos_cdp::Page, js: String, at: usize, calls: std::sync::atomic::AtomicUsize }
#[async_trait::async_trait]
impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> ibos_llm::Llm for Slow<F> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == self.at {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            self.page.evaluate(&self.js).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.inner.chat(req).await
    }
}
/// The handle of the first button after the last line that holds `name`.
fn button_after(r: &ChatRequest, name: &str) -> Option<u32> {
    let all: Vec<&str> = r.prompt.tail.lines().collect();
    let i = all.iter().rposition(|l| l.contains(name))?;
    all[i..].iter().find(|l| l.contains("<btn>") || l.contains(" btn "))?.trim_start_matches('[').split([' ', ']']).next()?.parse().ok()
}

/// S1 (C129): rows re-sorted while the model thinks; what tells them apart is not a word of two letters, nor the whole set of numbers.
#[tokio::test(flavor = "multi_thread")]
async fn s1_resort_of_rows_the_identity_cannot_tell_apart() {
    let (_b, p) = browser().await.unwrap();
    let li = |cells: Vec<String>| -> String { cells.iter().map(|c| format!("<li>{c} <button {HIT}>Choose</button></li>")).collect() };
    let r = |s: String| format!("<span class=r>{s}</span>");
    let cases: Vec<(&str, String, &str)> = vec![
        ("ticket number (control)", li((0..6).map(|i| r(format!("Ticket {}", 110 + i))).collect()), "Ticket 112"),
        ("rank stays, ticket moves", li((0..6).map(|i| format!("Place {} {}", i + 1, r(format!("Ticket {}", 110 + i)))).collect()), "Ticket 112"),
        ("one-letter name", li(["A", "B", "C", "D", "E", "F"].iter().map(|c| r(format!("Seat {c}"))).collect()), "Seat C"),
        ("sizes", li(["S", "M", "L", "X"].iter().map(|c| r(format!("Size {c}"))).collect()), "Size M"),
        ("time element", li((0..6).map(|i| r(format!("Slot <time>{}:30</time>", 9 + i))).collect()), "11:30"),
        ("stars", li((1..6).map(|i| r(format!("Rated {}", "★".repeat(i)))).collect()), "Rated ★★"),
        ("minus sign", li(["+5", "-5", "+7", "-7"].iter().map(|c| r(format!("Change {c}"))).collect()), "Change +5"),
    ];
    for (what, rows, want) in cases {
        let (base, _) = serve(vec![("/p", page("T", &format!("{}<ul>{rows}</ul>", filler(4))))]).await;
        for m in MODES {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}/p");
            let want2 = want.to_owned();
            let llm = Arc::new(Slow { inner: FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u), 1 => button_after(r, &want2).map_or_else(done, click), _ => done() }),
                page: p.clone(), js: REVERSE.into(), at: 1, calls: 0.into() });
            let r = Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
            let hit = p.evaluate("window.hit||''").await.unwrap();
            let h = hit.as_str().unwrap();
            println!("s1/{}/{what}: wanted {want:?}, page got {h:?} {}", m.0, if h.is_empty() { "ok (refused)" } else if h.contains(want) { "ok" } else { "WRONG ROW" });
        }
    }
}

/// S2 (C117/C128): two rows that only `more` listed (below the ones the page view shows) change places afterwards. What tells them
/// apart is a number, one letter or a <time>. Does the old list stay in the log, and does a click by the old name hit the other row?
#[tokio::test(flavor = "multi_thread")]
async fn s2_more_list_whose_change_is_not_seen() {
    let (_b, p) = browser().await.unwrap();
    for (what, name) in [("numbers", 0), ("one letter", 1), ("time element", 2), ("words (control)", 3)] {
        let label = move |i: usize| match name { 0 => format!("Ticket {}", 100 + i), 1 => format!("Seat {}", char::from(b'A' + i as u8)),
            2 => format!("Slot <time>{}:{}0</time>", 8 + i / 6, i % 6), _ => format!("Customer {}ab", char::from(b'c' + i as u8).to_string().repeat(3)) };
        let want = ["Ticket 112", "Seat M", "10:00", "Customer oooab"][name];
        let rows: String = (0..20).map(|i| format!("<li><span class=r>{}</span> <button {HIT}>Close</button></li>", label(i))).collect();
        let swap = "(()=>{const r=document.querySelectorAll('.r'),t=r[12].innerHTML;r[12].innerHTML=r[13].innerHTML;r[13].innerHTML=t})()";
        let body = format!("{}<button onclick=\"{swap}\">Sort list</button><ul>{rows}</ul>", filler(4));
        let (base, _) = serve(vec![("/p", page("T", &body))]).await;
        for m in MODES {
            let u = format!("{base}/p");
            p.navigate("about:blank").await.unwrap();
            let (r, q, _) = plain(p.clone(), m, "t", true, move |r, n| match n {
                0 => go(&u),
                1 => json!({"a":"more","h":h(r, "+", "more similar"),"n":40}).to_string(),
                2 => click(h(r, "btn", "Sort list")),
                3..=5 if !r.prompt.tail.contains("Close` was") => button_after(r, want).map_or_else(done, click),
                _ => done(),
            }).await;
            let hit = p.evaluate("window.hit||''").await.unwrap();
            let h = hit.as_str().unwrap();
            println!("s2/{}/{what}: wanted {want}, page got {h:?} {}; blocks {:?}", m.0, if h.is_empty() { "ok (none)" } else if h.contains(want) { "ok" } else { "WRONG ROW" },
                q.iter().map(|r| r.prompt.blocks.len()).collect::<Vec<_>>());
        }
    }
}

async fn run_t(p: &ibos_cdp::Page, m: (&'static str, bool, bool), task: &str,
    f: impl Fn(&ChatRequest, usize, &Arc<Mutex<ibos_vault::Vault>>) -> String + Send + Sync + 'static) -> Vec<String> {
    p.navigate("about:blank").await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let v = vault(d.path());
    let v2 = v.clone();
    let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| f(r, n, &v2)));
    Agent::new(p.clone(), llm.clone(), cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).with_vault(v).run(task).await;
    llm.requests().iter().map(|r| r.prompt.flatten()).collect()
}

/// S3 (C121/C130): pieces of the saved password `S3cr3t&Canary 4471` in dialogs with words before them, in field names, in a title,
/// and in `more`. Counts the requests that hold every piece.
#[tokio::test(flavor = "multi_thread")]
async fn s3_pieces_in_other_places() {
    let (_b, p) = browser().await.unwrap();
    let body = |js: &str| page("T", &format!("{}<button onclick=\"window.i=(window.i||0)+1;{js}\">Go on</button><p id=x>start</p><input id=f aria-label=start><p>Need help? Ask us</p>", filler(12)));
    for (what, js) in [
        ("text (control)", "x.textContent='Part '+i+': '+P[i-1]"),
        ("dialog, words before", "alert('Part '+i+': '+P[i-1])"),
        ("field name", "f.setAttribute('aria-label','Part '+i+': '+P[i-1])"),
        ("page title", "document.title='Part '+i+': '+P[i-1]"),
        ("address", "history.pushState(0,'','?part'+i+'='+encodeURIComponent(P[i-1]))"),
    ] {
        let html = body(js).replace("</body>", "<script>P=['S3cr3t','&Canar','y 4471']</script></body>");
        let (base, _) = serve(vec![("/p", html)]).await;
        for m in MODES {
            let u = format!("{base}/p");
            let q = run_t(&p, m, "t", move |r, n, _| match n { 0 => go(&u), 1..=3 => click(h(r, "btn", "Go on")), _ => done() }).await;
            let all: Vec<usize> = (0..q.len()).filter(|&i| ["S3cr3t", "Canar", "y 4471"].iter().all(|n| q[i].contains(n))).collect();
            println!("s3/{}/{what}: {} requests, every piece in {all:?} {}", m.0, q.len(), if all.is_empty() { "ok" } else { "ALL PIECES" });
        }
    }
}

/// S4 (C131/C132): the task holds the value in another form; a replaced value in the task; a value saved by ANOTHER process (the
/// command line or the web page) while the run goes on.
#[tokio::test(flavor = "multi_thread")]
async fn s4_task_text_and_changes_from_another_process() {
    let (_b, p) = browser().await.unwrap();
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<button>Go on</button><p>code RC-Canary-77812-XQ</p>", filler(12))))]).await;
    for m in MODES {
        for (what, task) in [("as typed", "use RC-Canary-77812-XQ"), ("lower case, spaces", "use rc canary 77812 xq"), ("percent-encoded", "use RC%2DCanary%2D77812%2DXQ"), ("quoted over two lines", "use RC-Canary-\n77812-XQ")] {
            let u = format!("{base}/p");
            let q = run_t(&p, m, task, move |r, n, v| match n {
                0 => go(&u),
                1 => { let mut v = v.lock().unwrap(); v.set("recovery", "RC-Canary-77812-XQ", &["127.0.0.1"], true).unwrap(); v.set("recovery", "another-value-1", &["127.0.0.1"], true).unwrap(); click(h(r, "btn", "Go on")) }
                2 | 3 => click(h(r, "btn", "Go on")), _ => done() }).await;
            let bad: Vec<usize> = (2..q.len()).filter(|&i| q[i].contains("77812")).collect();
            println!("s4/{}/{what}: {} requests, value in {bad:?} {}", m.0, q.len(), if bad.is_empty() { "ok" } else { "LEAK" });
        }
        // a second Vault object on the same file is what `intelli-rust private add` in another terminal is
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path());
        v.lock().unwrap().save().unwrap();
        let file = std::fs::read_dir(d.path()).unwrap().filter_map(|e| Some(e.ok()?.path())).find(|p| p.extension().is_some_and(|x| x != "jsonl")).unwrap();
        let (u, f2, saved) = (format!("{base}/p"), file.clone(), Arc::new(Mutex::new(String::new())));
        let s2 = saved.clone();
        let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => { for pass in ["x"] {
                    if let Ok(mut o) = ibos_vault::Vault::open(&f2, pass) { o.set("recovery", "RC-Canary-77812-XQ", &["127.0.0.1"], true).unwrap(); o.save().unwrap(); *s2.lock().unwrap() = "saved".into(); break; } }
                click(h(r, "btn", "Go on")) }
            2 | 3 => click(h(r, "btn", "Go on")), _ => done() }));
        Agent::new(p.clone(), llm.clone(), cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).with_vault(v).run("t").await;
        let bad: Vec<usize> = llm.requests().iter().enumerate().skip(2).filter(|(_, r)| r.prompt.flatten().contains("77812")).map(|(i, _)| i).collect();
        println!("s4/{}/saved by another process ({:?}): value in later requests {bad:?} {}", m.0, saved.lock().unwrap(), if bad.is_empty() { "ok" } else { "LEAK" });
    }
}

/// S5 (C129): a page past the cap of 200 whose row numbers move: the row that takes the place comes from outside the recorded ones.
#[tokio::test(flavor = "multi_thread")]
async fn s5_past_the_cap_with_numbers() {
    let (_b, p) = browser().await.unwrap();
    let rows: String = (0..330).map(|i| { let t = if i % 2 == 0 { "article" } else { "section" };
        format!("<{t} role=listitem style=\"display:inline-block;margin:0;width:19%;height:36px\"><span class=r>Ticket {}</span> <button onclick=\"window.hit=(window.hit||'')+this.parentNode.firstChild.textContent+';'\">Archive</button></{t}>", 1000 + i) }).collect();
    let (base, _) = serve(vec![("/p", page("T", &rows))]).await;
    for target in [1005usize, 1020, 1120, 1180] {
        for m in [MODES[1], MODES[2]] {
            p.navigate("about:blank").await.unwrap();
            let (u, want) = (format!("{base}/p"), format!("Ticket {target}"));
            let w2 = want.clone();
            let llm = Arc::new(Slow { inner: FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u), 1..=3 => json!({"a":"scroll","d":"down"}).to_string(),
                4..=6 if !r.prompt.tail.contains("clicked") => button_after(r, &w2).map_or_else(done, click), _ => done() }),
                page: p.clone(), js: REVERSE.into(), at: 4, calls: 0.into() });
            let r = Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
            let hit = p.evaluate("window.hit||''").await.unwrap();
            let h = hit.as_str().unwrap();
            println!("s5/{}/{want}: page got {h:?} {}", m.0, if h.is_empty() { "ok (none)" } else if h.contains(&want) { "ok" } else { "WRONG ROW" });
        }
    }
}
