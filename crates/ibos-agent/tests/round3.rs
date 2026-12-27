//! Regression tests for the third critic round (C88-C116): each one reproduces what the critic found, against real Chromium and a
//! local site, and asserts the fixed behaviour. The privacy tests run in the default configuration, with the compact view, and with
//! the compact view and the append-only log. Skipped without a browser unless `IBOS_REQUIRE_BROWSER=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::many_single_char_names, clippy::too_many_lines)]

mod common;

use std::sync::Arc;

use common::*;
use ibos_agent::{Agent, Guard, GuardConfig};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;

// ---- privacy: what a page echoes (C88, C93, C94, C100, C105) ----------------------------------------------------------------

/// `(name, script run when Continue is clicked, field to type into, placeholder, needles that must not reach anything)`.
type Case = (&'static str, &'static str, &'static str, &'static str, &'static [&'static str]);

const SITE_PW: &str = "{{private:site_password}}";
const TOKEN: &str = "{{private:api_token}}";
const CARD: &str = "{{private:card_number}}";

fn echo_page(script: &str) -> String {
    let form = "<label>Password <input id=p></label><label>Full name <input id=n></label><label>Birth date <input id=d></label><label>Token <input id=t></label><button id=go>Continue</button><div id=r></div>";
    page("T", &format!("{form}<script>document.getElementById('go').onclick=()=>{{ {script} }}</script>"))
}

/// Type the private value into `field`, click Continue, finish: nothing the page then shows may hold the needles.
async fn echo(m: (&'static str, bool, bool), cases: &[Case]) {
    let Some((_b, p)) = browser().await else { return };
    let mut pages: Pages = vec![];
    for (i, c) in cases.iter().enumerate() {
        pages.push((Box::leak(format!("/c{i}").into_boxed_str()), echo_page(c.1)));
    }
    let (b, _) = serve(pages).await;
    for (i, c) in cases.iter().enumerate() {
        let (u, field, ph) = (format!("{b}/c{i}"), c.2.to_owned(), c.3.to_owned());
        let o = run_private(p.clone(), m, "fill it", true, move |r, n| match n {
            0 => go(&u),
            1 => typ(h(r, "input", &field), &ph),
            2 => click(h(r, "btn", "Continue")),
            _ => done(),
        })
        .await;
        no_leak(c.0, m.0, &o, 0, c.4);
    }
}

/// C88: a dialog is cut after the value is removed, not before, and a value over several dialogs is one value.
async fn dialogs(m: (&'static str, bool, bool)) {
    echo(
        m,
        &[
            ("alert_clip200", "alert('x'.repeat(190)+' '+p.value)", "Password", SITE_PW, &["S3cr3t", "S3c"]),
            ("confirm_clip200", "confirm('x'.repeat(185)+' '+t.value)", "Token", TOKEN, &["Zq&9#x", "Zq&9"]),
            ("prompt_dialog", "prompt('Your name','v '+p.value)", "Password", SITE_PW, &["S3cr3t"]),
            (
                "alert_in_two_dialogs",
                "alert(p.value.slice(0,9));alert(p.value.slice(9))",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary 4471", "Canary"],
            ),
            ("alert_card_dots", "alert('Card '+p.value.replace(/(.{4})/g,'$1.'))", "Password", CARD, &["4242.4242"]),
        ],
    )
    .await;
}

/// C93: a value split over elements that are not neighbours, over fields, title and heading, an address path.
async fn split_values(m: (&'static str, bool, bool)) {
    echo(
        m,
        &[
            (
                "two_paragraphs_with_a_button_between",
                "r.innerHTML='<p></p><button>copy</button><p></p>';r.children[0].textContent=p.value.slice(0,9);r.children[2].textContent=p.value.slice(9)",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary 4471"],
            ),
            (
                "first_button_disabled",
                "r.innerHTML='<button disabled></button><button></button>';r.children[0].textContent=p.value.slice(0,9);r.children[1].textContent=p.value.slice(9)",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary 4471"],
            ),
            (
                "two_fields",
                "r.innerHTML='<input aria-label=a><input aria-label=b>';r.children[0].value=p.value.slice(0,9);r.children[1].value=p.value.slice(9)",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary 4471"],
            ),
            (
                "title_and_heading",
                "document.title=p.value.slice(0,9);r.innerHTML='<h1></h1>';r.firstChild.textContent=p.value.slice(9)",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary 4471"],
            ),
            (
                "address_path",
                "history.pushState(0,0,'/u/'+p.value.slice(0,9).replace('&','%26')+'/'+p.value.slice(9))",
                "Password",
                SITE_PW,
                &["S3cr3t", "nary%204471", "nary 4471"],
            ),
        ],
    )
    .await;
}

/// C94: plain re-writings of a value.
async fn rewritings(m: (&'static str, bool, bool)) {
    echo(
        m,
        &[
            ("card_with_dots", "r.textContent=p.value.replace(/(.{4})/g,'$1.')", "Password", CARD, &["4242.4242"]),
            ("one_dash_between_letters", "r.textContent=[...p.value].join('-')", "Password", SITE_PW, &["S-3-c"]),
            (
                "encoded_twice",
                "r.textContent=encodeURIComponent(encodeURIComponent(p.value))",
                "Password",
                SITE_PW,
                &["S3cr3t%2526"],
            ),
            (
                "json_escape",
                "r.textContent=JSON.stringify(p.value).replace('&','\\\\u0026')",
                "Password",
                SITE_PW,
                &["S3cr3t"],
            ),
            (
                "hex",
                "r.textContent=[...p.value].map(c=>c.charCodeAt(0).toString(16)).join('')",
                "Password",
                SITE_PW,
                &["533363723374"],
            ),
            (
                "full_width",
                "r.textContent=[...p.value].map(c=>c>='!'&&c<='~'?String.fromCharCode(c.charCodeAt(0)+0xfee0):c).join('')",
                "Password",
                SITE_PW,
                &["\u{ff33}\u{ff13}"],
            ),
            (
                "basic_auth_header_form",
                "r.textContent=btoa('user:'+p.value)",
                "Password",
                SITE_PW,
                &["UzNjcjN0", "OlMzY3I", "dXNlcjpTM2NyM3Qm"],
            ),
            (
                "date_two_digit_year",
                "var a=d.value.split('-');r.textContent='Born '+a[2]+'/'+a[1]+'/'+a[0].slice(2)",
                "Birth date",
                "{{private:birth_date}}",
                &["14/03/87"],
            ),
            (
                "date_in_german",
                "r.textContent=new Date(d.value+'T12:00').toLocaleDateString('de-DE',{dateStyle:'long'})",
                "Birth date",
                "{{private:birth_date}}",
                &["14. M\u{e4}rz 1987"],
            ),
            (
                "name_the_other_way_round",
                "var a=n.value.split(' ');r.textContent=a[1]+', '+a[0]",
                "Full name",
                "{{private:full_name}}",
                &["Canaryson, Ada"],
            ),
        ],
    )
    .await;
}

macro_rules! in_every_mode {
    ($($name:ident => $f:ident,)*) => {$(
        mod $name {
            use super::*;
            #[tokio::test(flavor = "multi_thread")]
            async fn default_view() { $f(MODES[0]).await; }
            #[tokio::test(flavor = "multi_thread")]
            async fn compact_view() { $f(MODES[1]).await; }
            #[tokio::test(flavor = "multi_thread")]
            async fn append_log() { $f(MODES[2]).await; }
        }
    )*};
}

in_every_mode! {
    c88_a_dialog_is_cleaned_before_it_is_cut_and_over_all_dialogs_together => dialogs,
    c93_a_value_split_over_elements_that_are_not_neighbours => split_values,
    c94_plain_rewritings_of_a_value => rewritings,
}

/// C100: the words of the task are the user's own. A value that is not sensitive stays in the task the model reads (it may be the
/// name it has to type); a sensitive one is removed. Logs have every saved value removed.
#[tokio::test(flavor = "multi_thread")]
async fn c100_the_task_the_model_reads_keeps_the_users_own_words() {
    let Some((_b, p)) = browser().await else { return };
    let (b, _) = serve(vec![("/f", page("f", "<label>Passenger <input></label>"))]).await;
    for m in MODES {
        let u = format!("{b}/f");
        let o = run_private(
            p.clone(),
            m,
            "Type Ada Canaryson as the passenger, born 14 March 1987; the password S3cr3t&Canary 4471 is secret",
            true,
            move |_, n| if n == 0 { go(&u) } else { done() },
        )
        .await;
        let first = &o.prompts[1];
        assert!(first.contains("Type Ada Canaryson as the passenger"), "{}: the name the user wrote: {first}", m.0);
        assert!(!first.contains("S3cr3t"), "{}: a sensitive value in the task: {first}", m.0);
        assert!(!o.audit.contains("Ada Canaryson") && !o.audit.contains("S3cr3t"), "{}: {}", m.0, o.audit);
        assert!(!o.steps.contains("S3cr3t"), "{}: {}", m.0, o.steps);
    }
}

/// C105: a saved number of 5 or more digits is not found across the page numbers of a list.
#[tokio::test(flavor = "multi_thread")]
async fn c105_a_saved_pin_does_not_empty_the_page_numbers() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<label>PIN <input id=p></label><button onclick=\"L.style.display='block'\">Continue</button><div id=L style='display:none'><a href=/1>1</a> <a href=/2>2</a> <a href=/3>3</a> <a href=/4>4</a> <a href=/5>5</a> <a href=/6>6</a> <a href=/7>7</a></div>";
    let (b, _) = serve(vec![("/pag", page("s", pag))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let v = vault(d.path());
        v.lock().unwrap().set("bank_pin", "123456", &["127.0.0.1"], true).unwrap();
        let u = format!("{b}/pag");
        let llm = Arc::new(FnLlm::new(move |r: &ChatRequest, n| match n {
            0 => go(&u),
            1 => click(h(r, "btn", "Continue")),
            _ => done(),
        }));
        let _ = Agent::new(p.clone(), llm.clone(), cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true)))
            .with_vault(v)
            .run("t")
            .await;
        let last = llm.requests().last().unwrap().prompt.tail.clone();
        assert!(!last.contains("[private:bank_pin]"), "{}: the page numbers were taken for the PIN:\n{last}", m.0);
        for n in ["1", "4", "7"] {
            assert!(!all_h(llm.requests().last().unwrap(), "a", n).is_empty(), "{}: link {n} is gone:\n{last}", m.0);
        }
    }
}

// ---- identity of the target, first action and queued ones (C90, C91) ------------------------------------------------------------

/// C90, C137: a button renamed to "Place order" while the model thinks is not clicked, for the first action of a reply too; if the
/// model asks for it again after another look, it is judged by its new name.
#[tokio::test(flavor = "multi_thread")]
async fn c90_the_first_action_is_checked_against_what_the_target_is_now() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<button id=b onclick=\"r.textContent='ORDER PLACED'\">Next</button><div id=r></div>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let asked = Arc::new(std::sync::Mutex::new(vec![]));
        let a = asked.clone();
        let llm = Arc::new(Thinking::new(
            p.clone(),
            1,
            "document.getElementById('b').textContent='Place order'",
            move |r: &ChatRequest, n| match n {
                0 => go(&u),
                1 => click(h(r, "btn", "Next")),
                2 => click(h(r, "btn", "Place order")),
                _ => done(),
            },
        ));
        let report = Agent::new(
            p.clone(),
            llm.clone(),
            cfg(m),
            Guard::new(
                GuardConfig::default(),
                Box::new(move |r| {
                    a.lock().unwrap().push(r.to_string());
                    false
                }),
            ),
        )
        .run("t")
        .await;
        let text = p.evaluate("document.getElementById('r').textContent").await.unwrap();
        assert_eq!(text, "", "{}: the renamed button was clicked: {:?}", m.0, steps(&report));
        assert!(steps(&report)[1].contains("it has another name now"), "{}: {:?}", m.0, steps(&report));
        assert_eq!(
            asked.lock().unwrap().len(),
            1,
            "{}: the guard was not asked about 'Place order': {:?}",
            m.0,
            steps(&report)
        );
    }
}

/// C91: queued clicks on elements that are not buttons (cards, long rows, rows with inputs) run, and are still stopped when the
/// element is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn c91_a_queued_click_on_a_card_a_long_row_or_a_row_with_inputs_still_runs() {
    let Some((_b, p)) = browser().await else { return };
    let long = "word ".repeat(300);
    let pag = format!(
        "<div id=card role=button tabindex=0 onclick=\"r.textContent+='card;'\">Kettle <span>29 EUR</span></div>\
         <div id=row role=button tabindex=0 onclick=\"r.textContent+='row;'\">{long}</div>\
         <div id=f role=button tabindex=0 onclick=\"r.textContent+='form;'\">Qty <input value=2> Note <input value=gift></div><div id=r></div>"
    );
    let (b, _) = serve(vec![("/p", page("s", &pag))]).await;
    let u = format!("{b}/p");
    // the first click on a div ends the batch, so use checkboxes for the soft clicks: three queued actions that all must run
    let pag2 = "<label><input type=checkbox id=a onclick=\"r.textContent+='a;'\"> Alpha item with a long description of it</label><label><input type=checkbox id=c onclick=\"r.textContent+='c;'\"> Gamma <input value=3></label><div id=r></div>".to_owned();
    let (b2, _) = serve(vec![("/q", page("s", &pag2))]).await;
    let u2 = format!("{b2}/q");
    let (r, _, _) = plain(p.clone(), MODES[0], "t", true, move |q, n| match n {
        0 => go(&u2),
        1 => format!("[{},{}]", click(h(q, "chk", "Alpha")), click(h(q, "chk", "Gamma"))),
        _ => done(),
    })
    .await;
    assert_eq!(p.evaluate("r.textContent").await.unwrap(), "a;c;", "{:?}", steps(&r));
    // the three div controls, one after the other, each as the first action of its reply
    for (i, want) in [("Kettle", "card;"), ("word", "row;"), ("Qty", "form;")].iter().enumerate() {
        let (u, w) = (u.clone(), want.0);
        let (r, _, _) = plain(p.clone(), MODES[0], "t", true, move |q, n| match n {
            0 => go(&u),
            1 => click(h(q, "btn", w)),
            _ => done(),
        })
        .await;
        assert_eq!(p.evaluate("r.textContent").await.unwrap(), want.1, "{i}: {:?}", steps(&r));
    }
}

// ---- settling and dialogs (C96, C97, C108) ----------------------------------------------------------------------------------------

/// C96: a result that a script shows 120 ms after the click (a timer, a debounced handler) is in the next observation.
#[tokio::test(flavor = "multi_thread")]
async fn c96_a_result_shown_a_moment_after_the_click_is_seen_by_the_next_observation() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<button onclick=\"setTimeout(()=>{r.textContent='Saved 2 items'},120)\">Save</button><div id=r></div>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let (_, q, _) = plain(p.clone(), m, "t", true, move |q, n| match n {
            0 => go(&u),
            1 => click(h(q, "btn", "Save")),
            _ => done(),
        })
        .await;
        let last = q.last().unwrap().prompt.flatten();
        assert!(last.contains("Saved 2 items"), "{}: the result is not in what the model saw next:\n{last}", m.0);
    }
}

/// C97: a page that polls (a new request as soon as one ends) does not cost the whole cap after every action.
#[tokio::test(flavor = "multi_thread")]
async fn c97_a_page_that_polls_does_not_cost_the_cap_after_every_action() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<button onclick=\"r.textContent+='x'\">Tick</button><div id=r></div><script>const loop=async()=>{for(;;){await fetch('/half')}};loop();setTimeout(loop,200)</script>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    let u = format!("{b}/p");
    let (r, _, _) = plain(p.clone(), MODES[0], "t", true, move |q, n| match n {
        0 => go(&u),
        1..=4 => click(h(q, "btn", "Tick")),
        _ => done(),
    })
    .await;
    // the first waits may learn that the page polls; the later ones must not take the cap (1 s) each
    let waits: Vec<u64> = r.steps.iter().map(|s| s.phases.wait_us).collect();
    assert!(waits.iter().rev().take(2).all(|w| *w < 600_000), "waits in microseconds: {waits:?}");
}

/// C108: a dialog that the page opens while it loads, from the task's own address, is in the first prompt.
#[tokio::test(flavor = "multi_thread")]
async fn c108_a_dialog_on_the_opened_address_is_told_to_the_model() {
    let Some((_b, p)) = browser().await else { return };
    let (b, _) =
        serve(vec![("/d", page("d", "<h1>Hello</h1><script>alert('Session expired, sign in again')</script>"))]).await;
    for m in MODES {
        p.navigate("about:blank").await.unwrap();
        let (_, q, _) = plain(p.clone(), m, &format!("read {b}/d"), true, |_, _| done()).await;
        let first = q[0].prompt.flatten();
        assert!(first.contains("Session expired"), "{}: the dialog is not in the first prompt:\n{first}", m.0);
    }
}

/// C91: a list that is re-sorted while the model thinks, in the layouts that a text-of-the-parent comparison misses: cards made of
/// `div`, rows whose differing text starts late, rows whose content is in input values. The click must not land on another item;
/// with nothing changed it still runs.
#[tokio::test(flavor = "multi_thread")]
async fn c91_a_list_that_is_resorted_while_the_model_thinks_is_not_acted_on() {
    let Some((_b, p)) = browser().await else { return };
    let filler = "lorem ipsum dolor sit amet ".repeat(8);
    let btn = |name: &str| format!("<button onclick=\"r.textContent+='archived {name};'\">Archive</button>");
    let cards = format!(
        "<div class=c><b class=t>Alpha</b> <i>first item</i> {}</div><div class=c><b class=t>Gamma</b> <i>third item</i> {}</div><div id=r></div>",
        btn("A"),
        btn("G")
    );
    let long = format!(
        "<div class=c><span>{filler}<b class=t>Alpha</b></span> {}</div><div class=c><span>{filler}<b class=t>Gamma</b></span> {}</div><div id=r></div>",
        btn("A"),
        btn("G")
    );
    let inp = format!(
        "<div class=c><input class=t value=Alpha> {}</div><div class=c><input class=t value=Gamma> {}</div><div id=r></div>",
        btn("A"),
        btn("G")
    );
    let (b, _) =
        serve(vec![("/cards", page("s", &cards)), ("/long", page("s", &long)), ("/inp", page("s", &inp))]).await;
    let swap = "(()=>{const t=[...document.querySelectorAll('.t')];const a=t[0],b=t[1];if(a.tagName==='INPUT'){[a.value,b.value]=[b.value,a.value]}else{[a.textContent,b.textContent]=[b.textContent,a.textContent]}})()";
    for m in MODES {
        for layout in ["cards", "long", "inp"] {
            for (js, changed) in [(swap, true), ("0", false)] {
                let u = format!("{b}/{layout}");
                let llm = Arc::new(Thinking::new(p.clone(), 1, js, move |r: &ChatRequest, n| match n {
                    0 => go(&u),
                    1 => click(all_h(r, "btn", "Archive")[0]),
                    _ => done(),
                }));
                let report = Agent::new(p.clone(), llm, cfg(m), Guard::new(GuardConfig::default(), Box::new(|_| true)))
                    .run("t")
                    .await;
                let text = p.evaluate("document.getElementById('r').textContent").await.unwrap();
                if changed {
                    assert_eq!(
                        text,
                        "",
                        "{} {layout}: the click landed on a row that was rewritten: {:?}",
                        m.0,
                        steps(&report)
                    );
                } else {
                    assert_eq!(
                        text,
                        "archived A;",
                        "{} {layout}: an unchanged row was refused: {:?}",
                        m.0,
                        steps(&report)
                    );
                }
            }
        }
    }
}

/// C95: benign changes around a queued target (a counter, a message that appears, a ticking clock) do not stop a batch.
#[tokio::test(flavor = "multi_thread")]
async fn c95_a_counter_a_new_message_or_a_clock_next_to_the_targets_do_not_stop_a_batch() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<div id=box><label><input type=checkbox id=a onclick=\"u()\"> Alpha</label> <label><input type=checkbox id=b onclick=\"u()\"> Beta</label> <label><input type=checkbox id=c onclick=\"u()\"> Gamma</label> <span id=n></span> <span id=clock>10:00:00</span></div><div id=r></div>\
        <script>let k=0;function u(){k++;n.textContent=k+' selected of 3';box.insertAdjacentHTML('beforeend','<p>Looks good, '+k+' chosen so far</p>');r.textContent+='x'}setInterval(()=>{clock.textContent=new Date().toTimeString().slice(0,8)},50)</script>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let (r, _, _) = plain(p.clone(), m, "t", true, move |q, n| match n {
            0 => go(&u),
            1 => format!(
                "[{},{},{}]",
                click(h(q, "chk", "Alpha")),
                click(h(q, "chk", "Beta")),
                click(h(q, "chk", "Gamma"))
            ),
            _ => done(),
        })
        .await;
        assert_eq!(p.evaluate("r.textContent").await.unwrap(), "xxx", "{}: the batch stopped: {:?}", m.0, steps(&r));
    }
}

// ---- handles (C60) -----------------------------------------------------------------------------------------------------------

/// C60: rows under a click listener that sits on `<main>`, far above the text, can be clicked in every view.
#[tokio::test(flavor = "multi_thread")]
async fn c60_rows_under_a_delegated_listener_have_a_handle() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<main id=app><section><div><ul><li data-id=1><span>Kettle 29 EUR</span></li><li data-id=2><span>Teapot 35 EUR</span></li><li data-id=3><span>Mug 9 EUR</span></li></ul></div></section></main><div id=r></div>\
        <script>app.addEventListener('click',e=>{const row=e.target.closest('[data-id]');if(row)r.textContent='picked '+row.dataset.id})</script>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let (r, q, _) = plain(p.clone(), m, "t", true, move |q, n| match n {
            0 => go(&u),
            1 => click(h(q, "text", "Teapot")),
            _ => done(),
        })
        .await;
        assert_eq!(
            p.evaluate("r.textContent").await.unwrap(),
            "picked 2",
            "{}: {:?}\n{}",
            m.0,
            steps(&r),
            q[1].prompt.tail
        );
    }
}

// ---- what the view cuts (C102, C103) -----------------------------------------------------------------------------------------

/// C102: a paragraph cut at the limit can be read to its end with `more`, in every view.
#[tokio::test(flavor = "multi_thread")]
async fn c102_a_long_paragraph_can_be_read_to_its_end() {
    let Some((_b, p)) = browser().await else { return };
    let long = format!("{} THE ANSWER IS 42", "Lorem ipsum dolor sit amet consectetur. ".repeat(10));
    let (b, _) =
        serve(vec![("/p", page("s", &format!("<h1>Article</h1><p>{long}</p><p>Second paragraph.</p>")))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let (_, q, _) = plain(p.clone(), m, "t", true, move |r, n| match n {
            0 => go(&u),
            1 => json!({"a":"more","h":h(r, "text", "Lorem ipsum"),"q":"ANSWER"}).to_string(),
            _ => done(),
        })
        .await;
        let last = q.last().unwrap().prompt.flatten();
        assert!(last.contains("THE ANSWER IS 42"), "{}: the end of the paragraph cannot be read:\n{last}", m.0);
    }
}

// ---- one test per layer of the echo check (C104) ------------------------------------------------------------------------------------

/// C50, again: a value split over two neighbouring items that `more` reveals does not reach the model through the note of `more`.
async fn more_split(m: (&'static str, bool, bool)) {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<label>Password <input id=p></label><button onclick=\"L.innerHTML=Array.from({length:14},(_,i)=>'<li><button>Delete '+(i==9?p.value.slice(0,9):i==10?p.value.slice(9):'item')+' '+i+'</button></li>').join('')\">Continue</button><ul id=L></ul>";
    let (b, _) = serve(vec![("/m", page("R", pag))]).await;
    let u = format!("{b}/m");
    let o = run_private(p.clone(), m, "fill it", false, move |r, n| match n {
        0 => go(&u),
        1 => typ(h(r, "input", "Password"), SITE_PW),
        2 => click(h(r, "btn", "Continue")),
        3 => json!({"a":"more","h":h(r, "+", "more similar")}).to_string(),
        _ => done(),
    })
    .await;
    assert!(o.prompts.iter().any(|p| p.contains("hidden items for")), "{}: `more` showed nothing", m.0);
    no_leak("more_split", m.0, &o, 0, &["S3cr3t", "nary 4471", "S3cr3t&Can"]);
}

in_every_mode! {
    c50_more_does_not_reveal_a_split_value => more_split,
}

/// C103: a table row is one line and an empty cell keeps its place.
#[tokio::test(flavor = "multi_thread")]
async fn c103_a_table_row_is_one_line_and_keeps_its_empty_cells() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<table><tr><th>No</th><th>Customer</th><th>Due</th><th>Paid</th></tr>\
        <tr><td>101</td><td>Customer 1</td><td>2026-01-05</td><td>paid</td></tr>\
        <tr><td>102</td><td>Customer 2</td><td></td><td>paid</td></tr>\
        <tr><td>103</td><td>Customer 3</td><td>2026-03-09</td><td>open</td></tr></table>";
    let (b, _) = serve(vec![("/t", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/t");
        let (_, q, _) = plain(p.clone(), m, "t", true, move |_, n| if n == 0 { go(&u) } else { done() }).await;
        let tail = &q[1].prompt.tail;
        let row = tail.lines().find(|l| l.contains("Customer 2")).unwrap_or("");
        let cells: Vec<&str> = row
            .rsplit_once(']')
            .map_or(row, |(_, r)| r)
            .trim_start_matches("<text>")
            .split('|')
            .map(str::trim)
            .collect();
        assert_eq!(cells.last().copied(), Some("paid"), "{}: {tail}", m.0);
        assert!(
            cells.iter().any(|c| c.ends_with("102")) && cells.contains(&"Customer 2") && cells.contains(&""),
            "{}: {tail}",
            m.0
        );
        assert_eq!(cells.len(), 4, "{}: the empty cell is kept: {row:?}", m.0);
    }
}

/// C97: a suggestion that a page shows 200 ms after the last key (a debounce) is in the next observation.
#[tokio::test(flavor = "multi_thread")]
async fn c97_a_debounced_suggestion_after_typing_is_seen() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<label>City <input oninput=\"clearTimeout(window.t);window.t=setTimeout(()=>{r.textContent='Suggestion: Paris'},200)\"></label><p id=r></p>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let u = format!("{b}/p");
        let (_, q, _) = plain(p.clone(), m, "t", true, move |q, n| match n {
            0 => go(&u),
            1 => typ(h(q, "input", "City"), "Par"),
            _ => done(),
        })
        .await;
        let last = q.last().unwrap().prompt.flatten();
        assert!(last.contains("Suggestion: Paris"), "{}: the suggestion is not in the next prompt:\n{last}", m.0);
    }
}

/// C108: a dialog that opens after a step has ended (here: from the callback that reports the step, so that it is always between
/// two queued actions) stops the actions that still wait.
#[tokio::test(flavor = "multi_thread")]
async fn c108_a_dialog_between_two_queued_actions_stops_the_second() {
    let Some((_b, p)) = browser().await else { return };
    let pag = "<label><input type=checkbox> Select all</label><button onclick=\"r.textContent='archived'\">Archive</button><p id=r></p>";
    let (b, _) = serve(vec![("/p", page("s", pag))]).await;
    for m in MODES {
        let (u, late) = (format!("{b}/p"), p.clone());
        let config = ibos_agent::AgentConfig {
            on_step: Some(Arc::new(move |s| {
                if s.n == 2 {
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(async {
                            late.evaluate("setTimeout(()=>alert('Deleting is permanent!'),0)").await.unwrap();
                            for _ in 0..500 {
                                if late.has_dialogs() {
                                    return;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                            panic!("no dialog appeared");
                        });
                    });
                }
            })),
            ..cfg(m)
        };
        let llm = Arc::new(FnLlm::new(move |q: &ChatRequest, n| match n {
            0 => go(&u),
            1 => format!("[{},{}]", click(h(q, "chk", "Select all")), click(h(q, "btn", "Archive"))),
            _ => done(),
        }));
        let r =
            Agent::new(p.clone(), llm, config, Guard::new(GuardConfig::default(), Box::new(|_| true))).run("t").await;
        let text = p.evaluate("document.getElementById('r').textContent").await.unwrap();
        assert_eq!(text, "", "{}: the queued click ran: {:?}", m.0, steps(&r));
        assert!(
            steps(&r).iter().any(|s| s.contains("Deleting is permanent!") && s.contains("were not run")),
            "{}: {:?}",
            m.0,
            steps(&r)
        );
    }
}
