//! Borrowing parsers for the two CDP payloads. Strings are `Cow<'a, str>`: borrowed from the response unless they contain
//! JSON escapes.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::value::RawValue;

#[derive(Deserialize)]
pub(crate) struct AxResult<'a> {
    #[serde(borrow, deserialize_with = "nodes_without_text_boxes")]
    pub nodes: Vec<AxNode<'a>>,
}

/// The accessibility nodes, except `InlineTextBox`: one per line of every text run, never shown (the text is the `StaticText`
/// above it), and often half of all nodes. They are dropped while reading, so they are never stored.
fn nodes_without_text_boxes<'de: 'a, 'a, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<AxNode<'a>>, D::Error> {
    struct Keep;
    impl<'de> serde::de::Visitor<'de> for Keep {
        type Value = Vec<AxNode<'de>>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of accessibility nodes")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 16));
            while let Some(node) = seq.next_element::<AxNode<'de>>()? {
                if node.role() != "InlineTextBox" {
                    out.push(node);
                }
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Keep)
}

/// An accessibility string such as a name, role or value. Chrome sends the value of a number, date or range input, a progress bar
/// or a meter as a JSON *number*, and some values as booleans, so any scalar is accepted and kept as its text. One odd node must
/// not make the whole page unreadable.
pub(crate) struct AxStr<'a> {
    pub value: Option<Cow<'a, str>>,
}

impl<'de: 'a, 'a> Deserialize<'de> for AxStr<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire<'a> {
            #[serde(borrow, default)]
            value: Option<&'a RawValue>,
        }
        #[derive(Deserialize)]
        struct Text<'a>(#[serde(borrow)] Cow<'a, str>);
        let wire = Wire::deserialize(d)?;
        let value = wire.value.and_then(|raw| {
            let text = raw.get().trim();
            if text.starts_with('"') {
                serde_json::from_str::<Text<'a>>(raw.get()).ok().map(|t| t.0)
            } else if text == "null" || text.starts_with('{') || text.starts_with('[') {
                None
            } else {
                Some(Cow::Borrowed(raw.get()))
            }
        });
        Ok(Self { value })
    }
}

#[derive(Deserialize)]
pub(crate) struct AxProp<'a> {
    pub name: &'a str,
    #[serde(borrow)]
    pub value: AxPropValue<'a>,
}

#[derive(Deserialize)]
pub(crate) struct AxPropValue<'a> {
    #[serde(borrow, default)]
    pub value: Option<&'a RawValue>,
}

#[derive(Deserialize)]
pub(crate) struct AxNode<'a> {
    #[serde(rename = "nodeId", borrow)]
    pub node_id: Cow<'a, str>,
    #[serde(default)]
    pub ignored: bool,
    #[serde(borrow, default)]
    pub role: Option<AxStr<'a>>,
    #[serde(borrow, default)]
    pub name: Option<AxStr<'a>>,
    #[serde(borrow, default)]
    pub value: Option<AxStr<'a>>,
    #[serde(borrow, default)]
    pub properties: Vec<AxProp<'a>>,
    #[serde(rename = "childIds", borrow, default)]
    pub child_ids: Vec<Cow<'a, str>>,
    #[serde(rename = "backendDOMNodeId", default)]
    pub backend: Option<i64>,
}

impl AxNode<'_> {
    pub(crate) fn role(&self) -> &str {
        self.role.as_ref().and_then(|r| r.value.as_deref()).unwrap_or("")
    }

    pub(crate) fn name(&self) -> &str {
        self.name.as_ref().and_then(|r| r.value.as_deref()).unwrap_or("")
    }

    pub(crate) fn value(&self) -> &str {
        self.value.as_ref().and_then(|r| r.value.as_deref()).unwrap_or("")
    }

    /// Raw JSON of a property value (`true`, `"text"`, `3`), if present.
    pub(crate) fn prop(&self, name: &str) -> Option<&str> {
        self.properties.iter().find(|p| p.name == name).and_then(|p| p.value.value).map(RawValue::get)
    }

    /// A property value without JSON quotes: Chrome sends tri-state values (`checked`, `pressed`) as the string `"true"` but
    /// plain booleans (`disabled`, `required`) as `true`.
    pub(crate) fn prop_str(&self, name: &str) -> Option<&str> {
        self.prop(name).map(|v| v.trim_matches('"'))
    }

    pub(crate) fn flag(&self, name: &str) -> bool {
        self.prop_str(name) == Some("true")
    }
}

#[derive(Deserialize)]
pub(crate) struct DomResult {
    /// For every string of the snapshot: is it `pointer`? (Only that is ever asked, so the strings themselves are not kept.)
    #[serde(default, deserialize_with = "pointer_strings")]
    pub strings: Vec<bool>,
    #[serde(default)]
    pub documents: Vec<DomDoc>,
}

/// Keep one flag per string instead of the strings (the table is large on big pages).
fn pointer_strings<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<bool>, D::Error> {
    struct Flags;
    impl<'de> serde::de::Visitor<'de> for Flags {
        type Value = Vec<bool>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of strings")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
            while let Some(text) = seq.next_element::<Cow<'de, str>>()? {
                out.push(text == "pointer");
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Flags)
}

#[derive(Deserialize)]
pub(crate) struct DomDoc {
    #[serde(default)]
    pub nodes: DomNodes,
    #[serde(default)]
    pub layout: DomLayout,
    #[serde(rename = "scrollOffsetX", default)]
    pub scroll_x: f64,
    #[serde(rename = "scrollOffsetY", default)]
    pub scroll_y: f64,
}

#[derive(Deserialize, Default)]
pub(crate) struct DomNodes {
    #[serde(rename = "backendNodeId", default)]
    pub backend_node_id: Vec<i64>,
    #[serde(rename = "parentIndex", default)]
    pub parent_index: Vec<i64>,
    #[serde(rename = "isClickable", default)]
    pub is_clickable: Option<RareBool>,
}

#[derive(Deserialize, Default)]
pub(crate) struct RareBool {
    #[serde(default)]
    pub index: Vec<usize>,
}

#[derive(Deserialize, Default)]
pub(crate) struct DomLayout {
    #[serde(rename = "nodeIndex", default)]
    pub node_index: Vec<usize>,
    #[serde(default)]
    pub bounds: Vec<[f64; 4]>,
    /// One entry per layout node: the index into `strings` of the first requested computed style (`cursor`), or -1.
    #[serde(default, deserialize_with = "first_styles")]
    pub styles: Vec<i64>,
}

/// From each layout node's list of style indexes keep the first one (the cursor): a list per node would be an allocation per node.
fn first_styles<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<i64>, D::Error> {
    struct First;
    impl<'de> serde::de::Visitor<'de> for First {
        type Value = Vec<i64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of style lists")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            struct One(i64);
            impl<'de> Deserialize<'de> for One {
                fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    struct V;
                    impl<'de> serde::de::Visitor<'de> for V {
                        type Value = One;

                        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                            f.write_str("a list of numbers")
                        }

                        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<One, A::Error> {
                            let first = seq.next_element::<i64>()?.unwrap_or(-1);
                            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                            Ok(One(first))
                        }
                    }
                    d.deserialize_seq(V)
                }
            }
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
            while let Some(One(i)) = seq.next_element::<One>()? {
                out.push(i);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(First)
}

/// Rectangle in viewport coordinates (CSS pixels), top-left origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// The page responds to a click here: a click listener on the node or its parent element, or a pointer cursor.
    pub click: bool,
    /// An ancestor other than `html` and `body` has a click listener, however far up (a delegated listener on `<main>`).
    pub distant: bool,
}

/// `backend node id -> rectangle relative to the viewport`. The first rectangle seen for a node wins.
pub(crate) fn rects(dom_json: &str) -> Result<HashMap<i64, Rect>, serde_json::Error> {
    let dom: DomResult = serde_json::from_str(dom_json)?;
    let mut out = HashMap::new();
    for doc in &dom.documents {
        // nodes the page responds to a click on: a click listener, or a pointer cursor
        let mut reacts: std::collections::HashSet<usize> =
            doc.nodes.is_clickable.iter().flat_map(|r| r.index.iter().copied()).collect();
        for (layout_i, &node_i) in doc.layout.node_index.iter().enumerate() {
            let pointer = doc
                .layout
                .styles
                .get(layout_i)
                .and_then(|&i| usize::try_from(i).ok())
                .and_then(|i| dom.strings.get(i))
                .is_some_and(|&p| p);
            if pointer {
                reacts.insert(node_i);
            }
        }
        // the node itself, its parent or its grandparent: a listener sits on the element around the text
        let react_near = |mut i: usize| {
            for _ in 0..3 {
                if reacts.contains(&i) {
                    return true;
                }
                match doc.nodes.parent_index.get(i).and_then(|&p| usize::try_from(p).ok()) {
                    Some(p) => i = p,
                    None => return false,
                }
            }
            false
        };
        // below a node with a click listener, other than the top of the page (the document, `html`, `body`: a listener there sees
        // every click)? One bit per node; parents come before their children in a snapshot, so one pass in order is enough.
        let mut sorted_copy;
        let listeners: &[usize] = match &doc.nodes.is_clickable {
            Some(r) if r.index.is_sorted() => &r.index,
            Some(r) => {
                sorted_copy = r.index.clone();
                sorted_copy.sort_unstable();
                &sorted_copy
            }
            None => &[],
        };
        let parent_of =
            |i: usize| doc.nodes.parent_index.get(i).and_then(|&p| usize::try_from(p).ok()).filter(|&p| p < i);
        // depth 0 is the document, 1 `html`, 2 `body`
        let top_of_page = |i: usize| {
            let mut d = 0;
            let mut n = i;
            while let Some(p) = parent_of(n) {
                n = p;
                d += 1;
                if d > 2 {
                    return false;
                }
            }
            true
        };
        let mut under = vec![0u64; doc.nodes.parent_index.len().div_ceil(64)];
        for i in 0..doc.nodes.parent_index.len() {
            if let Some(p) = parent_of(i)
                && ((under[p / 64] >> (p % 64)) & 1 != 0 || (listeners.binary_search(&p).is_ok() && !top_of_page(p)))
            {
                under[i / 64] |= 1 << (i % 64);
            }
        }
        for (layout_i, &node_i) in doc.layout.node_index.iter().enumerate() {
            let (Some(&backend), Some(b)) = (doc.nodes.backend_node_id.get(node_i), doc.layout.bounds.get(layout_i))
            else {
                continue;
            };
            let click = react_near(node_i);
            out.entry(backend).or_insert(Rect {
                x: b[0] - doc.scroll_x,
                y: b[1] - doc.scroll_y,
                w: b[2],
                h: b[3],
                click,
                distant: under.get(node_i / 64).is_some_and(|&u| (u >> (node_i % 64)) & 1 != 0),
            });
        }
    }
    Ok(out)
}
