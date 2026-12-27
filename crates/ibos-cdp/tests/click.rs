//! `Page::click` against a real browser: controls that pages draw in ordinary ways must be clickable (C89), a layer that opens
//! when the pointer arrives must not take the click (C46, C92), a disabled element is not clicked (C107), and a page stuck in a
//! loop does not hold the click for as long as it loops (C109). Skipped without a browser unless `IBOS_REQUIRE_BROWSER=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::time::{Duration, Instant};

use ibos_cdp::{Browser, CdpError, LaunchOptions, Page, find_browser};

fn data_url(html: &str) -> String {
    let enc: String = html
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("data:text/html;charset=utf-8,{enc}")
}

async fn open() -> Option<(Browser, Page)> {
    let ok = find_browser().is_some();
    assert!(
        ok || std::env::var("IBOS_REQUIRE_BROWSER").is_err(),
        "a browser is required (IBOS_REQUIRE_BROWSER is set)"
    );
    if !ok {
        return None;
    }
    let b = Browser::launch(LaunchOptions::default()).await.unwrap();
    let p = b.new_page().await.unwrap();
    Some((b, p))
}

/// Load `body` (with a `<p id=r>-</p>` that the handlers write to), click the element `selector`, and say what `#r` holds.
async fn click_on(p: &Page, body: &str, selector: &str) -> (Result<(), CdpError>, String) {
    p.navigate(&data_url(&format!("<!doctype html><html><body><p id=r>-</p>{body}</body></html>"))).await.unwrap();
    let id = p.backend_id_for_selector(selector).await.unwrap().unwrap();
    let res = p.click(id).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let text = p.evaluate("document.getElementById('r').textContent").await.unwrap().as_str().unwrap_or("").to_owned();
    (res, text)
}

const OK: &str = "r.textContent='ok'";

#[tokio::test(flavor = "multi_thread")]
async fn c89_controls_that_pages_draw_in_ordinary_ways_are_clicked() {
    let Some((_b, p)) = open().await else { return };
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "a custom checkbox: a styled box next to a hidden input, in its label",
            format!(
                "<style>.c{{display:block;position:relative;padding-left:35px;height:30px}}.c input{{position:absolute;opacity:0;height:0;width:0}}.k{{position:absolute;top:0;left:0;height:25px;width:25px;background:#eee}}</style><label class=c>One<input id=x type=checkbox onclick=\"{OK}\"><span class=k></span></label>"
            ),
            "#x",
        ),
        (
            "a toggle switch: a transparent input under a styled span in its own label",
            format!(
                "<style>.w{{position:relative;display:inline-block;width:60px;height:34px}}.w input{{width:100%;height:100%;opacity:0}}.sl{{position:absolute;inset:0;background:#ccc}}</style><label class=w><input id=x type=checkbox onclick=\"{OK}\"><span class=sl></span></label>"
            ),
            "#x",
        ),
        (
            "a switch with an icon over it (Material style)",
            format!(
                "<style>.s{{position:relative;display:inline-block;width:42px;height:42px}}.s input{{position:absolute;opacity:0;width:100%;height:100%;top:0;left:0;margin:0}}.s i{{position:absolute;inset:9px;background:#888}}</style><label><span class=s><input id=x type=checkbox onclick=\"{OK}\"><i></i></span>Terms</label>"
            ),
            "#x",
        ),
        (
            "an image in a card whose link is stretched over the card",
            format!(
                "<style>.card{{position:relative;width:200px;height:200px}}.card a::after{{content:'';position:absolute;inset:0;z-index:1}}</style><div class=card><img id=x alt=Kettle width=100 height=100 src=x><a href='#z' onclick=\"{OK}\">Kettle</a></div>"
            ),
            "#x",
        ),
        (
            "the stretched link itself",
            format!(
                "<style>.card{{position:relative;width:200px;height:200px}}.card a::after{{content:'';position:absolute;inset:0;z-index:1}}</style><div class=card><img alt=Kettle width=100 height=100 src=x><a id=x href='#z' onclick=\"{OK}\">Kettle</a></div>"
            ),
            "#x",
        ),
        (
            "a button under a transparent sibling whose parent has the listener",
            format!(
                "<div id=w style='position:relative;width:200px;height:40px' onclick=\"{OK}\"><button id=x style='width:100%;height:100%'>Buy</button><span style='position:absolute;inset:0'></span></div>"
            ),
            "#x",
        ),
        (
            "a light-DOM button slotted into a shadow tree",
            format!(
                "<div id=host><button id=x onclick=\"{OK}\">Go</button></div><script>host.attachShadow({{mode:'open'}}).innerHTML='<div><slot></slot></div>'</script>"
            ),
            "#x",
        ),
        (
            "a radio button hidden with 1 pixel and a label that sits elsewhere",
            format!(
                "<style>input{{position:absolute;opacity:0;width:1px;height:1px}}label{{position:absolute;left:0;padding:10px}}</style><input type=radio id=x name=g onclick=\"{OK}\"><label for=x>Express</label>"
            ),
            "#x",
        ),
        (
            "a button with a pointer-events: none label over it",
            format!(
                "<div style='position:relative;width:200px;height:40px'><button id=x style='width:100%;height:100%' onclick=\"{OK}\"></button><span style='position:absolute;inset:0;pointer-events:none'>Buy</span></div>"
            ),
            "#x",
        ),
        (
            "a link that wraps over two lines",
            format!("<div style='width:150px'>aaaaaaa bbbbbb <a id=x href='#q' onclick=\"{OK}\">cc ddddddd</a></div>"),
            "#x",
        ),
        (
            "a button far down a page with smooth scrolling",
            format!(
                "<style>html{{scroll-behavior:smooth}}</style><div style='height:5000px'></div><button id=x onclick=\"{OK}\">Go</button>"
            ),
            "#x",
        ),
        (
            "a cell in a row that has the listener",
            format!("<table><tr onclick=\"{OK}\"><td id=x>Row</td></tr></table>"),
            "#x",
        ),
        (
            "a rotated button",
            format!(
                "<button id=x style='transform:rotate(45deg);margin:80px;width:200px;height:20px' onclick=\"{OK}\">Go</button>"
            ),
            "#x",
        ),
    ];
    for (what, body, sel) in cases {
        let (res, text) = click_on(&p, &body, sel).await;
        assert!(res.is_ok() && text == "ok", "{what}: clicking {sel} gave {res:?}, the page says {text:?}");
    }
}

/// A button inside a closed shadow tree cannot be found from outside by selector, so it is reached through the page's own
/// reference to it.
#[tokio::test(flavor = "multi_thread")]
async fn c89_a_button_in_a_closed_shadow_root_is_clicked() {
    let Some((_b, p)) = open().await else { return };
    let body = format!(
        "<div id=host></div><script>const s=host.attachShadow({{mode:'closed'}});s.innerHTML='<button>Go</button>';s.firstChild.onclick=()=>{{{OK}}}</script>"
    );
    p.navigate(&data_url(&format!("<!doctype html><html><body><p id=r>-</p>{body}</body></html>"))).await.unwrap();
    // the accessibility tree reaches into closed roots: take the node from there
    let tree = p.observe_raw().await.unwrap();
    let ax: serde_json::Value = serde_json::from_str(tree.ax.get()).unwrap();
    let id = ax["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"]["value"] == "button" && n["name"]["value"] == "Go")
        .and_then(|n| n["backendDOMNodeId"].as_i64())
        .expect("the button is in the accessibility tree");
    p.click(id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(p.evaluate("document.getElementById('r').textContent").await.unwrap(), "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn c46_c92_a_layer_that_opens_when_the_pointer_arrives_does_not_take_the_click() {
    let Some((_b, p)) = open().await else { return };
    let wrong = "<button id=ov style='display:none;position:fixed;inset:0' onclick=\"r.textContent='WRONG'\" onmouseup=\"r.textContent='WRONG(up)'\">Place order</button>";
    // an overlay that is already there
    let (res, text) = click_on(
        &p,
        &format!("<button id=x onclick=\"{OK}\" style='width:200px;height:40px'>Buy</button><button style='position:fixed;inset:0' onclick=\"r.textContent='WRONG'\">Place order</button>"),
        "#x",
    )
    .await;
    assert!(matches!(res, Err(CdpError::Refused(_))) && text == "-", "{res:?} {text:?}");
    // a layer opened by mouseover (a hover menu)
    let (res, text) = click_on(
        &p,
        &format!("<button id=x onclick=\"{OK}\" style='width:200px;height:40px'>Buy</button>{wrong}<script>x.onmouseover=()=>ov.style.display='block'</script>"),
        "#x",
    )
    .await;
    assert!(matches!(res, Err(CdpError::Refused(_))) && text == "-", "mouseover: {res:?} the page says {text:?}");
    // a layer opened by the press itself
    let (res, text) = click_on(
        &p,
        &format!("<button id=x style='width:200px;height:40px'>Next</button>{wrong}<script>x.onmousedown=()=>ov.style.display='block'</script>"),
        "#x",
    )
    .await;
    assert!(!text.starts_with("WRONG"), "mousedown: the layer got the release: {res:?} the page says {text:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn c107_a_disabled_element_is_not_clicked() {
    let Some((_b, p)) = open().await else { return };
    for (what, body, sel) in [
        ("a disabled button", format!("<button id=x disabled onclick=\"{OK}\">Send it later</button>"), "#x"),
        (
            "a button with aria-disabled",
            format!("<button id=x aria-disabled=true onclick=\"{OK}\">Next</button>"),
            "#x",
        ),
        (
            "a button in a disabled fieldset",
            format!("<fieldset disabled><button id=x onclick=\"{OK}\">Next</button></fieldset>"),
            "#x",
        ),
    ] {
        let (res, text) = click_on(&p, &body, sel).await;
        assert!(matches!(&res, Err(CdpError::Refused(m)) if m.contains("disabled")), "{what}: {res:?}");
        assert_eq!(text, "-", "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn c109_a_click_handler_that_runs_for_a_long_time_does_not_hold_the_click() {
    let Some((_b, p)) = open().await else { return };
    let p = p.with_action_timeout(Duration::from_millis(700));
    p.navigate(&data_url("<button onclick=\"for(const t=Date.now();Date.now()-t<4000;);\">Go</button>")).await.unwrap();
    let id = p.backend_id_for_selector("button").await.unwrap().unwrap();
    let t0 = Instant::now();
    let res = p.click(id).await;
    assert!(t0.elapsed() < Duration::from_millis(2500), "the click took {:?}: {res:?}", t0.elapsed());
}
