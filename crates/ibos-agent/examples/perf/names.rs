//! What a scripted reply acts on, by role and name (C123): two runs did the same work only if their replies clicked, typed into or
//! selected the same things, not only the same verbs. Handles are browser node ids and differ between two runs, so the target is
//! read from the line of the prompt that the model chose it from.

/// Whether `w` is a role of the compact view: `11 btn Archive` has the handle 11, the plain text `11 Dec` has none.
pub(crate) fn is_role(w: &str) -> bool {
    const ROLES: [&str; 15] = [
        "btn", "a", "input", "select", "chk", "radio", "switch", "range", "tab", "menuitem", "option", "treeitem",
        "text", "img", "+",
    ];
    ROLES.contains(&w) || (w.len() == 2 && w.starts_with('h') && w.as_bytes()[1].is_ascii_digit())
}

/// The handle and `role text` of a line: `[12]<btn> Buy` (default view) or `12 btn Buy` (compact view); no handle for plain text.
fn parts(l: &str) -> (Option<u32>, String) {
    if let Some((n, rest)) = l.strip_prefix('[').and_then(|r| r.split_once("]<"))
        && let (Ok(n), Some((role, text))) = (n.parse(), rest.split_once('>'))
    {
        return (Some(n), format!("{role}{text}"));
    }
    match l.split_once(' ') {
        Some((n, rest)) if n.parse::<u32>().is_ok() && is_role(rest.split(' ').next().unwrap_or("")) => {
            (n.parse().ok(), rest.to_owned())
        }
        _ => (None, l.to_owned()),
    }
}

/// `role text` of the last line of `page` with handle `h`, how many lines with that role and text there are up to it, and the two
/// lines before it: a list of products has the same `Add to cart` in every row, and only its place and the lines before it say which
/// one it is (C135). Handles are left out. Not the line after it: the first line of the next row may be one of several equal lines
/// (`Bestseller`), which the log does not name as in view.
pub(crate) fn line_of(page: &[String], h: u32) -> Option<String> {
    let lines: Vec<(Option<u32>, String)> = page.iter().map(|l| parts(l)).collect();
    let at = lines.iter().rposition(|(n, _)| *n == Some(h))?;
    let nth = lines[..=at].iter().filter(|(n, text)| n.is_some() && *text == lines[at].1).count();
    let before: Vec<&str> = lines[at.saturating_sub(2)..at].iter().map(|(_, text)| text.as_str()).collect();
    Some(format!("{} (no. {nth}, after: {})", lines[at].1, before.join(" / ")))
}

/// `click btn Buy (no. 1, after: ...)` for every action of `reply` that names a handle, in order; the line the handle stands for on the current
/// `page` (its lines as the model reads them, see `script::current_lines`), or `?` if it has none.
pub(crate) fn target_lines(page: &[String], reply: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(reply) else { return Vec::new() };
    let list = match v {
        serde_json::Value::Array(a) => a,
        other => vec![other],
    };
    list.iter()
        .filter_map(|a| {
            let h = u32::try_from(a.get("h")?.as_u64()?).ok()?;
            let verb = a.get("a")?.as_str()?;
            Some(format!("{verb} {}", line_of(page, h).unwrap_or_else(|| "?".into())))
        })
        .collect()
}
