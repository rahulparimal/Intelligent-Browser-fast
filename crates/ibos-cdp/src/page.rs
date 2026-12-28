//! A tab: navigation, observation, and actions addressed by backend node id.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::conn::Conn;
use crate::error::CdpError;

/// Decides whether a request to a URL may go out.
pub type RequestFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
}

/// What an element is, as far as can be told from outside, and what it sits with: see [`Page::identity_of`] and
/// [`NodeIdentity::compare`].
#[derive(Debug, Clone)]
pub struct NodeIdentity {
    pub role: String,
    pub name: String,
    pub disabled: bool,
    /// The element is one of several of its kind that sit side by side (a list, a table, cards, a form), so that `row` is what tells it
    /// from the others, and must be the same to the letter.
    pub listed: bool,
    /// The exact text of the row (of the surroundings, if it is not `listed`) and of the element itself, in document order, word by
    /// word, nothing left out: one letter, a symbol, a `<time>`, a picture's address. The first character of a word that is no page
    /// text says what it is: see [`FIELD`], [`TYPED`] and [`ADDRESS`].
    pub row: Vec<String>,
    /// Where a click on it leads, if the page says so: the address of the link it is or is in, or that of the form it submits.
    pub leads_to: String,
    /// The words (2 letters or more, lower case, no numbers) of a wider part of the page around the element, without the element itself
    /// and without live regions, times and counters: the heading over a group of rows.
    pub text: BTreeSet<String>,
    /// The same for the values of the text fields around it.
    pub values: BTreeSet<String>,
    /// The numbers in the text around it.
    pub numbers: BTreeSet<String>,
    /// How often its document had changed when this was taken (see [`RawObservation::changes`]); -1 if that is not known.
    pub changes: i64,
    /// When it was taken: a clock may have moved on by as much since.
    pub taken: Instant,
}

/// First character of a word of [`NodeIdentity::row`] that is the value of a field.
pub const FIELD: char = '\u{2}';
/// The same, and it is what [`Page::type_text`] or [`Page::select_option`] put there: the caller's own doing, not a change of the row.
pub const TYPED: char = '\u{3}';
/// First character of a word of [`NodeIdentity::row`] that is the address of a link or a picture.
pub const ADDRESS: char = '\u{4}';
/// The same, for the text of a live region (`<output>`, `role=status`) around an element that is not `listed`.
pub const LIVE: char = '\u{6}';

/// How long [`Page::proves_live`] watches a number: long enough for a clock that shows seconds to move once more.
const WATCH: Duration = Duration::from_millis(1500);
const WATCH_EVERY: Duration = Duration::from_millis(60);

/// How an element now compares with what it was when it was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sameness {
    /// The same element, as far as can be told.
    Same,
    /// Nothing but numbers changed, in its name or its row: a clock, a counter, or the row of another ticket. The text cannot say
    /// which; only [`Page::proves_live`] can.
    Drifted,
    /// It stands alone and what is around it says more, or less, than before; nothing in it was put in place of something else.
    Grown,
    /// Another name (`Next` is now `Place order`).
    Renamed,
    /// Another element, or one that cannot be used now; the reason says why.
    Different(String),
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn has_digit(w: &str) -> bool {
    w.chars().any(char::is_numeric)
}

/// Do two words differ in their digits only?
fn same_but_digits(a: &str, b: &str) -> bool {
    let shape = |w: &str| {
        let mut out = String::new();
        for c in w.chars().map(|c| if c.is_numeric() { '#' } else { c }) {
            if !(c == '#' && out.ends_with('#')) {
                out.push(c);
            }
        }
        out
    };
    has_digit(a) && has_digit(b) && shape(a) == shape(b)
}

/// Is a word of a row the same as before? A field that now holds what the caller typed is.
fn same_word(then: &str, now: &str) -> bool {
    then == now || (then.starts_with([FIELD, TYPED]) && now.starts_with(TYPED))
}

/// By how many seconds a clock or a countdown (`0:12`, `10:04:59`, `12s`, `12 seconds`) went from `then` to `now`; `None` if they are
/// no such thing. `unit` is the word after it. `11:35` may be a time of day as well as 11 minutes and 35 seconds: this is only what the
/// words allow, and proves nothing.
fn clock_moved(then: &str, now: &str, unit: Option<&str>) -> Option<f64> {
    let trim = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    let (then, now) = (trim(then), trim(now));
    let seconds = |w: &str| -> Option<u32> {
        if w.contains(':') {
            let parts: Vec<&str> = w.split(':').collect();
            (2..=3).contains(&parts.len()).then_some(())?;
            return parts.iter().try_fold(0_u32, |t, p| Some(t * 60 + p.parse::<u32>().ok().filter(|v| *v < 100)?));
        }
        let at = w.find(|c: char| !c.is_ascii_digit()).unwrap_or(w.len());
        let unit = if at == w.len() { trim(unit?) } else { w[at..].to_owned() };
        matches!(unit.as_str(), "s" | "sec" | "secs" | "second" | "seconds").then(|| w[..at].parse().ok())?
    };
    Some(f64::from(seconds(&now)?) - f64::from(seconds(&then)?))
}

/// Is `a` what is left of `b` when some words of it are taken out?
fn is_part_of(a: &[&String], b: &[&String]) -> bool {
    let mut b = b.iter();
    a.iter().all(|w| b.any(|x| x == w))
}

/// The values one word had, each with the time it was first seen.
type History = Vec<(Instant, String)>;

/// Did a clock write this? Every value differs from the first by the time that passed, always in one direction, and it was seen to
/// move again after the change that raised the question: a row that was replaced is replaced once, and then stands still.
fn is_clock(h: &History, unit: Option<&str>) -> bool {
    let Some((t0, first)) = h.first() else { return false };
    let moved: Option<Vec<f64>> = h[1..]
        .iter()
        .map(|(t, v)| {
            let (by, passed) = (clock_moved(first, v, unit)?, t.saturating_duration_since(*t0).as_secs_f64());
            ((by.abs() - passed).abs() <= 1.5 + passed / 50.0).then_some(by)
        })
        .collect();
    let Some(moved) = moved else { return false };
    let one_way = |sign: f64| moved.iter().try_fold(0.0, |last, m| (m * sign > last).then_some(m * sign));
    moved.len() >= 2 && (one_way(1.0).is_some() || one_way(-1.0).is_some())
}

impl NodeIdentity {
    /// Compare this identity, taken when the element was chosen, with `now`. One function for every action, the first of a reply
    /// as much as a queued one.
    ///
    /// The role and the name must be the same and the element must not have become disabled. If it is one of several of its kind (in a
    /// list), its row must be the same **to the letter**: a page that re-sorts a list often keeps the elements and writes the text of
    /// other rows into them, and what tells two rows apart can be one letter, a symbol or a time. Guessing which changes are harmless
    /// from a summary of the row, or from what a changed number looks like, is what went wrong four times (C91, C129, C137, C153).
    /// If it stands alone, the words around it must be the same and in the same order (C154); words that only appear or only go are
    /// told apart as [`Sameness::Grown`].
    ///
    /// `ours`: the caller has acted on the page since, and knows that it was unchanged before that. Around an element that stands
    /// alone, a sum in a live region, a hint, a formatted field or the address of a link are then what that action was to bring about.
    #[must_use]
    pub fn compare(&self, now: &Self, ours: bool) -> Sameness {
        if self.role != now.role {
            return Sameness::Different(format!("it was a {} and is now a {}", self.role, now.role));
        }
        if now.disabled && !self.disabled {
            return Sameness::Different("it is disabled now".into());
        }
        let mut drifted = false;
        let mut grown = false;
        let (was, is): (Vec<&str>, Vec<&str>) =
            (self.name.split_whitespace().collect(), now.name.split_whitespace().collect());
        if was != is {
            if was.len() != is.len() || !was.iter().zip(&is).all(|(a, b)| a == b || same_but_digits(a, b)) {
                return Sameness::Renamed;
            }
            drifted = true;
        }
        let replaced = |then: &BTreeSet<String>, now: &BTreeSet<String>| {
            then.difference(now).next().is_some() && now.difference(then).next().is_some()
        };
        let rewritten = || Sameness::Different("the row around it was rewritten".into());
        if replaced(&self.text, &now.text) {
            return rewritten();
        }
        if self.leads_to != now.leads_to && !ours {
            return Sameness::Different("it leads to another address now".into());
        }
        if self.listed || now.listed {
            if self.listed != now.listed || self.row.len() != now.row.len() {
                return rewritten();
            }
            for (a, b) in self.row.iter().zip(&now.row).filter(|(a, b)| !same_word(a, b)) {
                if a.starts_with([FIELD, TYPED, ADDRESS]) || !same_but_digits(a, b) {
                    return rewritten();
                }
                drifted = true;
            }
        } else {
            let part = |of: &'_ Self, live: bool| -> Vec<String> {
                let words = of.row.iter().filter(|w| !w.starts_with([FIELD, TYPED, ADDRESS]));
                words.filter(|w| w.starts_with(LIVE) == live).cloned().collect()
            };
            for live in [false, true] {
                let (a, b) = (part(self, live), part(now, live));
                if a == b || (live && ours) {
                    continue;
                }
                if a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| a == b || same_but_digits(a, b)) {
                    drifted = true;
                    continue;
                }
                let (a, b): (Vec<&String>, Vec<&String>) = (a.iter().collect(), b.iter().collect());
                if !live && !is_part_of(&a, &b) && !is_part_of(&b, &a) {
                    return rewritten();
                }
                grown = true;
            }
            if !self.fields_kept(now) {
                if self.text.is_empty() && now.text.is_empty() {
                    return rewritten();
                }
                grown = true;
            }
        }
        match (drifted, grown && !ours) {
            (true, _) => Sameness::Drifted,
            (false, true) => Sameness::Grown,
            (false, false) => Sameness::Same,
        }
    }

    /// Are the values of the fields around it what they were, or what the caller typed?
    fn fields_kept(&self, now: &Self) -> bool {
        let fields =
            |of: &Self| -> Vec<String> { of.row.iter().filter(|w| w.starts_with([FIELD, TYPED])).cloned().collect() };
        let (a, b) = (fields(self), fields(now));
        a.len() != b.len() || a.iter().zip(&b).all(|(a, b)| same_word(a, b))
    }

    /// The words of its name, then those of its row: the places that [`Page::proves_live`] speaks of.
    fn words(&self) -> Vec<String> {
        self.name.split_whitespace().map(str::to_owned).chain(self.row.iter().cloned()).collect()
    }

    /// The place, among those of [`Page::proves_live`], of the word `i` of its row.
    #[must_use]
    pub fn place_in_row(&self, i: usize) -> usize {
        self.name.split_whitespace().count() + i
    }

    /// `now` is [`Sameness::Drifted`] from this, which stands alone: did nothing change but an age, `1 min ago`, which is one more?
    #[must_use]
    pub fn only_aged(&self, now: &Self) -> bool {
        let (a, b) = (self.words(), now.words());
        let number = |w: &str| w.parse::<u64>().ok();
        !self.listed
            && !now.listed
            && a.len() == b.len()
            && (0..a.len()).filter(|&i| !same_word(&a[i], &b[i])).all(|i| {
                a.get(i + 2).is_some_and(|w| w.trim_matches(|c: char| !c.is_alphanumeric()) == "ago")
                    && number(&a[i]).zip(number(&b[i])).is_some_and(|(a, b)| b == a + 1)
            })
    }

    /// Is the row still told from the other rows, `others`, by what did not change, now that the words at `changed` are live numbers?
    /// Some word must be its own, one that no other row has at that place; the numbers must not be ones that another row had. If they
    /// are not all clocks, the word must be one of letters: a rank stays where it is while the rows move (`3.`, `1st`, `No.1`; C155).
    fn known_by_the_rest(&self, now: &Self, others: &[&Self], changed: &[usize], clocks: bool) -> bool {
        if !self.listed {
            return true;
        }
        let (a, b) = (self.words(), now.words());
        let peers: Vec<Vec<String>> =
            others.iter().filter(|o| o.role == self.role).map(|o| o.words()).filter(|o| o.len() == a.len()).collect();
        if changed.iter().any(|&i| peers.iter().any(|o| o[i] == b[i])) {
            return false;
        }
        (0..a.len()).filter(|i| !changed.contains(i)).any(|i| {
            peers.iter().all(|o| o[i] != a[i])
                && (clocks
                    || (!peers.is_empty()
                        && !has_digit(&a[i])
                        && a[i].chars().filter(|c| c.is_alphabetic()).count() > 1))
        })
    }

    /// Whether an element that was `then` and is `self` now stands where `other`, an element of the same page, stood then: it has
    /// the name `other` had, or (of two elements with one name, the buttons of a list) the numbers of `other`'s row.
    #[must_use]
    pub fn took_the_place_of(&self, then: &Self, other: &Self) -> bool {
        if other.role != then.role {
            return false;
        }
        let (was, now, theirs) = (norm(&then.name), norm(&self.name), norm(&other.name));
        (was != now && now == theirs && !now.is_empty())
            || (was == theirs && self.numbers != then.numbers && self.numbers == other.numbers)
    }
}

/// Raw material for the distiller: the accessibility tree and layout rectangles, as the browser sent them (not parsed here, so
/// the parser can borrow from them without copying).
#[derive(Debug)]
pub struct RawObservation {
    pub url: String,
    pub title: String,
    /// `Accessibility.getFullAXTree` result.
    pub ax: Box<RawValue>,
    /// `DOMSnapshot.captureSnapshot` result.
    pub dom: Box<RawValue>,
    pub viewport: Viewport,
    /// How often the document had changed just before this was read: what is read from the page while the count is still the same is
    /// what this observation shows. -1 if it is not known.
    pub changes: i64,
}

#[derive(Clone)]
pub struct Page {
    conn: Arc<Conn>,
    session: String,
    target: String,
    nav_timeout: Duration,
    /// The longest a mouse event may take to be handled by the page.
    action_timeout: Duration,
    /// What JavaScript dialogs (alert, confirm, prompt) said since the last [`take_dialogs`](Page::take_dialogs).
    dialogs: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// The document, script, XHR and fetch requests that have started and not finished: request id -> (frame id, hash of the address).
    open_requests: Arc<std::sync::Mutex<std::collections::HashMap<String, (String, u64)>>>,
    /// How many requests to each address (by hash) have started since the main document was last replaced, and how many have
    /// started in all.
    seen: Arc<std::sync::Mutex<Seen>>,
    /// Requests that were already open when the current action began (a long poll, a hanging fetch): the page is not waiting
    /// for them on account of the action, so [`wait_quiet`](Page::wait_quiet) does not either.
    baseline: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// What was true when the current action began (see [`Page::begin_action`]).
    began: Arc<std::sync::Mutex<Began>>,
    /// How many waits in a row ended at their cap: a page that never stops changing.
    capped: Arc<std::sync::atomic::AtomicU32>,
}

#[derive(Debug, Default)]
struct Seen {
    per_address: std::collections::HashMap<u64, u32>,
    started: u64,
}

#[derive(Debug, Default)]
struct Began {
    /// Addresses (by hash) that had been requested twice or more: a page that polls. Its requests are not waited for.
    polling: std::collections::HashSet<u64>,
    started: u64,
    mutations: i64,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").field("target", &self.target).finish_non_exhaustive()
    }
}

/// Runs in every document: remembers when anything in it last changed. `count()` is how often, with the changes that the observer has
/// not been told of yet (it is told at the end of the script that makes them): without those, a script that changes the page and reads
/// it afterwards would see the new page under the old count (C151).
const QUIET_SCRIPT: &str = "(() => { if (window.__ibosQuiet) return; const q = { last: performance.now(), n: 0 }; window.__ibosQuiet = q; const add = () => { q.last = performance.now(); q.n++; }; const o = new MutationObserver(add); q.count = () => { if (o.takeRecords().length) add(); return q.n; }; o.observe(document, { subtree: true, childList: true, attributes: true, characterData: true }); })()";

/// The most characters of a dialog's message that are kept.
const MAX_DIALOG: usize = 8000;

/// FNV-1a: a hash of an address, to count requests to it without keeping it.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

fn fmt_err(method: &str, detail: impl Into<String>) -> CdpError {
    CdpError::Format { method: method.to_owned(), detail: detail.into() }
}

impl Page {
    pub(crate) fn new(conn: Arc<Conn>, session: String, target: String) -> Self {
        Self {
            conn,
            session,
            target,
            nav_timeout: Duration::from_secs(20),
            action_timeout: Duration::from_secs(3),
            dialogs: Arc::default(),
            open_requests: Arc::default(),
            seen: Arc::default(),
            baseline: Arc::default(),
            began: Arc::default(),
            capped: Arc::default(),
        }
    }

    pub(crate) async fn setup(&self, window: (u32, u32)) -> Result<(), CdpError> {
        self.watch_dialogs();
        for m in ["Page.enable", "DOM.enable", "Accessibility.enable", "Network.enable"] {
            self.call(m, json!({})).await?;
        }
        self.watch_requests();
        // every document records when its DOM last changed, for `wait_quiet`
        self.call("Page.addScriptToEvaluateOnNewDocument", json!({"source": QUIET_SCRIPT})).await?;
        let _ = self.evaluate(QUIET_SCRIPT).await;
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": window.0, "height": window.1, "deviceScaleFactor": 1, "mobile": false}),
        )
        .await?;
        Ok(())
    }

    /// Answer JavaScript dialogs by themselves: an unanswered `alert()` freezes the page and every call after it. An alert or a
    /// "leave this page?" prompt is accepted; a `confirm` or `prompt` is declined (the page asked for a decision that is not the
    /// agent's to make). What the dialog said is kept for [`take_dialogs`](Self::take_dialogs).
    fn watch_dialogs(&self) {
        let mut events = self.conn.subscribe();
        let (conn, session, log) = (Arc::clone(&self.conn), self.session.clone(), Arc::clone(&self.dialogs));
        tokio::spawn(async move {
            loop {
                let ev = match events.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if ev.method != "Page.javascriptDialogOpening" || ev.session_id.as_deref() != Some(session.as_str()) {
                    continue;
                }
                let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                let kind = p["type"].as_str().unwrap_or("alert").to_owned();
                let accept = matches!(kind.as_str(), "alert" | "beforeunload");
                // The whole message is kept (up to a bound for memory only): whoever shows it to a model cuts it, after it has been
                // checked for private values. A cut here would leave the front of a value in the text, where no check can see it.
                let message: String = p["message"].as_str().unwrap_or("").chars().take(MAX_DIALOG).collect();
                log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((kind, message));
                let _ = conn.call("Page.handleJavaScriptDialog", json!({"accept": accept}), Some(&session)).await;
            }
        });
    }

    /// Keep the set of requests that are still open. Only status is kept: ids, never addresses or contents. A document that
    /// navigates takes its requests with it: the browser may never report them finished.
    fn watch_requests(&self) {
        let mut events = self.conn.subscribe();
        let (session, open, seen) = (self.session.clone(), Arc::clone(&self.open_requests), Arc::clone(&self.seen));
        tokio::spawn(async move {
            let lock = || open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                let ev = match events.recv().await {
                    Ok(ev) => ev,
                    // events were missed: forget what is open rather than wait for requests that may have ended
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        lock().clear();
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if ev.session_id.as_deref() != Some(session.as_str()) {
                    continue;
                }
                match ev.method.as_str() {
                    "Network.requestWillBeSent" => {
                        let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                        if let (Some(id), Some("Document" | "Script" | "XHR" | "Fetch")) =
                            (p["requestId"].as_str(), p["type"].as_str())
                        {
                            // the address as a hash only: what is kept is how often an address is asked for, never the address
                            let hash = fnv(p["request"]["url"].as_str().unwrap_or_default());
                            {
                                let mut s = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                *s.per_address.entry(hash).or_insert(0) += 1;
                                s.started += 1;
                            }
                            lock().insert(id.to_owned(), (p["frameId"].as_str().unwrap_or_default().to_owned(), hash));
                        }
                    }
                    "Network.loadingFinished" | "Network.loadingFailed" => {
                        let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                        if let Some(id) = p["requestId"].as_str() {
                            lock().remove(id);
                        }
                    }
                    "Page.frameNavigated" => {
                        let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                        let frame = &p["frame"];
                        if frame["parentId"].is_null() {
                            // the main document was replaced: whatever its old scripts had in flight no longer matters
                            lock().clear();
                            seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).per_address.clear();
                        } else if let Some(f) = frame["id"].as_str() {
                            lock().retain(|_, (fid, _)| fid != f);
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    /// Number of document, script and fetch requests that have started and not finished.
    pub fn open_requests(&self) -> usize {
        self.open_requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    /// Call before an action. Requests that are open now are not waited for after it (a long poll would otherwise cost the whole
    /// cap after every action), and neither are requests to an address that the page has asked for twice or more already (a page
    /// that polls starts a new request after each one ends). Requests the action itself starts are waited for. Also remembers how
    /// much had happened in the page, so that [`settle`](Self::settle) can tell whether the action did anything.
    pub async fn begin_action(&self) {
        let now: std::collections::HashSet<String> =
            self.open_requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keys().cloned().collect();
        *self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;
        let (polling, started) = {
            let s = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.per_address.iter().filter(|(_, n)| **n >= 2).map(|(h, _)| *h).collect(), s.started)
        };
        let mutations = self
            .evaluate("window.__ibosQuiet ? window.__ibosQuiet.n : 0")
            .await
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(-1);
        *self.began.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Began { polling, started, mutations };
    }

    /// Open requests that count for the wait: not those that were already open when the action began, and not those to an address
    /// that the page polls.
    fn awaited_requests(&self) -> usize {
        let open = self.open_requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let began = self.began.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        open.iter().filter(|(id, (_, hash))| !base.contains(*id) && !began.polling.contains(hash)).count()
    }

    /// Wait until the page is quiet: loaded, no change to the DOM for `quiet`, and no document, script or fetch request open.
    /// Gives up after `cap` (a page that never stops changing). A navigation during the wait starts it over on the new page, because
    /// the new document is not loaded yet. Returns the time waited and whether the page was quiet (`false`: the cap was reached).
    /// It only reads status; the page's requests stay filtered as before. See [`settle`](Self::settle) for the wait after an action.
    pub async fn wait_quiet(&self, quiet: Duration, cap: Duration) -> (Duration, bool) {
        self.settle(quiet, Duration::ZERO, cap).await
    }

    /// The wait after an action: like [`wait_quiet`](Self::wait_quiet), and if the action seems to have done nothing (no change to
    /// the DOM, no request, no dialog) it waits up to `grace` before believing it: a result that a script shows 60 to 150 ms later
    /// (a timer, a debounced search) is then in the next observation. An action that did something is not held for the grace. A
    /// page that never becomes quiet is remembered: the next waits are cut to a quarter of the cap.
    pub async fn settle(&self, quiet: Duration, grace: Duration, cap: Duration) -> (Duration, bool) {
        let cap = if self.capped.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            (cap / 4).max(quiet + Duration::from_millis(40))
        } else {
            cap
        };
        let start = std::time::Instant::now();
        let left = || cap.saturating_sub(start.elapsed());
        // every call to the page has the time that is left, and no more: a page stuck in a loop must not hold the wait past its cap
        let ask = |js: &'static str| async move { tokio::time::timeout(left(), self.evaluate(js)).await };
        // the action just ended: count it as the latest change
        let _ = ask("window.__ibosQuiet && (window.__ibosQuiet.last = performance.now())").await;
        let quiet_ms = quiet.as_secs_f64() * 1000.0;
        let result = loop {
            let status = ask("(() => { const q = window.__ibosQuiet; return [document.readyState, q ? performance.now() - q.last : 1e9, q ? q.n : 0]; })()").await;
            let ok = matches!(&status, Ok(Ok(v)) if v[0] == "complete"
                && v[1].as_f64().is_some_and(|since| since >= quiet_ms)
                && self.awaited_requests() == 0);
            if ok {
                let n = match &status {
                    Ok(Ok(v)) => v[2].as_i64().unwrap_or(0),
                    _ => 0,
                };
                let did = {
                    let b = self.began.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    n != b.mutations
                        || self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).started != b.started
                        || self.has_dialogs()
                };
                if did || start.elapsed() >= grace {
                    break (start.elapsed(), true);
                }
            }
            if start.elapsed() >= cap {
                break (start.elapsed(), false);
            }
            tokio::time::sleep(Duration::from_millis(8).min(left())).await;
        };
        if result.1 {
            self.capped.store(0, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.capped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        result
    }

    /// Dialogs that appeared since the last call, as `(kind, whole message)`.
    pub fn take_dialog_events(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.dialogs.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Dialogs that appeared since the last call, as `kind: message` (the message cut to 200 characters).
    pub fn take_dialogs(&self) -> Vec<String> {
        self.take_dialog_events()
            .into_iter()
            .map(|(k, m)| format!("{k}: {}", m.chars().take(200).collect::<String>()))
            .collect()
    }

    /// Whether a dialog has appeared since the last [`take_dialog_events`](Self::take_dialog_events).
    pub fn has_dialogs(&self) -> bool {
        !self.dialogs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, CdpError> {
        self.conn.call(method, params, Some(&self.session)).await
    }

    /// The longest a mouse event of a click may take to be handled by the page (default 3 s): a page stuck in a loop must not hold
    /// the caller for as long as the loop runs.
    #[must_use]
    pub fn with_action_timeout(mut self, t: Duration) -> Self {
        self.action_timeout = t;
        self
    }

    #[must_use]
    pub fn with_navigation_timeout(mut self, t: Duration) -> Self {
        self.nav_timeout = t;
        self
    }

    /// Check every network request this tab makes (page, scripts, images, `fetch`, frames) against `allow`, and block those it
    /// refuses before they leave the browser. Returns once interception is active, so nothing slips through between the call
    /// and the first navigation.
    ///
    /// Not covered: requests made by other targets (cross-origin frames in their own process, workers), and `WebSockets`.
    pub async fn restrict_requests(&self, allow: RequestFilter) -> Result<(), CdpError> {
        let mut events = self.conn.subscribe();
        self.call("Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]})).await?;
        let (conn, session) = (Arc::clone(&self.conn), self.session.clone());
        tokio::spawn(async move {
            loop {
                let ev = match events.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "request filter fell behind; some requests may stay paused");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if ev.method != "Fetch.requestPaused" || ev.session_id.as_deref() != Some(session.as_str()) {
                    continue;
                }
                let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                let (Some(id), Some(url)) = (p["requestId"].as_str(), p["request"]["url"].as_str()) else { continue };
                let _ = if allow(url) {
                    conn.call("Fetch.continueRequest", json!({"requestId": id}), Some(&session)).await
                } else {
                    tracing::info!(%url, "blocked a request to a site that is not allowed");
                    conn.call(
                        "Fetch.failRequest",
                        json!({"requestId": id, "errorReason": "BlockedByClient"}),
                        Some(&session),
                    )
                    .await
                };
            }
        });
        Ok(())
    }

    /// Evaluate a JavaScript expression and return its JSON value.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, CdpError> {
        let r = self
            .call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true}))
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(fmt_err("Runtime.evaluate", ex["text"].as_str().unwrap_or("exception")));
        }
        Ok(r["result"]["value"].clone())
    }

    pub async fn url(&self) -> Result<String, CdpError> {
        Ok(self.evaluate("location.href").await?.as_str().unwrap_or_default().to_owned())
    }

    pub async fn title(&self) -> Result<String, CdpError> {
        Ok(self.evaluate("document.title").await?.as_str().unwrap_or_default().to_owned())
    }

    /// Navigate and wait until the document is complete (or the navigation timeout passes).
    pub async fn navigate(&self, url: &str) -> Result<(), CdpError> {
        self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        self.capped.store(0, std::sync::atomic::Ordering::Relaxed);
        let r = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(err) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(CdpError::Navigation(format!("{url}: {err}")));
        }
        self.wait_ready(self.nav_timeout).await
    }

    /// Wait for `document.readyState == "complete"`. The deadline covers the whole wait, including a page that is so busy
    /// (an endless script) that even a single poll would not return.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<(), CdpError> {
        let poll = async {
            loop {
                if self.evaluate("document.readyState").await.is_ok_and(|v| v == "complete") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        };
        tokio::time::timeout(timeout, poll)
            .await
            .map_err(|_| CdpError::Timeout(timeout, "the page to finish loading".into()))
    }

    pub async fn viewport(&self) -> Result<Viewport, CdpError> {
        let m = self.call("Page.getLayoutMetrics", json!({})).await?;
        let v = &m["cssVisualViewport"];
        Ok(Viewport {
            width: v["clientWidth"].as_f64().unwrap_or(1280.0),
            height: v["clientHeight"].as_f64().unwrap_or(800.0),
        })
    }

    /// Fetch what the distiller needs: accessibility tree, layout rectangles, URL, title and viewport.
    pub async fn observe_raw(&self) -> Result<RawObservation, CdpError> {
        let s = Some(self.session.as_str());
        let changes = self.changes().await;
        let (ax, dom, viewport, url, title) = tokio::try_join!(
            self.conn.call_raw("Accessibility.getFullAXTree", json!({}), s),
            self.conn.call_raw(
                "DOMSnapshot.captureSnapshot",
                json!({"computedStyles": ["cursor"], "includeDOMRects": true}),
                s
            ),
            self.viewport(),
            self.url(),
            self.title(),
        )?;
        Ok(RawObservation { url, title, ax, dom, viewport, changes })
    }

    /// How often the document has changed since it was opened, -1 if that is not known.
    async fn changes(&self) -> i64 {
        let n = self.evaluate("window.__ibosQuiet ? window.__ibosQuiet.count() : -1").await;
        n.ok().and_then(|v| v.as_i64()).unwrap_or(-1)
    }

    /// The stable backend node id of the first element matching a CSS selector, if any.
    pub async fn backend_id_for_selector(&self, selector: &str) -> Result<Option<i64>, CdpError> {
        let doc = self.call("DOM.getDocument", json!({"depth": 0})).await?;
        let root = doc["root"]["nodeId"].as_i64().ok_or_else(|| fmt_err("DOM.getDocument", "no root"))?;
        let found = self.call("DOM.querySelector", json!({"nodeId": root, "selector": selector})).await?;
        let node = found["nodeId"].as_i64().unwrap_or(0);
        if node == 0 {
            return Ok(None);
        }
        let d = self.call("DOM.describeNode", json!({"nodeId": node})).await?;
        Ok(d["node"]["backendNodeId"].as_i64())
    }

    /// `(role, name)` of one element as the accessibility tree reports it now, or `None` if it is gone (or hidden from the tree).
    /// One small call; it does not read the page.
    pub async fn describe_node(&self, backend_id: i64) -> Result<Option<(String, String)>, CdpError> {
        let r = match self
            .call("Accessibility.getPartialAXTree", json!({"backendNodeId": backend_id, "fetchRelatives": false}))
            .await
        {
            Ok(r) => r,
            Err(CdpError::Protocol { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let node = r["nodes"].as_array().and_then(|a| a.first());
        Ok(node.filter(|n| n["ignored"] != true).map(|n| {
            let text = |k: &str| match &n[k]["value"] {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (text("role"), text("name"))
        }))
    }

    /// What an element is, for telling later whether it is still the one that was chosen: its role and name as the accessibility
    /// tree reports them, whether it is disabled, and the words of the row, card or label it sits in (see [`NodeIdentity`]).
    /// `None` if it is gone or hidden from the tree. The one function that every check of "is this still the element" uses, at
    /// observation time and at action time.
    pub async fn identity_of(&self, backend_id: i64) -> Result<Option<NodeIdentity>, CdpError> {
        const WHERE: &str = r"function() {
            const el = this.nodeType === 3 ? this.parentElement : this;
            const up = n => n.parentElement || (n.getRootNode && n.getRootNode().host) || null;
            const SKIP = /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|HEAD)$/;
            const ROW = 'tr,li,[role=row],[role=listitem],[role=option],[role=treeitem],article';
            const LIVE = '[role=status],[role=alert],[role=log],[role=timer],[role=progressbar],[aria-live]:not([aria-live=off]),output,time,progress,meter';
            const words = s => (String(s || '').toLowerCase().match(/\p{L}[\p{L}\p{M}]+/gu) || []);
            const collect = (root, skip) => {
                const t = [], v = [];
                let budget = 1500;
                const walk = n => {
                    if (n === skip || budget-- <= 0) return;
                    if (n.nodeType === 3) { t.push(n.data); return; }
                    if (n.nodeType !== 1 || SKIP.test(n.tagName) || n.matches(LIVE)) return;
                    for (const a of ['alt', 'aria-label', 'title']) { const x = n.getAttribute(a); if (x) t.push(x); }
                    const tag = n.tagName;
                    if (tag === 'INPUT') {
                        if (!/^(checkbox|radio|button|submit|reset|hidden|file|image|color|range)$/.test(n.type)) v.push(n.value);
                        return;
                    }
                    if (tag === 'TEXTAREA') { v.push(n.value); return; }
                    if (tag === 'SELECT') { const o = n.selectedOptions && n.selectedOptions[0]; if (o) v.push(o.text); return; }
                    for (let c = n.firstChild; c; c = c.nextSibling) walk(c);
                    if (n.shadowRoot) for (let c = n.shadowRoot.firstChild; c; c = c.nextSibling) walk(c);
                };
                walk(root);
                const text = t.join(' ');
                return { t: new Set(words(text)), v: new Set(words(v.join(' '))), n: new Set(text.match(/\d+/g) || []) };
            };
            // the nearest ancestor that has words besides the element's own, and up to two more levels (stopping at a row or a
            // list item); not so far up that it holds the page
            let best = null, bestAt = null, levels = 0, a = up(el);
            for (let depth = 0; a && depth < 10; depth++, a = up(a)) {
                if (a === document.body || a === document.documentElement) break;
                const c = collect(a, el);
                if (c.t.size + c.v.size > 150) break;
                if (!best && c.t.size + c.v.size === 0) continue;
                best = c;
                bestAt = a;
                levels++;
                if (levels >= 3 || a.matches(ROW)) break;
            }
            // ---- the exact text of the row ----
            const typed = window.__ibosTyped;
            const field = (n, v) => (typed && typed.get(n) === v ? '\u0003' : '\u0002') + v;
            // every word under `root` as it is, in document order; a value, not of the element itself, is one word. Live regions are taken
            // like all else, or left out (`live` = 'skip'), or marked (`live` = 'mark')
            const exact = (root, live) => {
                const out = [];
                let budget = 2500, mark = '';
                const put = s => { for (const w of String(s || '').split(/\s+/)) if (w) out.push(mark + w); };
                const walk = n => {
                    if (budget-- <= 0) return;
                    if (n.nodeType === 3) { put(n.data); return; }
                    if (n.nodeType !== 1 || SKIP.test(n.tagName)) return;
                    if (live && !mark && n.tagName !== 'TIME' && n.matches(LIVE)) {
                        if (live === 'skip') return;
                        mark = '\u0006';
                        walk(n);
                        mark = '';
                        return;
                    }
                    for (const a of ['alt', 'aria-label', 'title', 'placeholder']) put(n.getAttribute(a));
                    const tag = n.tagName;
                    if (tag === 'IMG' && n.getAttribute('src')) out.push('\u0004' + n.getAttribute('src').slice(0, 300));
                    if (tag === 'A' && n.getAttribute('href')) out.push('\u0004' + n.getAttribute('href'));
                    if (tag === 'METER' || (tag === 'PROGRESS' && n.hasAttribute('value'))) put(String(n.value));
                    if (tag === 'INPUT') {
                        if (/^(button|submit|reset)$/.test(n.type)) put(n.value);
                        else if (n !== el && !/^(checkbox|radio|hidden|file|image|password)$/.test(n.type)) out.push(field(n, n.value));
                        return;
                    }
                    if (tag === 'TEXTAREA') { if (n !== el) out.push(field(n, n.value)); return; }
                    if (tag === 'SELECT') { const o = n.selectedOptions && n.selectedOptions[0]; if (o && n !== el) out.push(field(n, o.text)); return; }
                    if (n.isContentEditable) { if (n !== el) out.push(field(n, n.textContent)); return; }
                    for (let c = n.firstChild; c; c = c.nextSibling) walk(c);
                    if (n.shadowRoot) for (let c = n.shadowRoot.firstChild; c; c = c.nextSibling) walk(c);
                };
                walk(root);
                return out;
            };
            const kind = n => n.tagName + (n.tagName === 'INPUT' ? ':' + n.type : '') + '|' + (n.getAttribute('role') || '');
            // what an element is called, without numbers and single letters: `Select row 3` and `Select row 4` are called the same
            const called = n => {
                const own = /^(INPUT|SELECT|TEXTAREA)$/.test(n.tagName);
                const s = n.getAttribute('aria-label') || (own ? (n.labels && n.labels[0] && n.labels[0].textContent) || (/^(button|submit|reset)$/.test(n.type) ? n.value : n.placeholder || n.name) : n.textContent) || n.title || '';
                return s.slice(0, 200).toLowerCase().replace(/\d+/g, '#').replace(/[^\p{L}\p{M}#]+/gu, ' ').replace(/(^| )\p{L}(?= |$)/gu, '$1#').trim();
            };
            const myKind = kind(el), myCall = called(el);
            // does `s`, a neighbour of `a` (which is or holds the element), hold an element like it? `same`: that is called the same, too
            const mate = (s, a, same) => {
                if (s.nodeType !== 1) return false;
                if (s.tagName === a.tagName && a.tagName.includes('-')) return true; // a custom element, closed to us
                const like = n => kind(n) === myKind && (!same || called(n) === myCall);
                if (like(s)) return true;
                const all = s.getElementsByTagName(el.tagName);
                for (let i = 0; i < all.length && i < 40; i++) if (like(all[i])) return true;
                return false;
            };
            const hasMate = (a, same) => {
                for (const dir of ['previousElementSibling', 'nextElementSibling'])
                    for (let s = a[dir], i = 0; s && i < 12; s = s[dir], i++) if (mate(s, a, same)) return true;
                return false;
            };
            // what stands beside `a` up to the next one like it, on both sides: rows that no element holds together (a heading and a button)
            const beside = (a, same, live) => {
                const out = [];
                for (const dir of ['previousSibling', 'nextSibling']) {
                    const found = [];
                    for (let s = a[dir], i = 0; s && i < 12 && found.length < 2; s = s[dir], i++) {
                        if (mate(s, a, same)) break;
                        const t = s.nodeType === 1 || s.nodeType === 3 ? exact(s, live) : [];
                        if (t.length) found.push(t);
                    }
                    if (dir === 'previousSibling') found.reverse();
                    out.push(...found.flat());
                }
                return out;
            };
            // The row: the widest part of the page (of a bounded size) that has a neighbour with an element of the same name, else the
            // narrowest that has text and a neighbour with an element of the same kind, and the list item or table row around that; not
            // a whole section of the page.
            const own = exact(el).length;
            let group = null, near = null, nearBeside = [];
            for (let a = el, d = 0; a && d < 14 && a !== document.body && a !== document.documentElement; d++, a = up(a)) {
                if (a.nodeType !== 1) continue;
                if (hasMate(a, true) && (!group || a.textContent.length <= 4000)) group = a;
                if (group || (near && (near.matches(ROW) || !a.matches(ROW))) || !hasMate(a, false)) continue;
                if (a.textContent.length > 1500 || a.getElementsByTagName(el.tagName).length > 8) continue;
                const text = exact(a).length > own, side = text ? [] : beside(a, false, '');
                if (text || side.length) { near = a; nearBeside = side; }
            }
            // where a click leads
            const link = el.closest('a[href]'), submits = el.form && /^(submit|image)$/.test(el.type);
            const to = link ? link.getAttribute('href') : submits ? el.getAttribute('formaction') || el.form.getAttribute('action') || '' : '';
            let row;
            if (group) row = exact(group).concat(beside(group, true, ''));
            else if (near) row = exact(near).concat(nearBeside);
            else row = bestAt ? exact(bestAt, 'mark') : exact(el, 'mark').concat(beside(el, false, 'mark'));
            // changes inside a shadow tree, or of a document in a frame, are not in the count of the page
            const q = window.__ibosQuiet, c = q && window === window.top && el.getRootNode() === document ? q.count() : -1;
            return JSON.stringify({ t: best ? [...best.t] : [], v: best ? [...best.v] : [], n: best ? [...best.n] : [], c, r: row, l: !!(group || near), a: to });
        }";
        let Some((role, name, disabled)) = self.partial_ax(backend_id).await? else { return Ok(None) };
        // without what is around it there is no identity: two of them would compare equal, whatever the page did
        let around = self.call_on(backend_id, WHERE, json!([])).await?;
        let around: Value =
            serde_json::from_str(&around).map_err(|e| fmt_err("Runtime.callFunctionOn", e.to_string()))?;
        let words = |k: &str| -> Vec<String> {
            around[k]
                .as_array()
                .map_or_else(Default::default, |a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
        };
        let set = |k: &str| -> BTreeSet<String> { words(k).into_iter().collect() };
        let changes = around["c"].as_i64().unwrap_or(-1);
        Ok(Some(NodeIdentity {
            role,
            name,
            disabled,
            listed: around["l"] == true,
            row: words("r"),
            leads_to: around["a"].as_str().unwrap_or_default().to_owned(),
            text: set("t"),
            values: set("v"),
            numbers: set("n"),
            changes,
            taken: Instant::now(),
        }))
    }

    /// [`identity_of`](Self::identity_of) for many elements at once (their calls overlap), as the page is now. Elements that are
    /// gone, hidden or too slow are left out. Meant to run beside the model's reply, so that it costs no time.
    pub async fn identities(&self, ids: &[i64]) -> std::collections::HashMap<i64, NodeIdentity> {
        use futures_util::StreamExt as _;
        let mut found = std::collections::HashMap::new();
        let mut each = futures_util::stream::iter(ids.iter().copied())
            .map(|id| async move { (id, self.identity_of(id).await) })
            .buffer_unordered(24);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some((id, r))) = tokio::time::timeout_at(deadline, each.next()).await {
            if let Ok(Some(i)) = r {
                found.insert(id, i);
            }
        }
        found
    }

    /// Only numbers of the element changed since `then` was recorded ([`Sameness::Drifted`]), it is `now` this. Is that a clock or a
    /// live value of the same row, or does another row stand there (C153)? What the numbers look like cannot tell: `11:35` that became
    /// `11:36` is one second or the next slot of a timetable. So the element is watched, for [`WATCH`] at most: a number that lives moves
    /// again under our eyes, and a row that was replaced stands still. `Some` is what the element is now, if that was seen.
    ///
    /// A clock that shows seconds must keep time (see [`is_clock`]). Any other number is accepted only if `again` (the model has looked
    /// at the page again and asked for the same element), if it changes twice more, and if no number went from one row to another.
    /// `others` are the elements that were recorded with `then`, by id; `doubtful` the places in it that did not agree with what was shown.
    pub async fn proves_live(
        &self,
        backend_id: i64,
        then: &NodeIdentity,
        now: &NodeIdentity,
        others: &[(i64, &NodeIdentity)],
        doubtful: &[usize],
        again: bool,
    ) -> Result<Option<NodeIdentity>, CdpError> {
        let start = then.words();
        let mut seen: Vec<History> = start.iter().map(|w| vec![(then.taken, w.clone())]).collect();
        let mut now = now.clone();
        let watched = Instant::now();
        loop {
            let words = now.words();
            if words.len() != start.len() || !matches!(then.compare(&now, false), Sameness::Same | Sameness::Drifted) {
                return Ok(None);
            }
            for (h, w) in seen.iter_mut().zip(&words) {
                if h.last().is_some_and(|(_, last)| !same_word(last, w)) {
                    h.push((now.taken, w.clone()));
                }
            }
            let changed: Vec<usize> = (0..seen.len()).filter(|i| seen[*i].len() > 1 || doubtful.contains(i)).collect();
            let unit = |i: usize| start.get(i + 1).filter(|u| words.get(i + 1) == Some(u)).map(String::as_str);
            // could it still turn out to be a clock? if not, and no other number will do, there is nothing to wait for
            let maybe_clock = |i: usize| seen[i].iter().all(|(_, v)| clock_moved(&start[i], v, unit(i)).is_some());
            if changed.is_empty() || !(again || changed.iter().all(|&i| maybe_clock(i))) {
                return Ok(None);
            }
            let clocks: Vec<bool> = changed.iter().map(|&i| is_clock(&seen[i], unit(i))).collect();
            if changed.iter().zip(&clocks).all(|(&i, clock)| *clock || (again && seen[i].len() >= 4)) {
                let all_clocks = clocks.iter().all(|c| *c);
                let peers: Vec<&NodeIdentity> = others.iter().map(|(_, o)| *o).collect();
                if !then.known_by_the_rest(&now, &peers, &changed, all_clocks)
                    || (!all_clocks && self.rows_moved(backend_id, then, others, &changed).await)
                {
                    return Ok(None);
                }
                return Ok(Some(now));
            }
            if watched.elapsed() >= WATCH {
                return Ok(None);
            }
            tokio::time::sleep(WATCH_EVERY).await;
            match self.identity_of(backend_id).await? {
                Some(i) => now = i,
                None => return Ok(None),
            }
        }
    }

    /// Does one of the rows beside `then` now have, at one of these places, what another of them had there? Then the rows moved.
    async fn rows_moved(
        &self,
        backend_id: i64,
        then: &NodeIdentity,
        others: &[(i64, &NodeIdentity)],
        places: &[usize],
    ) -> bool {
        let len = then.words().len();
        let mut had: Vec<(i64, Vec<String>)> = others
            .iter()
            .filter(|(id, o)| *id != backend_id && o.role == then.role && o.listed && then.listed)
            .map(|(id, o)| (*id, o.words()))
            .filter(|(_, w)| w.len() == len)
            .collect();
        had.push((backend_id, then.words()));
        let ids: Vec<i64> = had.iter().map(|(id, _)| *id).filter(|id| *id != backend_id).collect();
        self.identities(&ids).await.iter().any(|(id, now)| {
            let now = now.words();
            now.len() != len
                || places.iter().any(|&i| {
                    let mine = had.iter().find(|(o, _)| o == id).map(|(_, w)| &w[i]);
                    mine != Some(&now[i]) && had.iter().any(|(o, w)| o != id && w[i] == now[i])
                })
        })
    }

    /// `(role, name, disabled)` of one element as the accessibility tree reports it now.
    async fn partial_ax(&self, backend_id: i64) -> Result<Option<(String, String, bool)>, CdpError> {
        let r = match self
            .call("Accessibility.getPartialAXTree", json!({"backendNodeId": backend_id, "fetchRelatives": false}))
            .await
        {
            Ok(r) => r,
            Err(CdpError::Protocol { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let node = r["nodes"].as_array().and_then(|a| a.first());
        Ok(node.filter(|n| n["ignored"] != true).map(|n| {
            let text = |k: &str| match &n[k]["value"] {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            let disabled = n["properties"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p["name"] == "disabled" && p["value"]["value"] == true));
            (text("role"), text("name"), disabled)
        }))
    }

    /// Points inside the element where a click can be tried: its centre first, then the middle of each quarter.
    async fn click_points(&self, backend_id: i64) -> Result<Vec<(f64, f64)>, CdpError> {
        let _ = self.call("DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": backend_id})).await;
        let m = self.call("DOM.getBoxModel", json!({"backendNodeId": backend_id})).await?;
        let q: Vec<f64> = m["model"]["content"]
            .as_array()
            .ok_or_else(|| fmt_err("DOM.getBoxModel", "no content quad"))?
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        if q.len() < 8 {
            return Err(fmt_err("DOM.getBoxModel", "malformed quad"));
        }
        let (xs, ys) = ([q[0], q[2], q[4], q[6]], [q[1], q[3], q[5], q[7]]);
        let (x0, x1) = (xs.iter().copied().fold(f64::MAX, f64::min), xs.iter().copied().fold(f64::MIN, f64::max));
        let (y0, y1) = (ys.iter().copied().fold(f64::MAX, f64::min), ys.iter().copied().fold(f64::MIN, f64::max));
        let centre = ((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0);
        let (w, h) = (x1 - x0, y1 - y0);
        Ok(vec![
            centre,
            (x0 + w * 0.25, y0 + h * 0.25),
            (x0 + w * 0.75, y0 + h * 0.25),
            (x0 + w * 0.25, y0 + h * 0.75),
            (x0 + w * 0.75, y0 + h * 0.75),
        ])
    }

    /// Click the element, like a user: move the mouse to a point of it, look at what is under the pointer *then* (a menu that opens on
    /// hover can cover the element), and press only if that is the element or what acts for it. If every point belongs to another
    /// element (an overlay, a dialog, a banner), nothing is clicked and the error says what covers it: a click that lands on another
    /// element does something the caller did not choose. A disabled element is not clicked.
    ///
    /// What counts as the element: it, anything inside it, its label (or the control of its label), the element that acts on a click
    /// on what was hit when that is the element or an ancestor of it (a custom checkbox drawn over the real one, a card with a
    /// stretched link, an inert layer over a button whose parent has the listener), the host of the shadow tree it is in, and the
    /// only link or button of the small block around an element that cannot be clicked itself.
    pub async fn click(&self, backend_id: i64) -> Result<(), CdpError> {
        const HIT: &str = r#"function(x, y) {
            const INTERACTIVE = 'a[href],button,input,select,textarea,summary,label,[role=button],[role=link],[role=checkbox],[role=radio],[role=switch],[role=menuitem],[role=tab],[role=option],[onclick],[tabindex]:not([tabindex="-1"])';
            const el = this.nodeType === 3 ? this.parentElement : this; // a run of text is judged by its element
            // the parent, through the boundary of a shadow tree (open or closed)
            const up = n => (n.parentNode && n.parentNode.nodeType === 11) ? n.parentNode.host : n.parentNode;
            const inside = (a, b) => { for (let n = b; n; n = up(n)) if (n === a) return true; return false; };
            if (el.disabled || el.getAttribute('aria-disabled') === 'true' || (el.closest && el.closest('fieldset[disabled],[aria-disabled=true]'))) return 'disabled';
            let hit = document.elementFromPoint(x, y);
            while (hit && hit.shadowRoot) {
                const inner = hit.shadowRoot.elementFromPoint(x, y);
                if (!inner || inner === hit) break;
                hit = inner;
            }
            if (!hit) return 'nothing is at that point of the page';
            if (inside(el, hit)) return 'ok';
            // the element sits in the (shadow) tree of what was hit: a custom element covers the point, the element is part of it
            const crosses = (a, b) => { for (let n = b; n && n !== a; n = up(n)) if (n.parentNode && n.parentNode.nodeType === 11) return true; return false; };
            if (inside(hit, el) && crosses(hit, el)) return 'ok';
            // what acts on a click on a node: the control of a label, else the nearest interactive element (never the page itself)
            const actor = n => {
                for (let m = n; m && m !== document.body && m !== document.documentElement; m = up(m)) {
                    if (m.nodeType === 1 && (m.matches(INTERACTIVE) || m.onclick)) return m.tagName === 'LABEL' && m.control ? m.control : m;
                }
                return null;
            };
            const acts = actor(hit), mine = actor(el);
            if (acts && (acts === el || acts === mine || inside(acts, el))) return 'ok';
            // an element that cannot be clicked itself (an image, a heading) inside a small block whose only link or button is what
            // was hit: a card with a stretched link
            if (!mine && acts) {
                let c = el.parentElement;
                for (let i = 0; c && i < 4; c = c.parentElement, i++) {
                    if (c.contains(hit)) { if (c.querySelectorAll(INTERACTIVE).length === 1) return 'ok'; break; }
                }
            }
            const name = (hit.getAttribute('aria-label') || hit.innerText || hit.value || '').trim().replace(/\s+/g, ' ').slice(0, 40);
            return hit.tagName.toLowerCase() + (name ? ' "' + name + '"' : '');
        }"#;
        let mut covered = String::new();
        let limit = self.action_timeout;
        for (x, y) in self.click_points(backend_id).await? {
            let mouse = |kind: &'static str, x: f64, y: f64| async move {
                let params = json!({"type": kind, "x": x, "y": y, "button": if kind == "mouseMoved" { "none" } else { "left" }, "buttons": u8::from(kind == "mousePressed"), "clickCount": u8::from(kind != "mouseMoved")});
                // a handler that never returns (an endless loop) must not hold the caller past the limit
                match tokio::time::timeout(limit, self.call("Input.dispatchMouseEvent", params)).await {
                    Ok(r) => r.map(|_| ()),
                    Err(_) => Err(CdpError::Timeout(limit, "the page to take the mouse event (it is busy)".into())),
                }
            };
            // move first: a menu or a layer that the pointer opens is in place before the point is judged
            mouse("mouseMoved", x, y).await?;
            let verdict = self.call_on(backend_id, HIT, json!([{"value": x}, {"value": y}])).await?;
            if verdict == "disabled" {
                return Err(CdpError::Refused("this element is disabled; nothing was clicked".into()));
            }
            if verdict != "ok" {
                covered = verdict;
                continue;
            }
            mouse("mousePressed", x, y).await?;
            // a layer that the press itself opened would take the release: let go outside the page instead
            let still = self.call_on(backend_id, HIT, json!([{"value": x}, {"value": y}])).await.unwrap_or_default();
            if still != "ok" {
                mouse("mouseReleased", -10.0, -10.0).await?;
                return Err(CdpError::Refused(format!(
                    "another element appeared over it when the mouse went down ({still}); the click was not completed. Look at the page again"
                )));
            }
            mouse("mouseReleased", x, y).await?;
            return Ok(());
        }
        Err(CdpError::Refused(format!(
            "another element covers it ({covered}); nothing was clicked. Look at the page again"
        )))
    }

    /// Put `text` into a text field, checkbox-free: the field must be an input or text area that is not disabled, or a
    /// content-editable element. For ordinary fields the value is set inside the page and the `input` and `change` events fire, so
    /// no keystroke can land in another element or frame that happens to hold the focus. Anything else is refused with a reason
    /// (typing "at" a heading used to go into whatever was focused before).
    pub async fn type_text(&self, backend_id: i64, text: &str, clear: bool) -> Result<(), CdpError> {
        const JS: &str = r"function(text, clear) {
            const el = this, tag = el.tagName;
            const notText = ['checkbox','radio','button','submit','reset','file','image','color','range','hidden'];
            const isInput = tag === 'INPUT' && !notText.includes((el.type || '').toLowerCase());
            if (!(isInput || tag === 'TEXTAREA' || el.isContentEditable))
                return 'This element does not take typed text (it is a ' + tag.toLowerCase() + '). Use select for a drop-down, click for a button, checkbox or link.';
            if (el.disabled || el.readOnly) return 'This field is disabled or read-only.';
            if (tag === 'INPUT' || tag === 'TEXTAREA') {
                const proto = tag === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                const set = Object.getOwnPropertyDescriptor(proto, 'value').set;
                el.focus();
                set.call(el, clear ? text : el.value + text);
                el.dispatchEvent(new Event('input', {bubbles: true}));
                el.dispatchEvent(new Event('change', {bubbles: true}));
                (window.__ibosTyped = window.__ibosTyped || new WeakMap()).set(el, el.value);
                return 'ok';
            }
            el.focus();
            if (document.activeElement !== el && !el.contains(document.activeElement)) return 'Could not focus this field.';
            if (clear) { const r = document.createRange(); r.selectNodeContents(el); const s = getSelection(); s.removeAllRanges(); s.addRange(r); }
            document.execCommand('insertText', false, text);
            (window.__ibosTyped = window.__ibosTyped || new WeakMap()).set(el, el.textContent);
            return 'ok';
        }";
        let verdict = self.call_on(backend_id, JS, json!([{"value": text}, {"value": clear}])).await?;
        if verdict == "ok" { Ok(()) } else { Err(CdpError::Refused(verdict)) }
    }

    /// Choose an option of a drop-down by its visible text (or value, or a part of the text) and fire `input` and `change`.
    /// Returns the text of the option chosen.
    pub async fn select_option(&self, backend_id: i64, wanted: &str) -> Result<String, CdpError> {
        const JS: &str = r#"function(want) {
            const el = this;
            if (el.tagName !== 'SELECT') return 'This element is not a drop-down.';
            if (el.disabled) return 'This drop-down is disabled.';
            const w = want.trim().toLowerCase(), opts = Array.from(el.options);
            const o = opts.find(o => o.text.trim().toLowerCase() === w) || opts.find(o => o.value.toLowerCase() === w)
                || opts.find(o => o.text.trim().toLowerCase().includes(w));
            if (!o) return 'No option matches "' + want + '". Options: ' + opts.map(o => o.text.trim()).slice(0, 12).join(', ');
            if (o.disabled) return 'That option is disabled.';
            el.value = o.value;
            el.dispatchEvent(new Event('input', {bubbles: true}));
            el.dispatchEvent(new Event('change', {bubbles: true}));
            const now = el.selectedOptions[0];
            (window.__ibosTyped = window.__ibosTyped || new WeakMap()).set(el, now ? now.text : '');
            return 'ok:' + o.text.trim();
        }"#;
        let verdict = self.call_on(backend_id, JS, json!([{"value": wanted}])).await?;
        verdict.strip_prefix("ok:").map(str::to_owned).ok_or(CdpError::Refused(verdict))
    }

    /// Run a function with the element as `this` and return its string result.
    async fn call_on(&self, backend_id: i64, function: &str, arguments: Value) -> Result<String, CdpError> {
        let obj = self.call("DOM.resolveNode", json!({"backendNodeId": backend_id})).await?;
        let object_id =
            obj["object"]["objectId"].as_str().ok_or_else(|| fmt_err("DOM.resolveNode", "no objectId"))?.to_owned();
        let r = self
            .call(
                "Runtime.callFunctionOn",
                json!({"objectId": object_id, "functionDeclaration": function, "arguments": arguments, "returnByValue": true}),
            )
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(fmt_err("Runtime.callFunctionOn", ex["text"].as_str().unwrap_or("exception")));
        }
        Ok(r["result"]["value"].as_str().unwrap_or_default().to_owned())
    }

    /// Scroll the page vertically by `dy` CSS pixels.
    pub async fn scroll(&self, dy: i64) -> Result<(), CdpError> {
        self.evaluate(&format!("window.scrollBy(0, {dy})")).await.map(|_| ())
    }

    /// JPEG screenshot of the viewport.
    pub async fn screenshot_jpeg(&self, quality: u8) -> Result<Vec<u8>, CdpError> {
        let r =
            self.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": quality.clamp(1, 100)})).await?;
        let b64 = r["data"].as_str().ok_or_else(|| fmt_err("Page.captureScreenshot", "no data"))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| fmt_err("Page.captureScreenshot", e.to_string()))
    }

    /// Close the tab.
    pub async fn close(&self) {
        let _ = self.conn.call("Target.closeTarget", json!({"targetId": self.target}), None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(words: &str) -> NodeIdentity {
        NodeIdentity {
            role: "button".into(),
            name: "Choose".into(),
            disabled: false,
            listed: true,
            row: words.split_whitespace().map(str::to_owned).collect(),
            leads_to: String::new(),
            text: BTreeSet::new(),
            values: BTreeSet::new(),
            numbers: BTreeSet::new(),
            changes: 0,
            taken: Instant::now(),
        }
    }

    #[test]
    fn a_clock_is_a_number_that_keeps_time_and_is_seen_to_go_on() {
        let t0 = Instant::now();
        let ran = |values: &[(u64, &str)], unit: Option<&str>| {
            let h: History = values.iter().map(|(ms, v)| (t0 + Duration::from_millis(*ms), (*v).to_owned())).collect();
            is_clock(&h, unit)
        };
        assert!(ran(&[(0, "10:00"), (900, "9:59"), (1900, "9:58")], None));
        assert!(ran(&[(0, "10:59:59"), (2100, "11:00:01"), (2900, "11:00:02")], None));
        assert!(ran(&[(0, "12s"), (900, "11s"), (1900, "10s")], None));
        assert!(ran(&[(0, "12"), (900, "11"), (1900, "10")], Some("seconds")));
        // one change is no proof, whatever it looks like (C153)
        assert!(!ran(&[(0, "11:35"), (600, "11:36")], None));
        // not in time, to and fro, no clock at all
        assert!(!ran(&[(0, "11:35"), (600, "11:45"), (1600, "11:46")], None));
        assert!(!ran(&[(0, "11:35"), (600, "11:36"), (1600, "11:35")], None));
        assert!(!ran(&[(0, "8"), (600, "9"), (1600, "10")], Some("days")));
    }

    #[test]
    fn a_row_is_known_by_a_word_of_its_own_and_not_by_its_rank() {
        let known = |rows: [&str; 3], now: &str, place: usize, clocks: bool| {
            let rows = rows.map(row);
            rows[0].known_by_the_rest(&row(now), &[&rows[1], &rows[2]], &[rows[0].place_in_row(place)], clocks)
        };
        assert!(known(["Lamp 100", "Chair 200", "Table 300"], "Lamp 101", 1, false));
        // a rank, however it is written, and a single letter (C155)
        assert!(!known(["1st 109", "2nd 110", "3rd 111"], "1st 108", 1, false));
        assert!(!known(["No.1 109", "No.2 110", "No.3 111"], "No.1 108", 1, false));
        assert!(!known(["A 109", "B 110", "C 111"], "A 108", 1, false));
        // a number that another row had, and a row that has nothing of its own
        assert!(!known(["Lamp 100", "Chair 200", "Table 300"], "Lamp 200", 1, false));
        assert!(!known(["Lamp 100", "Lamp 200", "Lamp 300"], "Lamp 101", 1, true));
        // next to a clock that was seen to run, a number that stayed is enough
        assert!(known(["Lot 17 9:10", "Lot 18 8:20", "Lot 19 7:30"], "Lot 17 9:09", 2, true));
    }

    #[test]
    fn an_age_is_one_more_and_says_ago() {
        let alone = |words: &str| NodeIdentity { listed: false, ..row(words) };
        let aged = |a: &str, b: &str| alone(a).only_aged(&alone(b));
        assert!(aged("Ticket 112, 1 min ago", "Ticket 112, 2 min ago"));
        assert!(!aged("Ticket 112, 1 min ago", "Ticket 113, 1 min ago"));
        assert!(!aged("Ticket 112, 1 min ago", "Ticket 112, 9 min ago"));
        assert!(!aged("Stay 8 days", "Stay 9 days"));
        assert!(!row("Ticket 112, 1 min ago").only_aged(&row("Ticket 112, 2 min ago")), "in a list it is another row");
    }
}
