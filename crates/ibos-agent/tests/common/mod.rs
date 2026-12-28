//! Shared by the regression tests of the critic rounds: a local site, a browser, a scripted model, a run with a vault.
#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::many_single_char_names,
    clippy::too_many_lines
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::OriginalUri;
use axum::response::Html;
use ibos_agent::{Agent, AgentConfig, Guard, GuardConfig, RunReport};
use ibos_cdp::{Browser, LaunchOptions, Page, find_browser};
use ibos_llm::{ChatRequest, FnLlm};
use serde_json::json;

pub type Pages = Vec<(&'static str, String)>;

/// Serve `pages` by path. `/hang` never answers (30 s), `/delay` answers after 1.5 s, `/half` after 0.4 s. Returns the base address and every request path.
pub async fn serve(pages: Pages) -> (String, Arc<Mutex<Vec<String>>>) {
    let hits = Arc::new(Mutex::new(vec![]));
    let h2 = hits.clone();
    let pages = Arc::new(pages);
    let app = Router::new().fallback(move |OriginalUri(u): OriginalUri| {
        let p = pages.clone();
        let h = h2.clone();
        async move {
            h.lock().unwrap().push(u.to_string());
            if u.path() == "/hang" {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            if u.path() == "/half" {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            if u.path() == "/delay" {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            Html(p.iter().find(|x| x.0 == u.path()).map_or("nf".to_owned(), |x| x.1.clone()))
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (b, hits)
}

pub fn page(title: &str, body: &str) -> String {
    format!("<!doctype html><html><head><title>{title}</title></head><body>{body}</body></html>")
}

pub async fn browser() -> Option<(Browser, Page)> {
    let ok = find_browser().is_some();
    assert!(
        ok || std::env::var("IBOS_REQUIRE_BROWSER").is_err(),
        "a browser is required (IBOS_REQUIRE_BROWSER is set)"
    );
    if !ok {
        eprintln!("skipping: no browser");
        return None;
    }
    let b = Browser::launch(LaunchOptions::default()).await.unwrap();
    let p = b.new_page().await.unwrap();
    Some((b, p))
}

/// The handle of the last line of the prompt (default `[N]<role> text` or compact `N role text`) with that role and text.
pub fn h(req: &ChatRequest, role: &str, needle: &str) -> u32 {
    try_h(req, role, needle)
        .unwrap_or_else(|| panic!("no {role} containing {needle:?} in the prompt:\n{}", req.prompt.tail))
}

pub fn try_h(req: &ChatRequest, role: &str, needle: &str) -> Option<u32> {
    req.prompt.tail.lines().rev().find_map(|l| {
        let (h, r, t) = if let Some(rest) = l.strip_prefix('[') {
            let (h, rest) = rest.split_once("]<")?;
            let (r, t) = rest.split_once('>')?;
            (h, r, t)
        } else {
            let (h, rest) = l.split_once(' ')?;
            let (r, t) = rest.split_once(' ').unwrap_or((rest, ""));
            (h, r, t)
        };
        (r == role && t.contains(needle)).then(|| h.parse().ok()).flatten()
    })
}

/// `(name, compact view, append log)`: the three configurations every privacy invariant must hold in.
pub const MODES: [(&str, bool, bool); 3] =
    [("default", false, false), ("compact", true, false), ("append", true, true)];

pub fn cfg(m: (&str, bool, bool)) -> AgentConfig {
    AgentConfig {
        model: "t".into(),
        compact_view: m.1,
        append_log: m.2,
        max_steps: 14,
        settle: Duration::from_millis(30),
        cache: if m.2 {
            ibos_ctx::CacheTerms { min_prefix: Some(1), read: 0.05, write: 1.25 }
        } else {
            ibos_ctx::CacheTerms::NONE
        },
        ..AgentConfig::default()
    }
}

pub fn go(u: &str) -> String {
    json!({"a":"go","url":u}).to_string()
}
pub fn click(h: u32) -> String {
    json!({"a":"click","h":h}).to_string()
}
pub fn typ(h: u32, t: &str) -> String {
    json!({"a":"type","h":h,"t":t}).to_string()
}
pub fn done() -> String {
    json!({"a":"done","t":"x","ok":true}).to_string()
}

/// A run with no vault. `approve` answers every question the guard asks; the questions are returned.
pub async fn plain(
    p: Page,
    m: (&'static str, bool, bool),
    task: &str,
    approve: bool,
    f: impl Fn(&ChatRequest, usize) -> String + Send + Sync + 'static,
) -> (RunReport, Vec<ChatRequest>, Vec<String>) {
    let asked = Arc::new(Mutex::new(vec![]));
    let a = asked.clone();
    let llm = Arc::new(FnLlm::new(f));
    let r = Agent::new(
        p,
        llm.clone(),
        cfg(m),
        Guard::new(
            GuardConfig::default(),
            Box::new(move |r| {
                a.lock().unwrap().push(r.to_string());
                approve
            }),
        ),
    )
    .run(task)
    .await;
    let asked = asked.lock().unwrap().clone();
    (r, llm.requests(), asked)
}

pub fn steps(r: &RunReport) -> Vec<String> {
    r.steps.iter().map(|s| format!("{} -> {}", s.action, s.outcome)).collect()
}

// ---- quiet wait (C66, C67, C68) -------------------------------------------------------------------------------------

pub const PW: &str = "S3cr3t&Canary 4471";
pub const LONGPW: &str = "Zq&9#xKw+Lm7/pTr=Vb2!nYs8*Hd4^Gf6%Jc1@Qa5";
pub const NAME: &str = "Ada Canaryson";
pub const DOB: &str = "1987-03-14";

pub fn vault(dir: &std::path::Path) -> Arc<Mutex<ibos_vault::Vault>> {
    let mut v = ibos_vault::Vault::create(&dir.join("p.vault"), "x", ibos_vault::KdfParams::light()).unwrap();
    for (l, val, s) in [
        ("site_password", PW, true),
        ("api_token", LONGPW, true),
        ("full_name", NAME, false),
        ("birth_date", DOB, false),
        ("card_number", "4242424242424242", true),
        ("cvv", "937", true),
    ] {
        v.set(l, val, &["127.0.0.1"], s).unwrap();
    }
    Arc::new(Mutex::new(v))
}

/// Everything a run produced that must not hold a private value.
pub struct Out {
    pub prompts: Vec<String>,
    pub audit: String,
    pub steps: String,
    pub approvals: String,
}

/// A run with a vault. Typing private values is approved; `approve` answers every other question.
pub async fn run_private(
    p: Page,
    m: (&'static str, bool, bool),
    task: &str,
    approve: bool,
    f: impl Fn(&ChatRequest, usize) -> String + Send + Sync + 'static,
) -> Out {
    // the tab still shows the page of the run before: every run starts on a blank page
    p.navigate("about:blank").await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.jsonl");
    let asked = Arc::new(Mutex::new(String::new()));
    let a2 = asked.clone();
    let g = Guard::new(
        GuardConfig { audit_path: Some(a.clone()), ..Default::default() },
        Box::new(move |r| {
            a2.lock().unwrap().push_str(r);
            a2.lock().unwrap().push('\n');
            approve || r.starts_with("types private")
        }),
    );
    let llm = Arc::new(FnLlm::new(f));
    let r = Agent::new(p, llm.clone(), cfg(m), g).with_vault(vault(d.path())).run(task).await;
    let approvals = asked.lock().unwrap().clone();
    Out {
        prompts: llm.requests().iter().map(|r| r.prompt.flatten()).collect(),
        audit: std::fs::read_to_string(&a).unwrap_or_default(),
        steps: format!("{:?}", r.steps),
        approvals,
    }
}

/// The text without the address of the test site (`127.0.0.1:44471`): a port can contain a needle such as `4471`, and it is not a leak.
pub fn without_ports(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("127.0.0.1:").or_else(|| rest.find("localhost:")) {
        let colon = rest[i..].find(':').unwrap_or(0) + i + 1;
        out.push_str(&rest[..colon]);
        let digits = rest[colon..].bytes().take_while(u8::is_ascii_digit).count();
        out.push_str("PORT");
        rest = &rest[colon + digits..];
    }
    out.push_str(rest);
    out
}

/// The audit log without the time of its lines (`"ts":1798420468.4471576`): the digits of a clock can be a needle such as `4471`
/// (C164). Every other character is kept, and a `ts` that is not a plain number is kept too.
pub fn without_times(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    let mut rest = log;
    while let Some(i) = rest.find("\"ts\":") {
        let at = i + "\"ts\":".len();
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        if rest[..end].parse::<f64>().is_ok() {
            out.push_str("TIME");
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// Fail if a needle is in a prompt (from `from_prompt` on), in the audit log, in the step log or in a question put to the user.
pub fn no_leak(what: &str, mode: &str, o: &Out, from_prompt: usize, needles: &[&str]) {
    let o = &Out {
        prompts: o.prompts.iter().map(|p| without_ports(p)).collect(),
        audit: without_times(&without_ports(&o.audit)),
        steps: without_ports(&o.steps),
        approvals: without_ports(&o.approvals),
    };
    for n in needles {
        let inp: Vec<usize> =
            o.prompts.iter().enumerate().skip(from_prompt).filter(|(_, p)| p.contains(n)).map(|(i, _)| i).collect();
        assert!(inp.is_empty(), "{what}/{mode}: {n:?} reached prompts {inp:?}:\n{}", {
            let i = inp[0];
            o.prompts[i].lines().filter(|l| l.contains(n)).take(3).collect::<Vec<_>>().join("\n")
        });
        assert!(!o.audit.contains(n), "{what}/{mode}: {n:?} reached the audit log:\n{}", o.audit);
        assert!(!o.steps.contains(n), "{what}/{mode}: {n:?} reached the step log:\n{}", o.steps);
        assert!(!o.approvals.contains(n), "{what}/{mode}: {n:?} reached a question to the user:\n{}", o.approvals);
    }
}

/// Every handle in the prompt with that role and text, in page order.
pub fn all_h(req: &ChatRequest, role: &str, needle: &str) -> Vec<u32> {
    req.prompt
        .tail
        .lines()
        .filter_map(|l| {
            let (h, rest) = if let Some(rest) = l.strip_prefix('[') {
                let (h, rest) = rest.split_once("]<")?;
                let (r, t) = rest.split_once("> ")?;
                (h, (r, t))
            } else {
                let (h, rest) = l.split_once(' ')?;
                (h, rest.split_once(' ').unwrap_or((rest, "")))
            };
            (rest.0 == role && rest.1.contains(needle)).then(|| h.parse().ok()).flatten()
        })
        .collect()
}

// ---- a model that takes its time, while the page changes (C90) -------------------------------------------------------------

/// A scripted model that, on call number `at`, works out its reply, then "thinks" for 600 ms, runs `js` in the page, and answers:
/// what a page does while a real model is thinking.
pub struct Thinking<F> {
    pub inner: FnLlm<F>,
    pub page: Page,
    pub at: usize,
    pub js: &'static str,
    calls: std::sync::atomic::AtomicUsize,
}

impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> Thinking<F> {
    pub fn new(page: Page, at: usize, js: &'static str, f: F) -> Self {
        Self { inner: FnLlm::new(f), page, at, js, calls: std::sync::atomic::AtomicUsize::new(0) }
    }
}

#[async_trait::async_trait]
impl<F: Fn(&ChatRequest, usize) -> String + Send + Sync> ibos_llm::Llm for Thinking<F> {
    async fn chat(&self, req: &ChatRequest) -> Result<ibos_llm::ChatResponse, ibos_llm::LlmError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let r = self.inner.chat(req).await;
        if n == self.at {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let _ = self.page.evaluate(self.js).await;
        }
        r
    }
}
