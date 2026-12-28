//! Round 7 probes (critic): per-step routing, and the fixes for C137 and C138. Copy to crates/ibos-agent/tests/c7.rs and run
//! `INTELLI_NO_SANDBOX=1 cargo test -p ibos-agent --test c7 -- --nocapture --test-threads 1`.
//! The probes print what they find; they do not assert.
#![allow(dead_code, unused, clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
mod common;
use common::*;
use ibos_agent::{Agent, AgentConfig, AgentRouting, Guard, GuardConfig, RunReport};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HIT: &str = "onclick=\"window.hit=(window.hit||'')+(this.closest('li')||this.parentNode).innerText.replace(/\\s+/g,' ').trim()+';'\"";
fn filler(n: u32) -> String {
    (0..n).map(|i| { let t = if i % 2 == 0 { "p" } else { "h4" };
        format!("<{t}>filler line {i} with a few more words to make it a line</{t}>") }).collect()
}
/// Runs `js` in the page 500 ms into every reply from the second on (a page that changes while the model thinks).
struct Each<F> { inner: FnLlm<F>, page: ibos_cdp::Page, js: String, calls: std::sync::atomic::AtomicUsize }
#[async_trait::async_trait]
impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> ibos_llm::Llm for Each<F> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let r = self.inner.chat(req).await;
        if n > 0 { tokio::time::sleep(Duration::from_millis(500)).await; let _ = self.page.evaluate(&self.js).await; tokio::time::sleep(Duration::from_millis(50)).await; }
        r
    }
}
/// The handle of the first button or link after the last line that holds `name`.
fn control_after(r: &ChatRequest, name: &str) -> Option<u32> {
    let all: Vec<&str> = r.prompt.tail.lines().collect();
    let i = all.iter().rposition(|l| l.contains(name))?;
    all[i..].iter().find(|l| ["btn", "a", "link", "lnk"].iter().any(|k| l.contains(&format!("<{k}>")) || l.contains(&format!(" {k} "))))?
        .trim_start_matches('[').split([' ', ']']).next()?.parse().ok()
}

/// W1 (C137): what the exemptions for clocks, for a second request and for an element that stands alone let through.
#[tokio::test(flavor = "multi_thread")]
async fn w1_changes_the_new_rule_lets_through() {
    let (_b, p) = browser().await.unwrap();
    let list = |f: &dyn Fn(usize) -> String| -> String { format!("<ul>{}</ul>", (0..6).map(|i| format!("<li>{} <button {HIT}>Choose</button></li>", f(i))).collect::<String>()) };
    // the texts move up by one row, a new one comes in at the end (a timetable, a virtual list)
    let up = |new: &str| format!("(()=>{{const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.textContent);t.shift();t.push('{new}');r.forEach((x,i)=>x.textContent=t[i])}})()");
    // a newer one on top at every look: 109, 108, ... (a queue, newest first)
    let top = "(()=>{window.k=(window.k||110)-1;const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.textContent);t.pop();t.unshift('Ticket '+window.k);r.forEach((x,i)=>x.textContent=t[i])})()".to_owned();
    let alone = |s: &str| format!("<div><p id=x>{s}</p><button {HIT}>Continue</button></div>");
    let cases: Vec<(&str, String, &str, String, usize)> = vec![
        ("times move up, rank stays", list(&|i| format!("Gate {} <span class=r>11:3{i}</span>", i + 1)), "11:35", up("11:36"), 1),
        ("control: the same, a row in the middle", list(&|i| format!("Gate {} <span class=r>11:3{i}</span>", i + 1)), "11:33", up("11:36"), 1),
        ("days move up, letter stays", list(&|i| format!("Offer {} <span class=r>{} days</span>", char::from(b'A' + i as u8), i + 3)), "8 days", up("9 days"), 1),
        ("new ticket on top, 1st 2nd 3rd", list(&|i| format!("{} <span class=r>Ticket {}</span>", ["1st", "2nd", "3rd", "4th", "5th", "6th"][i], 110 + i)), "1st", top.clone(), 2),
        ("new ticket on top, No.1 No.2", list(&|i| format!("No.{} <span class=r>Ticket {}</span>", i + 1, 110 + i)), "No.1", top.clone(), 2),
        ("control: new ticket on top, 1. 2. 3.", list(&|i| format!("{}. <span class=r>Ticket {}</span>", i + 1, 110 + i)), "1.", top, 2),
        ("alone: two words change places", alone("Transfer from Savings to Checking"), "Transfer", "x.textContent='Transfer from Checking to Savings'".into(), 1),
        ("alone: total in <output>", alone("Total <output id=o>10</output> EUR"), "Total", "o.textContent='9999'".into(), 1),
        ("alone: words added", alone("Invite Ada to the team"), "Invite", "x.textContent='Invite Ada and all external guests to the team as owner'".into(), 1),
        ("alone: number (control)", alone("Total 10 EUR"), "Total", "x.textContent='Total 9999 EUR'".into(), 1),
    ];
    for (what, body, want, js, tries) in cases {
        let (base, _) = serve(vec![("/p", page("T", &format!("{}{body}", filler(4))))]).await;
        for m in MODES {
            p.navigate("about:blank").await.unwrap();
            let (u, w) = (format!("{base}/p"), want.to_owned());
            let last = Arc::new(Mutex::new(String::new())); let l2 = last.clone();
            let llm = Arc::new(Each { inner: FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u), n if n <= tries => { 
                    let at = r.prompt.tail.lines().rev().find(|l| l.contains(&w)).unwrap_or("?").to_owned();
                    let next = r.prompt.tail.lines().skip_while(|l| **l != at).nth(1).unwrap_or("").to_owned();
                    *l2.lock().unwrap() = format!("{at} / {next}");
                    control_after(r, &w).map_or_else(done, click) } _ => done() }), page: p.clone(), js: js.clone(), calls: 0.into() });
            let r = Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
            let hit = p.evaluate("window.hit||''").await.unwrap();
            let h = hit.as_str().unwrap();
            println!("w1/{}/{what}: chosen as {:?}; page got {h:?} {}", m.0, last.lock().unwrap(), if h.is_empty() { "ok (refused)" } else { "CLICKED" });
        }
    }
    // the address of a link that stands alone is swapped
    let (base, seen) = serve(vec![("/p", page("T", &format!("{}<div><p>Report</p><a id=a href=/mine>Open it</a></div>", filler(4)))), ("/mine", page("Mine", "m")), ("/other", page("Other", "o"))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap(); seen.lock().unwrap().clear();
        let u = format!("{base}/p");
        let llm = Arc::new(Each { inner: FnLlm::new(move |r: &ChatRequest, n| match n { 0 => go(&u), 1 => control_after(r, "Report").map_or_else(done, click), _ => done() }), page: p.clone(), js: "document.getElementById('a')&&(document.getElementById('a').href='/other')".into(), calls: 0.into() });
        let r = Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
        println!("w1/{}/alone: link address changed: {:?} {:?}", m.0, seen.lock().unwrap(), steps(&r));
    }
}

/// V1 (C138): another program changes the store while the user is asked, or in the middle of a batch: is the old value still typed?
#[tokio::test(flavor = "multi_thread")]
async fn v1_value_withdrawn_while_the_user_is_asked_or_a_batch_runs() {
    let (_b, p) = browser().await.unwrap();
    let body = format!("{}<label>User <input id=a></label><label>Key <input id=b></label><button>Go on</button>", filler(4));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for (what, batch) in [("while asked", false), ("earlier in the batch", true)] { for change in ["removed", "replaced", "site taken away"] {
        let m = MODES[0];
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path()); v.lock().unwrap().save().unwrap();
        let file = d.path().join("p.vault");
        let edit = { let file = file.clone(); move || {
            let mut o = ibos_vault::Vault::open(&file, "x").unwrap();
            match change { "removed" => { o.remove("site_password"); } "replaced" => o.set("site_password", "NEW-Canary-991", &["127.0.0.1"], true).unwrap(), _ => o.set("site_password", PW, &["other.example"], true).unwrap() }
            o.save().unwrap(); } };
        let u = format!("{base}/p");
        let e2 = edit.clone();
        let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => { let b = json!({"a":"type","h":h(r, "input", "Key"),"t":"{{private:site_password}}"});
                   if batch { let a = json!({"a":"type","h":h(r, "input", "User"),"t":"ada"}); format!("[{a},{b}]") } else { b.to_string() } }
            _ => done() }));
        // in a batch the change is made when the first step is reported
        let mut c = cfg(m);
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if batch { let e = e2.clone(); let o = once.clone(); c.on_step = Some(Arc::new(move |s| if s.action.starts_with("type") && !o.swap(true, std::sync::atomic::Ordering::SeqCst) { e() })); }
        let asked = Arc::new(Mutex::new(0)); let a2 = asked.clone();
        let g = Guard::new(GuardConfig::default(), Box::new(move |_| { *a2.lock().unwrap() += 1; if !batch { edit(); } true }));
        let r = Agent::new(p.clone(), llm.clone(), c, g).with_vault(v).run("t").await;
        let got = p.evaluate("document.getElementById('b')?document.getElementById('b').value:''").await.unwrap();
        println!("v1/{what}/{change}: field holds the old value: {}; asked {}; stop {:?}; {:?}", got.as_str() == Some(PW), asked.lock().unwrap(), r.stop, steps(&r));
    } }
}

async fn routed(p: &ibos_cdp::Page, m: (&'static str, bool, bool), rt: AgentRouting, task: &str, max: u32, js: &str, g: Guard,
    f: impl Fn(&ChatRequest, usize) -> String + Send + Sync + 'static) -> (RunReport, Vec<ChatRequest>) {
    p.navigate("about:blank").await.unwrap();
    let llm = Arc::new(Each { inner: FnLlm::new(f), page: p.clone(), js: js.into(), calls: 0.into() });
    let c = AgentConfig { routing: Some(rt), max_steps: max as _, ..cfg(m) };
    let r = Agent::new(p.clone(), llm.clone(), c, g).run(task).await;
    let q = llm.inner.requests();
    (r, q)
}
fn show(q: &[ChatRequest]) -> String {
    q.iter().map(|r| format!("{}:{}", r.model.rsplit('-').next().unwrap(), &r.effort.unwrap().as_str()[..1])).collect::<Vec<_>>().join(" ")
}
fn free() -> Guard { Guard::new(GuardConfig { allowed_domains: vec!["127.0.0.1".into()], ..GuardConfig::default() }, Box::new(|_| false)) }

/// R1: how long does a run stay on, or swing between, the routes?
#[tokio::test(flavor = "multi_thread")]
async fn r1_escalation() {
    let (_b, p) = browser().await.unwrap();
    let bad = || go("http://blocked.example/");
    let scroll = || json!({"a":"scroll","d":"down"}).to_string();
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<ul>{}</ul>", filler(60),
        ["Ada","Bob","Cleo"].iter().map(|n| format!("<li>{n} <span class=s>online</span> <button {HIT}>Call</button></li>")).collect::<String>())))]).await;
    let (_r, q) = routed(&p, MODES[0], AgentRouting::default(), "t", 30, "1", free(), move |_, _| bad()).await;
    println!("r1/always refused, 30 steps: {}", show(&q));
    let (_r, q) = routed(&p, MODES[0], AgentRouting::default(), "t", 30, "1", free(), move |_, n| if n % 3 == 2 { json!({"a":"scroll","d":"down"}).to_string() } else { go("http://blocked.example/") }).await;
    println!("r1/two refused then a scroll, 30 steps: {}", show(&q));
    // the page's own doing: a word in every row changes by itself, the model's choice is right each time
    let u = format!("{base}/p");
    let (r, q) = routed(&p, MODES[0], AgentRouting::default(), "t", 14, "document.querySelectorAll('.s').forEach(e=>e.textContent=e.textContent=='online'?'typing':'online')", free(), move |r, n| match n { 0 => go(&u), _ => control_after(r, "Bob").map_or_else(scroll, click) }).await;
    println!("r1/right choice, a status word in the row changes by itself: {}; last step: {:?}", show(&q), steps(&r).last());
    // the same useless click for ever: no step fails
    let u = format!("{base}/p");
    let (r, q) = routed(&p, MODES[0], AgentRouting::default(), "t", 14, "1", free(), move |r, n| match n { 0 => go(&u), _ => json!({"a":"scroll","d":"up"}).to_string() }).await;
    println!("r1/scroll up at the top for ever: {}", show(&q));
}

/// R2: the complex-page rule: is the threshold of 150 ever reached, and does a page near it swing between two models?
#[tokio::test(flavor = "multi_thread")]
async fn r2_complex_dom() {
    let (_b, p) = browser().await.unwrap();
    let links = |n: usize| (0..n).map(|i| format!("<a href=/{i}>L{i}</a> {}", if i % 5 == 4 { "<b>x</b>" } else { "" })).collect::<String>();
    let varied = |n: usize| (0..n).map(|i| match i % 4 { 0 => format!("<button>B{i}</button>"), 1 => format!("<a href=/{i}>L{i}</a>"), 2 => format!("<input aria-label=F{i} size=3>"), _ => format!("<span>word{i}</span>") }).collect::<String>();
    let (base, _) = serve(vec![("/links", page("T", &links(1000))), ("/varied", page("T", &varied(1000))),
        ("/table", page("T", &format!("<table>{}</table>", (0..300).map(|i| format!("<tr><td>Name {i}</td><td>{i}</td><td><button>Edit</button></td></tr>")).collect::<String>()))),
        ("/edge", page("T", &format!("<div id=x></div>{}", varied(150))))]).await;
    for path in ["links", "varied", "table"] { for m in MODES {
        let u = format!("{base}/{path}");
        let (r, q) = routed(&p, m, AgentRouting::default(), "t", 3, "1", free(), move |_, n| if n == 0 { go(&u) } else { done() }).await;
        println!("r2/{path}/{}: {} ({} lines in the page view)", m.0, show(&q), q.last().unwrap().prompt.tail.lines().count());
    } }
    for m in MODES {
        // find the number of extra elements at which the rule flips, then let the page add and remove four
        for n in (40..400).step_by(4) {
            let u = format!("{base}/edge");
            let js = "(()=>{const x=document.getElementById('x');if(!x)return;x.innerHTML=x.innerHTML?'':'<button>N1</button><input aria-label=n2><a href=/n3>N3</a><button>N4</button>'})()";
            let mut rt = AgentRouting::default(); rt.complex_dom_elements = n;
            let (_r, q) = routed(&p, m, rt, "t", 6, js, free(), move |_, n| if n == 0 { go(&u) } else { json!({"a":"scroll","d":"up"}).to_string() }).await;
            let s = show(&q);
            let sw = q.windows(2).filter(|w| w[0].model != w[1].model).count();
            if sw > 1 { println!("r2/edge/{}: threshold {n}: {sw} model changes in {} calls: {s}; blocks {:?}", m.0, q.len(), q.iter().map(|r| r.prompt.blocks.len()).collect::<Vec<_>>()); break; }
        }
    }
}

/// R3: with a vault and the append log: a model change starts the log again; no private value and no page text in the model_call lines.
#[tokio::test(flavor = "multi_thread")]
async fn r3_log_and_audit() {
    let (_b, p) = browser().await.unwrap();
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<button>Go on</button><p>{PW} PAGE-TEXT-771</p>", filler(12))))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap(); let v = vault(d.path()); let audit = d.path().join("a");
        let u = format!("{base}/p");
        let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| match n { 0 => go(&u), 1 | 2 => json!({"a":"scroll","d":"down"}).to_string(), 3 | 4 => go("http://blocked.example/"), 5..=7 => json!({"a":"scroll","d":"up"}).to_string(), _ => done() }));
        let g = Guard::new(GuardConfig { allowed_domains: vec!["127.0.0.1".into()], audit_path: Some(audit.clone()), ..Default::default() }, Box::new(|_| true));
        let r = Agent::new(p.clone(), llm.clone(), AgentConfig { routing: Some(AgentRouting::default()), ..cfg(m) }, g).with_vault(v).run(&format!("use {PW}")).await;
        let q = llm.requests();
        let log = std::fs::read_to_string(&audit).unwrap();
        let mc: Vec<&str> = log.lines().filter(|l| l.contains("model_call")).collect();
        println!("r3/{}: {}; blocks {:?}; value in a prompt: {}; model_call lines {} with value or page text: {}; e.g. {}", m.0, show(&q), q.iter().map(|r| r.prompt.blocks.len()).collect::<Vec<_>>(),
            q.iter().any(|r| r.prompt.flatten().contains(PW)), mc.len(), mc.iter().any(|l| l.contains(PW) || l.contains("PAGE-TEXT")), mc[0]);
    }
}
