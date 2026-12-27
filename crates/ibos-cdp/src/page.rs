//! A tab: navigation, observation, and actions addressed by backend node id.

use std::sync::Arc;
use std::time::Duration;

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

/// What an element is, as far as can be told from outside: see [`Page::identity_of`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    pub role: String,
    pub name: String,
    pub disabled: bool,
    /// Where it sits: its ancestors with their positions, and the text of the row or block around it.
    pub context: String,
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
}

#[derive(Clone)]
pub struct Page {
    conn: Arc<Conn>,
    session: String,
    target: String,
    nav_timeout: Duration,
    /// What JavaScript dialogs (alert, confirm, prompt) said since the last [`take_dialogs`](Page::take_dialogs).
    dialogs: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// The document, script, XHR and fetch requests that have started and not finished: request id -> frame id.
    open_requests: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Requests that were already open when the current action began (a long poll, a hanging fetch): the page is not waiting
    /// for them on account of the action, so [`wait_quiet`](Page::wait_quiet) does not either.
    baseline: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").field("target", &self.target).finish_non_exhaustive()
    }
}

/// Runs in every document: remembers when anything in it last changed.
const QUIET_SCRIPT: &str = "(() => { if (window.__ibosQuiet) return; const q = { last: performance.now() }; window.__ibosQuiet = q; new MutationObserver(() => { q.last = performance.now(); }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true }); })()";

/// The most characters of a dialog's message that are kept.
const MAX_DIALOG: usize = 8000;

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
            dialogs: Arc::default(),
            open_requests: Arc::default(),
            baseline: Arc::default(),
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
        let (session, open) = (self.session.clone(), Arc::clone(&self.open_requests));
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
                            lock().insert(id.to_owned(), p["frameId"].as_str().unwrap_or_default().to_owned());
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
                        } else if let Some(f) = frame["id"].as_str() {
                            lock().retain(|_, fid| fid != f);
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

    /// Call before an action: requests that are open now are not waited for after it (a page that long-polls would otherwise
    /// cost the whole cap after every action). Requests the action itself starts are.
    pub fn begin_action(&self) {
        let now: std::collections::HashSet<String> =
            self.open_requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keys().cloned().collect();
        *self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;
    }

    /// Open requests that count for the wait: not those that were already open when the action began.
    fn awaited_requests(&self) -> usize {
        let open = self.open_requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        open.keys().filter(|id| !base.contains(*id)).count()
    }

    /// Wait until the page is quiet: loaded, no change to the DOM for `quiet`, and no document, script or fetch request open.
    /// Gives up after `cap` (a page that never stops changing). A navigation during the wait starts it over on the new page, because
    /// the new document is not loaded yet. Returns the time waited and whether the page was quiet (`false`: the cap was reached).
    /// It only reads status; the page's requests stay filtered as before.
    pub async fn wait_quiet(&self, quiet: Duration, cap: Duration) -> (Duration, bool) {
        let start = std::time::Instant::now();
        let left = || cap.saturating_sub(start.elapsed());
        // every call to the page has the time that is left, and no more: a page stuck in a loop must not hold the wait past its cap
        let ask = |js: &'static str| async move { tokio::time::timeout(left(), self.evaluate(js)).await };
        // the action just ended: count it as the latest change
        let _ = ask("window.__ibosQuiet && (window.__ibosQuiet.last = performance.now())").await;
        let quiet_ms = quiet.as_secs_f64() * 1000.0;
        loop {
            let status = ask("(() => { const q = window.__ibosQuiet; return [document.readyState, q ? performance.now() - q.last : 1e9]; })()").await;
            let ok = matches!(&status, Ok(Ok(v)) if v[0] == "complete"
                && v[1].as_f64().is_some_and(|since| since >= quiet_ms)
                && self.awaited_requests() == 0);
            if ok {
                return (start.elapsed(), true);
            }
            if start.elapsed() >= cap {
                return (start.elapsed(), false);
            }
            tokio::time::sleep(Duration::from_millis(8).min(left())).await;
        }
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
        Ok(RawObservation { url, title, ax, dom, viewport })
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
    /// tree reports them, whether it is disabled, and where it sits (its ancestors and the text of the row, list item or block it is in).
    /// `None` if it is gone or hidden from the tree.
    pub async fn identity_of(&self, backend_id: i64) -> Result<Option<NodeIdentity>, CdpError> {
        const WHERE: &str = r"function() {
            const el = this.nodeType === 3 ? this.parentElement : this;
            const row = el.closest('tr,li,[role=row],[role=listitem],[role=option],article,fieldset,details,[role=group]');
            const c = row || el.parentElement;
            const path = [];
            for (let n = el, i = 0; n && n.parentElement && i < 5; n = n.parentElement, i++) {
                path.push(n.tagName.toLowerCase() + ':' + Array.prototype.indexOf.call(n.parentElement.children, n));
            }
            const volatile = !c || c === document.body || c === document.documentElement;
            const text = volatile ? '' : (c.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 160);
            return path.join('<') + '|' + text;
        }";
        let Some((role, name, disabled)) = self.partial_ax(backend_id).await? else { return Ok(None) };
        let context = self.call_on(backend_id, WHERE, json!([])).await.unwrap_or_default();
        Ok(Some(NodeIdentity { role, name, disabled, context }))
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

    /// Click the element, like a user: at its centre, or, if something else is on top of the centre, at another point of it. If every
    /// point belongs to another element (an overlay, a dialog, a banner), nothing is clicked and the error says what covers it: a
    /// click that lands on another element does something the caller did not choose.
    pub async fn click(&self, backend_id: i64) -> Result<(), CdpError> {
        const HIT: &str = r#"function(x, y) {
            const el = this.nodeType === 3 ? this.parentElement : this; // a run of text is judged by its element
            let hit = document.elementFromPoint(x, y);
            while (hit && hit.shadowRoot) {
                const inner = hit.shadowRoot.elementFromPoint(x, y);
                if (!inner || inner === hit) break;
                hit = inner;
            }
            if (!hit) return 'nothing is at that point of the page';
            if (hit === el || el.contains(hit)) return 'ok';
            if (hit.control === el || (el.labels && Array.from(el.labels).includes(hit))) return 'ok';
            // the element sits inside what was hit, through any number of shadow roots: fine for a link, a button or a label around it
            for (let n = el; n; n = n.parentNode || (n.getRootNode && n.getRootNode().host)) {
                if (n === hit) {
                    if (hit.matches('label,a,button,summary,[role=button],[role=link],[role=checkbox],[role=menuitem],[role=tab]') || hit.shadowRoot) return 'ok';
                    break;
                }
            }
            const name = (hit.getAttribute('aria-label') || hit.innerText || hit.value || '').trim().replace(/\s+/g, ' ').slice(0, 40);
            return hit.tagName.toLowerCase() + (name ? ' "' + name + '"' : '');
        }"#;
        let mut covered = String::new();
        for (x, y) in self.click_points(backend_id).await? {
            let verdict = self.call_on(backend_id, HIT, json!([{"value": x}, {"value": y}])).await?;
            if verdict != "ok" {
                covered = verdict;
                continue;
            }
            for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
                self.call("Input.dispatchMouseEvent", json!({"type": kind, "x": x, "y": y, "button": if kind == "mouseMoved" { "none" } else { "left" }, "buttons": buttons, "clickCount": 1})).await?;
            }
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
                return 'ok';
            }
            el.focus();
            if (document.activeElement !== el && !el.contains(document.activeElement)) return 'Could not focus this field.';
            if (clear) { const r = document.createRange(); r.selectNodeContents(el); const s = getSelection(); s.removeAllRanges(); s.addRange(r); }
            document.execCommand('insertText', false, text);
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
