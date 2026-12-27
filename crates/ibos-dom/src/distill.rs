use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};

use bumpalo::collections::Vec as BVec;
use ibos_ctx::{Elem, Snapshot};
use ibos_mem::StepArena;

use crate::parse::{AxNode, AxResult, Rect, rects};
use crate::roles::{Class, classify};

#[derive(Debug, thiserror::Error)]
pub enum DistillError {
    #[error("the accessibility tree is not valid: {0}")]
    Ax(serde_json::Error),
    #[error("the layout snapshot is not valid: {0}")]
    Layout(serde_json::Error),
}

/// Rewrites a piece of page text. Given to the distiller so that text is redacted *before* it is clipped to its maximum length:
/// a value cut in the middle is no longer a value that can be recognised.
#[derive(Clone)]
pub struct TextHook(pub std::sync::Arc<dyn Fn(&str) -> String + Send + Sync>);

impl std::fmt::Debug for TextHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TextHook")
    }
}

impl TextHook {
    fn apply<'a>(h: Option<&Self>, s: &'a str) -> std::borrow::Cow<'a, str> {
        match h {
            Some(h) => std::borrow::Cow::Owned((h.0)(s)),
            None => std::borrow::Cow::Borrowed(s),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DistillOptions {
    pub max_elements: usize,
    /// How many items of a repeated structure to show before collapsing the rest.
    pub keep_repeat: usize,
    pub max_name_chars: usize,
    pub max_text_chars: usize,
    pub max_title_chars: usize,
    /// List elements outside the viewport too (instead of counting them).
    pub include_offscreen: bool,
    /// Applied to the address, the title and every piece of text before it is clipped.
    pub redact: Option<TextHook>,
    /// Handles the model has been shown in the current prompt log. Those outside the viewport are listed too, marked `off`, so that
    /// the log can keep the lines it already sent. They pass through the same redaction as every other element, and do not count
    /// against `max_elements`. Empty (the default): the page as it is on screen.
    pub known: std::sync::Arc<std::collections::HashSet<u32>>,
}

impl Default for DistillOptions {
    fn default() -> Self {
        Self {
            max_elements: 400,
            keep_repeat: 6,
            max_name_chars: 100,
            max_text_chars: 240,
            max_title_chars: 120,
            include_offscreen: false,
            redact: None,
            known: std::sync::Arc::default(),
        }
    }
}

/// What the distiller did, for logging and benchmarks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub input_bytes: usize,
    pub ax_nodes: usize,
    pub candidates: usize,
    pub kept: usize,
    /// Items hidden by collapsing repeated structures.
    pub collapsed_items: usize,
    pub below_viewport: usize,
    pub above_viewport: usize,
}

#[derive(Debug, Clone)]
pub struct Distilled {
    pub snapshot: Snapshot,
    pub stats: Stats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Interactive,
    Heading,
    Text,
    Image,
}

#[allow(clippy::struct_excessive_bools)] // independent facts about one candidate
#[derive(Debug)]
struct Cand {
    backend: i64,
    role: String,
    text: String,
    rect: Option<Rect>,
    block: u32,
    /// A link: a hash of where it goes. 0 for anything else, or a link without an address.
    target: u64,
    /// A drop-down the browser draws itself (the `select` action works on it), or an option of one.
    native: bool,
    /// The element has the keyboard focus.
    focused: bool,
    /// A collapse marker that is outside the view, kept because the log knows it.
    hidden: bool,
    /// An option: the backend id of the drop-down or list it belongs to.
    owner: u32,
    /// Plain text that was cut at the limit: it gets a handle, for `more`.
    clipped: bool,
}

impl Cand {
    fn new(backend: i64, role: String, text: String, rect: Option<Rect>, block: u32) -> Self {
        Self {
            backend,
            role,
            text,
            rect,
            block,
            target: 0,
            native: false,
            focused: false,
            hidden: false,
            owner: 0,
            clipped: false,
        }
    }
}

/// FNV-1a: the same address hashes the same in every run.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

enum Frame {
    Visit { node: usize, suppress_text: bool },
    EndBlock,
    Marker { backend: i64, items: usize, visible: bool },
}

/// The address as the model needs to see it: no fragment, no tracking parameters (`utm_*`, `gclid`, `fbclid`, ...), at most 140
/// characters. Real addresses are often hundreds of characters of tracking noise, repeated in every step's prompt.
fn display_url(url: &str) -> String {
    const TRACKING: [&str; 8] = ["gclid", "fbclid", "msclkid", "mc_cid", "mc_eid", "_ga", "ref_src", "igshid"];
    let no_fragment = url.split('#').next().unwrap_or(url);
    let Some((base, query)) = no_fragment.split_once('?') else { return clip(no_fragment, 140) };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| {
            let key = kv.split('=').next().unwrap_or("").to_lowercase();
            !(key.starts_with("utm_") || TRACKING.contains(&key.as_str()))
        })
        .collect();
    if kept.is_empty() { clip(base, 140) } else { clip(&format!("{base}?{}", kept.join("&")), 140) }
}

/// [`clip`] after the redaction hook of `opts`.
fn rclip(s: &str, max: usize, opts: &DistillOptions) -> String {
    clip(&TextHook::apply(opts.redact.as_ref(), s), max)
}

fn clip(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.find('/').map_or("/", |i| &rest[i..])
}

fn unquote(raw: &str) -> &str {
    raw.trim_matches('"')
}

/// What a node contributes, if anything. Shared by the repeat detector and the emitter so they always agree.
fn emit_kind(n: &AxNode<'_>, class: Class) -> Option<Kind> {
    if n.ignored {
        return None;
    }
    match class {
        Class::Interactive(role) => {
            // an icon link has no text but still has somewhere to go; a control without a label is still a control
            let unlabeled_ok = matches!(role, "chk" | "radio" | "switch" | "input" | "select" | "range")
                || (role == "a" && n.prop("url").is_some());
            (!n.name().trim().is_empty() || !n.value().trim().is_empty() || unlabeled_ok).then_some(Kind::Interactive)
        }
        Class::Heading => (!n.name().trim().is_empty()).then_some(Kind::Heading),
        Class::Text => (!n.name().trim().is_empty()).then_some(Kind::Text),
        Class::Image => (!n.name().trim().is_empty()).then_some(Kind::Image),
        _ => None,
    }
}

/// `hasPopup: menu` and not editable: the browser's own drop-down. An ARIA combobox (a text field with a list of its own) is not,
/// and neither is a list box: their options are elements of the page.
fn native_dropdown(n: &AxNode<'_>, class: Class) -> bool {
    matches!(class, Class::Interactive("select"))
        && n.prop("editable").is_none()
        && (n.role() != "combobox" || n.prop_str("hasPopup") == Some("menu"))
}

fn state_flags(n: &AxNode<'_>) -> String {
    let mut f: Vec<&str> = Vec::new();
    match n.prop_str("checked") {
        Some("true") => f.push("checked"),
        Some("mixed") => f.push("mixed"),
        _ => {}
    }
    for (prop, label) in [
        ("expanded", "expanded"),
        ("disabled", "disabled"),
        ("required", "required"),
        ("selected", "selected"),
        ("focused", "focused"),
        ("readonly", "readonly"),
        ("pressed", "pressed"),
    ] {
        if n.flag(prop) {
            f.push(label);
        }
    }
    if f.is_empty() { String::new() } else { format!(" [{}]", f.join(", ")) }
}

fn describe(n: &AxNode<'_>, class: Class, opts: &DistillOptions) -> Option<(String, String)> {
    match class {
        Class::Interactive(role) => {
            let mut label = rclip(n.name(), opts.max_name_chars, opts);
            if label.is_empty()
                && role == "a"
                && let Some(u) = n.prop("url")
            {
                label = rclip(path_of(unquote(u)), 60, opts);
            }
            let mut text = label;
            let value = n.value().trim();
            if !value.is_empty() && matches!(role, "input" | "select" | "range") {
                if !text.is_empty() {
                    text.push(' ');
                }
                if role == "input" && sensitive_field(n.name(), value) {
                    // what the user typed here (a password, a card number) must never reach the model
                    text.push_str("= [hidden]");
                } else {
                    let _ = write!(text, "= \"{}\"", rclip(value, 60, opts));
                }
            }
            text.push_str(&state_flags(n));
            Some((role.to_owned(), text))
        }
        Class::Heading => {
            let level = n.prop("level").and_then(|l| l.parse::<u8>().ok()).unwrap_or(2).clamp(1, 6);
            Some((format!("h{level}"), rclip(n.name(), opts.max_name_chars, opts)))
        }
        Class::Image => Some(("img".to_owned(), rclip(n.name(), opts.max_name_chars, opts))),
        _ => None,
    }
}

fn hash_of(parts: &[u64]) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// Distil the page. `dom_json` is optional: without layout, everything is treated as visible.
pub fn distill(
    url: &str,
    title: &str,
    ax_json: &str,
    dom_json: Option<&str>,
    viewport: (f64, f64),
    opts: &DistillOptions,
    arena: &StepArena,
) -> Result<Distilled, DistillError> {
    let ax: AxResult<'_> = serde_json::from_str(ax_json).map_err(DistillError::Ax)?;
    let nodes = &ax.nodes;
    let rects = match dom_json {
        Some(j) => rects(j).map_err(DistillError::Layout)?,
        None => HashMap::new(),
    };
    let have_layout = !rects.is_empty();
    let mut stats =
        Stats { input_bytes: ax_json.len() + dom_json.map_or(0, str::len), ax_nodes: nodes.len(), ..Stats::default() };

    // adjacency in the step arena: freed in one operation when the step ends
    let index: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, n)| (n.node_id.as_ref(), i)).collect();
    let mut is_child = vec![false; nodes.len()];
    let mut parent = vec![usize::MAX; nodes.len()];
    let kids: Vec<&[usize]> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut v = BVec::new_in(arena.bump());
            for c in &n.child_ids {
                if let Some(&ci) = index.get(c.as_ref()) {
                    is_child[ci] = true;
                    parent[ci] = i;
                    v.push(ci);
                }
            }
            v.into_bump_slice()
        })
        .collect();
    let roots: Vec<usize> = (0..nodes.len()).filter(|i| !is_child[*i]).collect();
    let class: Vec<Class> = nodes.iter().map(|n| classify(n.role())).collect();
    let kind: Vec<Option<Kind>> = nodes.iter().zip(&class).map(|(n, c)| emit_kind(n, *c)).collect();

    // structural signature of every subtree (post-order), so repeated structures can be recognised without comparing text
    let mut order = Vec::with_capacity(nodes.len());
    let mut seen = vec![false; nodes.len()];
    let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        order.push(i);
        stack.extend(kids[i].iter().rev().copied());
    }
    let mut sig = vec![0u64; nodes.len()];
    let mut count = vec![0usize; nodes.len()];
    for &i in order.iter().rev() {
        let own = kind[i].map_or(0, |k| 1 + k as u64);
        let mut parts = vec![own, class_tag(class[i])];
        let mut c = usize::from(kind[i].is_some());
        for &k in kids[i] {
            if count[k] > 0 {
                parts.push(sig[k]);
                c += count[k];
            }
        }
        count[i] = c;
        sig[i] = if c == 0 { 0 } else { hash_of(&parts) };
    }

    // emission, depth-first on an explicit stack (a page can be arbitrarily deep)
    let mut cands: Vec<Cand> = Vec::new();
    let mut run: Option<(i64, String, Option<Rect>, u32)> = None;
    let mut block = 0u32;
    let mut frames: Vec<Frame> = roots.iter().rev().map(|&node| Frame::Visit { node, suppress_text: false }).collect();
    let mut visited = vec![false; nodes.len()];
    let flush = |run: &mut Option<(i64, String, Option<Rect>, u32)>, cands: &mut Vec<Cand>| {
        if let Some((backend, text, rect, block)) = run.take() {
            let text = rclip(&text, opts.max_text_chars, opts);
            if !text.is_empty() {
                // text that was cut gets a handle, so that `more` on it can read the rest
                let cut = text.ends_with("...") && text.chars().count() >= opts.max_text_chars;
                let mut c = Cand::new(backend, "text".into(), text, rect, block);
                c.clipped = cut;
                cands.push(c);
            }
        }
    };
    loop {
        while let Some(frame) = frames.pop() {
            match frame {
                Frame::EndBlock => {
                    flush(&mut run, &mut cands);
                    block += 1;
                }
                Frame::Marker { backend, items, visible } => {
                    flush(&mut run, &mut cands);
                    stats.collapsed_items += items;
                    // out of the view, a marker the log was shown stays (the model may ask `more` for it)
                    let known = !visible && u32::try_from(backend).is_ok_and(|h| opts.known.contains(&h));
                    if visible || known {
                        let mut cand =
                            Cand::new(backend, "+".into(), format!("{items} more similar items omitted"), None, block);
                        cand.hidden = known;
                        cands.push(cand);
                    }
                }
                Frame::Visit { node: i, suppress_text } => {
                    if std::mem::replace(&mut visited[i], true) {
                        continue;
                    }
                    let n = &nodes[i];
                    let rect = n.backend.and_then(|b| rects.get(&b)).copied();
                    let mut child_suppress = suppress_text;
                    if !n.ignored
                        && !suppress_text
                        && n.role() == "Iframe"
                        && let Some(backend) = n.backend
                    {
                        // the accessibility tree of the page holds nothing of an embedded frame: say so, so that a blank place on
                        // the page is not read as an empty one
                        flush(&mut run, &mut cands);
                        cands.push(Cand::new(
                            backend,
                            "text".into(),
                            "(an embedded frame is here; its content is not shown)".into(),
                            rect,
                            block,
                        ));
                    }
                    // A table row whose cells hold only text is one line, `102 | Customer 2 | | paid`: an empty cell keeps its place, so
                    // that a value stays under its column, and the row costs one line instead of one per cell.
                    if !suppress_text
                        && !n.ignored
                        && n.role() == "row"
                        && let Some(cells) = plain_row(i, &kids, nodes, &class, &kind)
                    {
                        flush(&mut run, &mut cands);
                        block += 1;
                        let line = rclip(&cells.join(" | "), opts.max_text_chars, opts);
                        cands.push(Cand::new(n.backend.unwrap_or(-1), "text".into(), line, rect, block));
                        block += 1;
                        // `i` is visited already, so its cells are marked one by one (marking `i` would stop at once)
                        for &cell in kids[i] {
                            mark_visited(cell, &kids, &mut visited);
                        }
                        continue;
                    }
                    match (class[i], kind[i]) {
                        (Class::Drop, _) => continue,
                        (Class::Text, Some(_)) => {
                            if !suppress_text {
                                let piece = n.name().trim();
                                match &mut run {
                                    Some((_, text, _, _)) => {
                                        text.push(' ');
                                        text.push_str(piece);
                                    }
                                    None => run = Some((n.backend.unwrap_or(-1), piece.to_owned(), rect, block)),
                                }
                            }
                            continue;
                        }
                        (c, Some(k)) => {
                            flush(&mut run, &mut cands);
                            if let (Some((role, text)), Some(backend)) = (describe(n, c, opts), n.backend) {
                                let mut cand = Cand::new(backend, role, text, rect, block);
                                cand.focused = matches!(c, Class::Interactive(_)) && n.flag("focused");
                                match c {
                                    Class::Interactive("a") => {
                                        cand.target = n.prop("url").map_or(0, |u| fnv(unquote(u)));
                                    }
                                    Class::Interactive("select") => {
                                        // `hasPopup: menu` and not editable: the browser's own drop-down. An ARIA combobox (a text
                                        // field with a list of its own) is not, and its options are elements of the page.
                                        cand.native = native_dropdown(n, c);
                                    }
                                    Class::Image | Class::Heading => {
                                        // an image or a heading inside a link goes where the link goes
                                        let mut up = parent[i];
                                        for _ in 0..6 {
                                            if up == usize::MAX {
                                                break;
                                            }
                                            if matches!(class[up], Class::Interactive("a")) {
                                                cand.target = nodes[up].prop("url").map_or(0, |u| fnv(unquote(u)));
                                                break;
                                            }
                                            up = parent[up];
                                        }
                                    }
                                    Class::Interactive("option") => {
                                        let mut up = parent[i];
                                        while up != usize::MAX {
                                            let owns = matches!(class[up], Class::Interactive("select"))
                                                || nodes[up].role() == "listbox";
                                            if owns {
                                                cand.owner =
                                                    nodes[up].backend.and_then(|b| u32::try_from(b).ok()).unwrap_or(0);
                                                // only the browser's own drop-down: not an ARIA list box, combobox or multiple select
                                                cand.native = native_dropdown(&nodes[up], class[up]);
                                                break;
                                            }
                                            up = parent[up];
                                        }
                                    }
                                    _ => {}
                                }
                                cands.push(cand);
                            }
                            child_suppress =
                                matches!(k, Kind::Interactive | Kind::Heading | Kind::Image) || suppress_text;
                        }
                        (Class::Label, None) => child_suppress = true,
                        (Class::Block, None) => {
                            flush(&mut run, &mut cands);
                            block += 1;
                            frames.push(Frame::EndBlock);
                        }
                        _ => {}
                    }
                    // children, with repeated sibling structures collapsed after `keep_repeat`
                    let list = kids[i];
                    let mut plan: Vec<Frame> = Vec::with_capacity(list.len());
                    let mut j = 0;
                    while j < list.len() {
                        let k = list[j];
                        let run_len = if count[k] > 0 {
                            list[j..].iter().take_while(|&&o| count[o] > 0 && sig[o] == sig[k]).count()
                        } else {
                            1
                        };
                        if run_len > opts.keep_repeat {
                            for &keep in &list[j..j + opts.keep_repeat] {
                                plan.push(Frame::Visit { node: keep, suppress_text: child_suppress });
                            }
                            let skipped = &list[j + opts.keep_repeat..j + run_len];
                            let anchor = first_backend(skipped[0], &kids, nodes, &kind).unwrap_or(-1);
                            // The marker is shown if any hidden item is on screen, not only the first: scrolled into the middle of
                            // a long list, the first hidden item is far above, and without the marker the page would look empty and
                            // the model could not ask for the rows it is looking at.
                            let positions: Vec<Option<&Rect>> = skipped
                                .iter()
                                .map(|&s| first_backend(s, &kids, nodes, &kind).and_then(|b| rects.get(&b)))
                                .collect();
                            let visible = !have_layout
                                || positions.iter().all(Option::is_none)
                                || positions.iter().flatten().any(|r| in_view(r, viewport));
                            plan.push(Frame::Marker { backend: anchor, items: skipped.len(), visible });
                            for &s in skipped {
                                mark_visited(s, &kids, &mut visited);
                            }
                            j += run_len;
                        } else {
                            plan.push(Frame::Visit { node: k, suppress_text: child_suppress });
                            j += 1;
                        }
                    }
                    frames.extend(plan.into_iter().rev());
                }
            }
        }
        // nodes unreachable from any root (a cycle, or ids that point nowhere) are still part of the page
        match (0..nodes.len()).find(|&i| !visited[i]) {
            Some(i) => frames.push(Frame::Visit { node: i, suppress_text: false }),
            None => break,
        }
    }
    flush(&mut run, &mut cands);
    stats.candidates = cands.len();

    // Text under a click listener that sits far above it (a delegated listener on `<main>` that reads `event.target.closest(...)`)
    // has no handle of its own, so the model could not act on it. Give the first plain line of each block that has no handle at
    // all one, as the page does respond to a click there. Blocks that already have a link or a control do not change.
    {
        let passive = |c: &Cand| {
            (c.role == "text" || c.role == "img" || (c.role.len() == 2 && c.role.starts_with('h')))
                && !c.rect.is_some_and(|r| r.click)
        };
        let with_handle: std::collections::HashSet<u32> =
            cands.iter().filter(|c| !passive(c)).map(|c| c.block).collect();
        let mut given: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for c in &mut cands {
            if c.role == "text"
                && !with_handle.contains(&c.block)
                && c.rect.is_some_and(|r| r.distant && !r.click)
                && given.insert(c.block)
                && let Some(r) = c.rect.as_mut()
            {
                r.click = true;
            }
        }
    }

    // visibility, then the element cap (which counts what is on screen: what the log remembers comes on top)
    let mut kept: Vec<(&Cand, bool)> = Vec::new();
    let mut on_screen = 0;
    for c in &cands {
        let rect = c.rect.filter(|_| !opts.include_offscreen);
        let outside = c.hidden || rect.is_some_and(|r| !in_view(&r, viewport) && (r.w > 0.0 || r.h > 0.0));
        if outside && u32::try_from(c.backend).is_ok_and(|h| opts.known.contains(&h)) {
            kept.push((c, true));
        }
        match rect {
            _ if c.hidden => {}
            Some(r) if r.y + r.h <= 0.0 => stats.above_viewport += 1,
            Some(r) if r.y >= viewport.1 => stats.below_viewport += 1,
            Some(r) if r.x + r.w <= 0.0 || r.x >= viewport.0 || (r.w <= 0.0 && r.h <= 0.0) => {}
            _ => {
                on_screen += 1;
                if on_screen <= opts.max_elements {
                    kept.push((c, false));
                } else {
                    stats.below_viewport += 1;
                }
            }
        }
    }
    let mut snapshot = Snapshot {
        url: display_url(&TextHook::apply(opts.redact.as_ref(), url)),
        title: rclip(title, opts.max_title_chars, opts),
        more_below: 0,
        ..Snapshot::default()
    };
    for (c, off) in kept {
        if let Ok(h) = u32::try_from(c.backend)
            && !snapshot.elems.contains_key(&h)
        {
            snapshot.elems.insert(
                h,
                Elem {
                    role: c.role.clone(),
                    text: c.text.clone(),
                    block: c.block,
                    click: c.rect.is_some_and(|r| r.click) || c.clipped,
                    target: c.target,
                    native: c.native,
                    owner: c.owner,
                    focused: c.focused,
                    off,
                },
            );
        }
    }
    stats.kept = snapshot.elems.len();
    snapshot.more_below = u32::try_from(stats.below_viewport).unwrap_or(u32::MAX);
    Ok(Distilled { snapshot, stats })
}

fn class_tag(c: Class) -> u64 {
    match c {
        Class::Interactive(r) => 10 + r.len() as u64 * 7 + u64::from(r.as_bytes()[0]),
        Class::Heading => 2,
        Class::Text => 3,
        Class::Image => 4,
        Class::Block => 5,
        Class::Transparent => 6,
        Class::Label => 8,
        Class::Drop => 7,
    }
}

fn in_view(r: &Rect, vp: (f64, f64)) -> bool {
    !(r.y + r.h <= 0.0 || r.y >= vp.1 || r.x + r.w <= 0.0 || r.x >= vp.0)
}

/// Backend id of the first element a subtree would emit.
fn first_backend(root: usize, kids: &[&[usize]], nodes: &[AxNode<'_>], kind: &[Option<Kind>]) -> Option<i64> {
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        if kind[i].is_some()
            && let Some(b) = nodes[i].backend
        {
            return Some(b);
        }
        stack.extend(kids[i].iter().rev());
    }
    None
}

/// The cells of a table row that holds nothing but text (two cells or more, at least one not empty), as the text of each cell;
/// `None` for a row with a link, a control, a heading or an image in it.
fn plain_row(
    row: usize,
    kids: &[&[usize]],
    nodes: &[AxNode<'_>],
    class: &[Class],
    kind: &[Option<Kind>],
) -> Option<Vec<String>> {
    let mut cells = Vec::new();
    for &cell in kids[row] {
        if !matches!(nodes[cell].role(), "cell" | "gridcell" | "columnheader" | "rowheader") {
            return None;
        }
        let mut text = String::new();
        let mut stack = vec![cell];
        while let Some(d) = stack.pop() {
            match kind[d] {
                Some(Kind::Text) => {
                    text.push(' ');
                    text.push_str(nodes[d].name().trim());
                }
                Some(_) => return None,
                None if matches!(class[d], Class::Drop) => continue,
                None => {}
            }
            stack.extend(kids[d].iter().rev());
        }
        cells.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    (cells.len() >= 2 && cells.iter().any(|c| !c.is_empty())).then_some(cells)
}

fn mark_visited(root: usize, kids: &[&[usize]], visited: &mut [bool]) {
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        if !std::mem::replace(&mut visited[i], true) {
            stack.extend(kids[i].iter());
        }
    }
}

/// Words in a field's label that mark its content as secret.
const SECRET_LABELS: &[&str] = &[
    "password",
    "passcode",
    "passwd",
    "card number",
    "credit card",
    "debit card",
    "cvv",
    "cvc",
    "security code",
    "ssn",
    "social security",
    "iban",
    "account number",
    "routing number",
    "pin code",
    "secret",
    "token",
    "api key",
];

/// True if an input's value should be hidden from the model: its label names a secret, the value is only bullets, or the value
/// is a payment card number (Luhn-valid, 13 to 19 digits).
fn sensitive_field(label: &str, value: &str) -> bool {
    let label = label.to_lowercase();
    if SECRET_LABELS.iter().any(|w| label.contains(w))
        || label.split(|c: char| !c.is_alphanumeric()).any(|w| w == "pin")
    {
        return true;
    }
    if !value.is_empty() && value.chars().all(|c| matches!(c, '\u{2022}' | '*' | '\u{25cf}')) {
        return true;
    }
    let digits: Vec<u32> = value
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .map(|c| c.to_digit(10))
        .collect::<Option<_>>()
        .unwrap_or_default();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, d)| {
            if i % 2 == 1 {
                let x = d * 2;
                if x > 9 { x - 9 } else { x }
            } else {
                *d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// `(role, full name)` of the accessibility nodes with the given backend ids, as the browser reported them in `ax_json` (the
/// names are not shortened). Used to check, before a queued action, that its target is still what the model chose.
pub fn node_identities(ax_json: &str, wanted: &[i64]) -> HashMap<i64, (String, String)> {
    let Ok(ax) = serde_json::from_str::<AxResult<'_>>(ax_json) else { return HashMap::new() };
    ax.nodes
        .iter()
        .filter_map(|n| {
            let b = n.backend?;
            (wanted.contains(&b) && !n.ignored).then(|| (b, (n.role().to_owned(), n.name().to_owned())))
        })
        .collect()
}
