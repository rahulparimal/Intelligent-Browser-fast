//! What a scripted reply acts on, by role and name (C123): two runs did the same work only if their replies clicked, typed into or
//! selected the same things, not only the same verbs. Handles are browser node ids and differ between two runs, so the target is
//! read from the line of the prompt that the model chose it from.

/// `role text` of the last line of `tail` with handle `h`: `[12]<btn> Buy` (default view) or `12 btn Buy` (compact view).
pub(crate) fn line_of(tail: &str, h: u32) -> Option<String> {
    tail.lines().rev().find_map(|l| {
        if let Some(rest) = l.strip_prefix('[') {
            let (n, rest) = rest.split_once("]<")?;
            let (role, text) = rest.split_once('>')?;
            return (n.parse() == Ok(h)).then(|| format!("{role}{text}"));
        }
        let (n, rest) = l.split_once(' ')?;
        (n.parse() == Ok(h)).then(|| rest.to_owned())
    })
}

/// `click btn Buy` for every action of `reply` that names a handle, in order; the line the handle stood for in `tail`, or `?` if the
/// prompt has none.
pub(crate) fn target_lines(tail: &str, reply: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(reply) else { return Vec::new() };
    let list = match v {
        serde_json::Value::Array(a) => a,
        other => vec![other],
    };
    list.iter()
        .filter_map(|a| {
            let h = u32::try_from(a.get("h")?.as_u64()?).ok()?;
            let verb = a.get("a")?.as_str()?;
            Some(format!("{verb} {}", line_of(tail, h).unwrap_or_else(|| "?".into())))
        })
        .collect()
}
