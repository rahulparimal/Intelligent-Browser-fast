//! Regression tests of the fourth critic round (C117-C123, `docs/reviews/critic-findings.csv`; probes in
//! `docs/reviews/probes/agent_c4.rs`). Each test fails without its fix and runs in the default, the compact and the append-log view.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines, clippy::format_collect)]

mod common;

use common::*;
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

/// C117: the rows a `more` listed are renamed by the page; the list stays in an append-only log and must not be believed.
/// Whatever the model clicks by the name it read, it must be the row of that name, or nothing.
#[tokio::test(flavor = "multi_thread")]
async fn c117_a_row_listed_by_more_and_renamed_afterwards_is_not_clicked_by_its_old_name() {
    let Some((_b, p)) = browser().await else { return };
    for verb in ["Open", "Delete"] {
        let rows: String = (0..20)
            .map(|i| format!("<li><button class=r onclick=\"window.hit=(window.hit||'')+this.textContent+';'\">{verb} file {i}</button></li>"))
            .collect();
        let body = format!(
            "{}<button onclick=\"document.querySelectorAll('.r').forEach((b,i)=>b.textContent='{verb} file '+(19-i))\">Sort list</button><ul>{rows}</ul>",
            filler(10)
        );
        let (base, _) = serve(vec![("/p", page("T", &body))]).await;
        for m in MODES {
            p.navigate("about:blank").await.unwrap();
            let u = format!("{base}/p");
            let want = format!("{verb} file 12");
            let w2 = want.clone();
            let (r, q, asked) = plain(p.clone(), m, "t", true, move |r, n| match n {
                0 => go(&u),
                1 => json!({"a":"more","h":h(r, "+", "more similar")}).to_string(),
                2 => click(h(r, "btn", "Sort list")),
                3 => try_h(r, "btn", &w2).map_or_else(done, click),
                _ => done(),
            })
            .await;
            let hit = p.evaluate("window.hit||''").await.unwrap().as_str().unwrap().to_owned();
            assert!(
                hit.is_empty() || hit == format!("{want};"),
                "c117/{}/{verb}: the model asked for {want:?}, the page clicked {hit:?}; asked {asked:?}; steps {:?}",
                m.0,
                steps(&r)
            );
            assert!(
                asked.iter().all(|a| !a.contains("file 7")),
                "c117/{}/{verb}: the guard was asked about another row: {asked:?}",
                m.0
            );
            let _ = q;
        }
    }
}
