//! Regression tests of the fifth critic round (C128-C135, `docs/reviews/critic-findings.csv`; probes in
//! `docs/reviews/probes/agent_c5.rs`). Each test fails without its fix and runs in the default, the compact and the append-log view.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_collect,
    clippy::many_single_char_names,
    clippy::match_same_arms
)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use ibos_agent::{Agent, Guard, GuardConfig};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;

fn scroll(d: &str) -> String {
    json!({"a":"scroll","d":d}).to_string()
}
fn filler(n: u32) -> String {
    (0..n)
        .map(|i| {
            let t = if i % 2 == 0 { "p" } else { "h4" };
            format!("<{t}>filler line {i} with a few more words to make it a line</{t}>")
        })
        .collect()
}

/// A run of `task` with a vault that the script can change while the model "thinks".
async fn run_t(
    p: &ibos_cdp::Page,
    m: (&'static str, bool, bool),
    task: &str,
    f: impl Fn(&ChatRequest, usize, &Arc<Mutex<ibos_vault::Vault>>) -> String + Send + Sync + 'static,
) -> (Out, Vec<ChatRequest>) {
    p.navigate("about:blank").await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.jsonl");
    let g = Guard::new(GuardConfig { audit_path: Some(a.clone()), ..Default::default() }, Box::new(|_| true));
    let v = vault(d.path());
    let v2 = v.clone();
    let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| f(r, n, &v2)));
    let r = Agent::new(p.clone(), llm.clone(), cfg(m), g).with_vault(v).run(task).await;
    let q = llm.requests();
    let out = Out {
        prompts: q.iter().map(|r| r.prompt.flatten()).collect(),
        audit: std::fs::read_to_string(&a).unwrap_or_default(),
        steps: format!("{:?}", r.steps),
        approvals: String::new(),
    };
    (out, q)
}

/// C131: a value the task names is saved while the run goes on: no later request holds it.
#[tokio::test(flavor = "multi_thread")]
async fn c131_a_value_named_in_the_task_and_saved_mid_run_leaves_the_task_block() {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(vec![("/p", page("T", &format!("{}<button>Go on</button>", filler(12))))]).await;
    for m in MODES {
        let u = format!("{base}/p");
        let (o, q) = run_t(&p, m, "log in with RC-Canary-77812-XQ", move |r, n, v| match n {
            0 => go(&u),
            1 => {
                v.lock().unwrap().set("recovery", "RC-Canary-77812-XQ", &["127.0.0.1"], true).unwrap();
                click(h(r, "btn", "Go on"))
            }
            2 | 3 => click(h(r, "btn", "Go on")),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 5 && o.prompts[1].contains("RC-Canary"), "{}: the script ran", m.0);
        assert!(o.prompts[2].contains("log in with [private:recovery]"), "{}: the task is still there", m.0);
        no_leak("c131", m.0, &o, 2, &["RC-Canary", "77812"]);
    }
}

/// C132: a sensitive value that is replaced, or removed, while the page still shows it stays hidden.
#[tokio::test(flavor = "multi_thread")]
async fn c132_a_replaced_or_removed_value_the_page_still_shows_stays_hidden() {
    let Some((_b, p)) = browser().await else { return };
    let body = format!("{}<button>Go on</button><p>your password is S3cr3t&amp;Canary 4471</p>", filler(12));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for remove in [false, true] {
        for m in MODES {
            let u = format!("{base}/p");
            let (o, q) = run_t(&p, m, "t", move |r, n, v| match n {
                0 => go(&u),
                2 => {
                    let mut v = v.lock().unwrap();
                    if remove {
                        assert!(v.remove("site_password"));
                    } else {
                        // twice within one step: the run never saw the value in between
                        v.set("site_password", "Betw33n&Canary", &["127.0.0.1"], true).unwrap();
                        v.set("site_password", "N3w&Passw0rd 9920", &["127.0.0.1"], true).unwrap();
                    }
                    click(h(r, "btn", "Go on"))
                }
                1 | 3 | 4 => click(h(r, "btn", "Go on")),
                _ => done(),
            })
            .await;
            assert!(q.len() >= 6, "{}: the script ran", m.0);
            no_leak("c132", m.0, &o, 0, &["S3cr3t", "4471"]);
        }
    }
}

/// C128 (and C117): two lists from two `more` calls; a Sort button renames the rows of the first. Whatever the model clicks by the
/// name it read, it is the row of that name, or nothing; and the guard is not asked about another row.
#[tokio::test(flavor = "multi_thread")]
async fn c128_the_rows_of_every_list_from_more_are_watched_while_the_log_holds_it() {
    let Some((_b, p)) = browser().await else { return };
    let rows = |c: &str, w: &str| -> String {
        (0..20)
            .map(|i| format!("<li style=\"height:14px\"><button class={c} onclick=\"window.hit=(window.hit||'')+this.textContent+';'\">{w} {i}</button></li>"))
            .collect()
    };
    let body = format!(
        "{}<button onclick=\"document.querySelectorAll('.r').forEach((b,i)=>b.textContent='Delete file '+(19-i))\">Sort list</button><ul>{}</ul><h2>Second</h2><ul>{}</ul>",
        filler(4),
        rows("r", "Delete file"),
        rows("s", "Open note")
    );
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    let more = |h: u32| json!({"a":"more","h":h,"n":16}).to_string();
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}/p");
        let (r, q, asked) = plain(p.clone(), m, "t", true, move |r, n| match n {
            0 => go(&u),
            1 => more(all_h(r, "+", "more similar")[0]),
            2 => more(*all_h(r, "+", "more similar").last().unwrap()),
            3 => click(h(r, "btn", "Sort list")),
            // it insists: a refusal is no protection if the wrong list stays in the prompt
            4..=6 => try_h(r, "btn", "Delete file 12").map_or_else(done, click),
            _ => done(),
        })
        .await;
        assert!(q.len() >= 5, "{}: the script ran: {:?}", m.0, steps(&r));
        assert!(q[3].prompt.tail.contains("Open note 12"), "{}: the second list was shown", m.0);
        let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
        assert!(hit.is_empty() || hit == "Delete file 12;", "c128/{}: clicked {hit:?}; {:?}", m.0, steps(&r));
        assert!(asked.iter().all(|a| !a.contains("file 7")), "c128/{}: asked {asked:?}", m.0);
        if m.2 {
            assert!(q[3].prompt.blocks.len() > 1, "both lists were in one log");
        }
    }
}

/// The page re-sorts while the model thinks about the `more` it will ask for: the list must be of the page as it is then.
#[tokio::test(flavor = "multi_thread")]
async fn c128_a_list_from_more_is_read_from_the_page_as_it_is_when_it_is_listed() {
    let Some((_b, p)) = browser().await else { return };
    let rows: String = (0..20)
        .map(|i| format!("<li><button class=r onclick=\"window.hit=(window.hit||'')+this.textContent+';'\">Delete file {i}</button></li>"))
        .collect();
    let body = format!("{}<ul>{rows}</ul>", filler(4));
    let (base, _) = serve(vec![("/p", page("T", &body))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}/p");
        let llm = Arc::new(Thinking::new(
            p.clone(),
            1,
            "document.querySelectorAll('.r').forEach((b,i)=>b.textContent='Delete file '+(19-i))",
            move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1 => json!({"a":"more","h":h(r, "+", "more similar")}).to_string(),
                2 => click(h(r, "btn", "Delete file 12")),
                _ => done(),
            },
        ));
        let r =
            Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
        let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
        assert_eq!(hit, "Delete file 12;", "{}: {:?}", m.0, steps(&r));
    }
}

/// The rows change after they were listed and before it is recorded what they are: that list cannot be watched, so it may not stay.
#[tokio::test(flavor = "multi_thread")]
async fn c128_a_list_whose_rows_could_not_be_recorded_does_not_stay_in_the_log() {
    let Some((_b, p)) = browser().await else { return };
    let rows: String = (0..20)
        .map(|i| format!("<li><button class=r onclick=\"window.hit=(window.hit||'')+this.textContent+';'\">Delete file {i}</button></li>"))
        .collect();
    // 40 other buttons are recorded first, so that the one row of the list is recorded after the change
    let tools: String = (0..40)
        .map(|i| {
            let t = if i % 2 == 0 { "article" } else { "section" };
            format!("<{t} style=\"display:inline-block;width:19%\"><button>Tool number {i}</button></{t}>")
        })
        .collect();
    let (base, _) = serve(vec![("/p", page("T", &format!("{tools}<ul>{rows}</ul>")))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}/p");
        let inner = FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => json!({"a":"more","h":h(r, "+", "more similar"),"q":"file 12","ctx":0}).to_string(),
            2..=5 => try_h(r, "btn", "Delete file 12").map_or_else(done, click),
            _ => done(),
        });
        let llm = Arc::new(Armed { inner, page: p.clone(), hook: resort_when_recorded(), calls: 0.into() });
        let r =
            Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
        let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
        assert!(steps(&r)[2].starts_with("click"), "{}: the script ran: {:?}", m.0, steps(&r));
        assert!(hit.is_empty() || hit == "Delete file 12;", "{}: {hit:?}; {:?}", m.0, steps(&r));
    }
}

fn customer(i: usize) -> String {
    let c = |n: usize| char::from(b'a' + (n % 26) as u8);
    format!("Customer {}{}{}{}", c(i / 26 + 3).to_uppercase(), c(i), c(i * 7 + 1), c(i / 26))
}

/// 330 rows `<name> [Archive]`, more than the identities taken beside one reply.
fn long_list(name: impl Fn(usize) -> String) -> String {
    let rows: String = (0..330)
        .map(|i| {
            let t = if i % 2 == 0 { "article" } else { "section" };
            format!("<{t} role=listitem style=\"display:inline-block;margin:0;width:19%;height:36px\"><span class=r>{}</span> <button onclick=\"window.hit=(window.hit||'')+this.parentNode.firstChild.textContent+';'\">Archive</button></{t}>", name(i))
        })
        .collect();
    page("T", &rows)
}
const REVERSE: &str = "(()=>{const r=[...document.querySelectorAll('.r')],t=r.map(x=>x.textContent).reverse();r.forEach((x,i)=>x.textContent=t[i])})()";

/// The handle of the button after the line `name`.
fn button_after(r: &ChatRequest, name: &str) -> Option<u32> {
    let all: Vec<&str> = r.prompt.tail.lines().collect();
    let i = all.iter().rposition(|l| *l == name || l.ends_with(&format!("> {name}")))?;
    let l = all.get(i + 1)?.trim_start_matches('[');
    l.split([' ', ']']).next()?.parse().ok()
}

/// C129: the page re-sorts while the model thinks about one single click on a listed row past the cap: another customer must not be
/// archived. Without a re-sort the click is made, at the price of one more look.
#[tokio::test(flavor = "multi_thread")]
async fn c129_a_single_click_past_the_cap_does_not_hit_the_row_a_resort_put_there() {
    let Some((_b, p)) = browser().await else { return };
    let (base, _) = serve(vec![("/p", long_list(customer))]).await;
    for (target, resort) in [(20usize, true), (120, true), (160, true), (180, true), (160, false)] {
        for m in [MODES[1], MODES[2]] {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}/p");
            let name = customer(target);
            let (n2, clicks) = (name.clone(), Arc::new(Mutex::new(0)));
            let c2 = clicks.clone();
            let llm =
                Arc::new(Thinking::new(p.clone(), 4, if resort { REVERSE } else { "1" }, move |r: &ChatRequest, n| {
                    match n {
                        0 => go(&u),
                        1..=3 => scroll("down"),
                        4..=6 if !r.prompt.tail.contains("clicked") => button_after(r, &n2).map_or_else(done, |h| {
                            *c2.lock().unwrap() += 1;
                            click(h)
                        }),
                        _ => done(),
                    }
                }));
            let g = Guard::new(GuardConfig::default(), Box::new(|_| true));
            let r = Agent::new(p.clone(), llm, cfg(m), g).run("t").await;
            let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
            assert!(hit.is_empty() || hit == format!("{name};"), "c129/{}/{target}: {hit:?}; {:?}", m.0, steps(&r));
            if m.2 {
                assert!(*clicks.lock().unwrap() > 0, "row {target} is in the log");
                if !resort {
                    assert_eq!(hit, format!("{name};"), "the row is reached: {:?}", steps(&r));
                }
            }
        }
    }
}

/// C129: rows that differ in their number only (`Ticket 112 [Close]`), and buttons whose names differ in their number only
/// (`Open file 12`): a re-sort while the model thinks puts another one under the handle. A counter or a clock is no re-sort.
#[tokio::test(flavor = "multi_thread")]
async fn c129_a_row_or_a_button_that_differs_in_its_number_only_is_not_taken_for_another() {
    let Some((_b, p)) = browser().await else { return };
    let hit = "onclick=\"window.hit=(window.hit||'')+this.closest('li').textContent.trim()+';'\"";
    let tickets: String = (0..6)
        .map(|i| format!("<li><span class=r>Ticket {}</span> <button {hit}>Close</button></li>", 110 + i))
        .collect();
    let files: String = (0..6).map(|i| format!("<li><button class=r {hit}>Open file {i}</button></li>")).collect();
    let clock = format!("<ul><li><span id=c>Ticket 112, 1 min ago</span> <button {hit}>Close</button></li></ul>");
    let (base, _) = serve(vec![
        ("/tickets", page("T", &format!("{}<ul>{tickets}</ul>", filler(4)))),
        ("/files", page("T", &format!("{}<ul>{files}</ul>", filler(4)))),
        ("/clock", page("T", &format!("{}{clock}", filler(4)))),
    ])
    .await;
    for (path, js) in [("/tickets", REVERSE), ("/files", REVERSE), ("/clock", "c.textContent='Ticket 112, 2 min ago'")]
    {
        for m in MODES {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}{path}");
            let llm = Arc::new(Thinking::new(p.clone(), 1, js, move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1 => click(match path {
                    "/tickets" => button_after(r, "Ticket 112").unwrap(),
                    "/files" => h(r, "btn", "Open file 2"),
                    _ => h(r, "btn", "Close"),
                }),
                _ => done(),
            }));
            let r = Agent::new(p.clone(), llm, cfg(m), Guard::deny_risky(GuardConfig::default())).run("t").await;
            let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
            if path == "/clock" {
                assert!(hit.starts_with("Ticket 112"), "{path}/{}: a clock stopped the click: {:?}", m.0, steps(&r));
            } else {
                assert_eq!(hit, "", "{path}/{}: {:?}", m.0, steps(&r));
            }
        }
    }
}

/// C129: the page re-sorts right after it was read, before the identities beside the reply are taken: the record is of another row
/// than the one that was shown. The page changes itself on the first event it can see of that: the first identity being taken.
#[tokio::test(flavor = "multi_thread")]
async fn c129_a_resort_between_reading_the_page_and_recording_the_rows_is_noticed() {
    let Some((_b, p)) = browser().await else { return };
    let list = |name: &dyn Fn(usize) -> String| {
        let rows: String = (0..5)
            .map(|i| format!("<li><span class=r>{}</span> <button onclick=\"window.hit=(window.hit||'')+this.parentNode.firstChild.textContent+';'\">Archive</button></li>", name(i)))
            .collect();
        page("T", &format!("{}<ul>{rows}</ul>", filler(4)))
    };
    let ticket = |i: usize| format!("Ticket {}", 110 + i);
    let (base, _) = serve(vec![("/names", list(&customer)), ("/tickets", list(&ticket))]).await;
    for (path, want, m) in MODES.iter().flat_map(|m| [("/names", customer(3), *m), ("/tickets", ticket(3), *m)]) {
        p.navigate("about:blank").await.unwrap();
        let u = format!("{base}{path}");
        let p2 = p.clone();
        let llm = Arc::new(Armed {
            inner: FnLlm::new(move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1 => scroll("down"),
                2 => button_after(r, &want).map_or_else(done, click),
                _ => done(),
            }),
            page: p2,
            hook: resort_when_recorded(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let r =
            Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
        let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
        assert!(steps(&r)[2].starts_with("click"), "{}: the script ran: {:?}", m.0, steps(&r));
        assert_eq!(hit, "", "{}: {:?}", m.0, steps(&r));
    }
}

/// A script that re-sorts the rows at the moment the words of a row are read for the first time.
fn resort_when_recorded() -> String {
    format!(
        "(()=>{{const f=Element.prototype.matches;let on=true;Element.prototype.matches=function(s){{if(on&&s.includes('role=status')){{on=false;{REVERSE}}}return f.call(this,s)}}}})()"
    )
}

/// Installs `hook` in the page at the end of its second reply (the identities beside that reply are taken by then).
struct Armed<F> {
    inner: FnLlm<F>,
    page: ibos_cdp::Page,
    hook: String,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> ibos_llm::Llm for Armed<F> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 1 {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            let _ = self.page.evaluate(&self.hook).await;
        }
        self.inner.chat(req).await
    }
}
