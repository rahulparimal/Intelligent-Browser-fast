//! Borrowing parsers for the two CDP payloads. Strings are `Cow<'a, str>`: borrowed from the response unless they contain
//! JSON escapes.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::value::RawValue;

#[derive(Deserialize)]
pub(crate) struct AxResult<'a> {
    #[serde(borrow)]
    pub nodes: Vec<AxNode<'a>>,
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
pub(crate) struct DomResult<'a> {
    #[serde(borrow, default)]
    pub strings: Vec<Cow<'a, str>>,
    #[serde(default)]
    pub documents: Vec<DomDoc>,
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
    /// One entry per layout node: indexes into `strings`, in the order of the requested computed styles (`cursor`).
    #[serde(default)]
    pub styles: Vec<Vec<i64>>,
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
}

/// `backend node id -> rectangle relative to the viewport`. The first rectangle seen for a node wins.
pub(crate) fn rects(dom_json: &str) -> Result<HashMap<i64, Rect>, serde_json::Error> {
    let dom: DomResult<'_> = serde_json::from_str(dom_json)?;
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
                .and_then(|st| st.first())
                .and_then(|&i| usize::try_from(i).ok())
                .and_then(|i| dom.strings.get(i))
                .is_some_and(|c| c == "pointer");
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
            });
        }
    }
    Ok(out)
}
