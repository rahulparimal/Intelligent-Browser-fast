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
    dialogs: Arc<std::sync::Mutex<Vec<String>>>,
    /// Ids of the document, script, XHR and fetch requests that have started and not finished.
    open_requests: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").field("target", &self.target).finish_non_exhaustive()
    }
}

/// Runs in every document: remembers when anything in it last changed.
const QUIET_SCRIPT: &str = "(() => { if (window.__ibosQuiet) return; const q = { last: performance.now() }; window.__ibosQuiet = q; new MutationObserver(() => { q.last = performance.now(); }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true }); })()";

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
                let message: String = p["message"].as_str().unwrap_or("").chars().take(200).collect();
                log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(format!("{kind}: {message}"));
                let _ = conn.call("Page.handleJavaScriptDialog", json!({"accept": accept}), Some(&session)).await;
            }
        });
    }

    /// Keep the set of requests that are still open. Only status is kept: ids, never addresses or contents.
    fn watch_requests(&self) {
        let mut events = self.conn.subscribe();
        let (session, open) = (self.session.clone(), Arc::clone(&self.open_requests));
        tokio::spawn(async move {
            loop {
                let ev = match events.recv().await {
                    Ok(ev) => ev,
                    // events were missed: forget what is open rather than wait for requests that may have ended
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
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
                            open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_owned());
                        }
                    }
                    "Network.loadingFinished" | "Network.loadingFailed" => {
                        let Ok(p) = serde_json::from_str::<Value>(&ev.params) else { continue };
                        if let Some(id) = p["requestId"].as_str() {
                            open.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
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

    /// Wait until the page is quiet: loaded, no change to the DOM for `quiet`, and no document, script or fetch request open.
    /// Gives up after `cap` (a page that never stops changing). A navigation during the wait starts it over on the new page, because
    /// the new document is not loaded yet. Returns the time waited and whether the page was quiet (`false`: the cap was reached).
    /// It only reads status; the page's requests stay filtered as before.
    pub async fn wait_quiet(&self, quiet: Duration, cap: Duration) -> (Duration, bool) {
        let start = std::time::Instant::now();
        // the action just ended: count it as the latest change
        let _ = self.evaluate("window.__ibosQuiet && (window.__ibosQuiet.last = performance.now())").await;
        let quiet_ms = quiet.as_secs_f64() * 1000.0;
        loop {
            let status = self
                .evaluate("(() => { const q = window.__ibosQuiet; return [document.readyState, q ? performance.now() - q.last : 1e9]; })()")
                .await;
            let ok = status.as_ref().is_ok_and(|v| {
                v[0] == "complete" && v[1].as_f64().is_some_and(|since| since >= quiet_ms) && self.open_requests() == 0
            });
            if ok {
                return (start.elapsed(), true);
            }
            if start.elapsed() >= cap {
                return (start.elapsed(), false);
            }
            tokio::time::sleep(Duration::from_millis(8).min(cap.saturating_sub(start.elapsed()))).await;
        }
    }

    /// Dialogs that appeared since the last call, as `kind: message`.
    pub fn take_dialogs(&self) -> Vec<String> {
        std::mem::take(&mut *self.dialogs.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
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

    async fn center_of(&self, backend_id: i64) -> Result<(f64, f64), CdpError> {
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
        Ok(((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0))
    }

    /// Click the centre of the element, like a user.
    pub async fn click(&self, backend_id: i64) -> Result<(), CdpError> {
        let (x, y) = self.center_of(backend_id).await?;
        for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            self.call("Input.dispatchMouseEvent", json!({"type": kind, "x": x, "y": y, "button": if kind == "mouseMoved" { "none" } else { "left" }, "buttons": buttons, "clickCount": 1})).await?;
        }
        Ok(())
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
