//! The action vocabulary: one small JSON object per step.

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "a", rename_all = "lowercase")]
pub enum Action {
    Go {
        url: String,
    },
    Click {
        h: u32,
    },
    Type {
        h: u32,
        t: String,
        #[serde(default = "yes")]
        clear: bool,
    },
    /// Choose an option of a drop-down (`<select>`) by its visible text.
    Select {
        h: u32,
        t: String,
    },
    Scroll {
        d: Dir,
    },
    More {
        h: u32,
        /// List only hidden items whose text contains this (case-insensitive).
        #[serde(default)]
        q: Option<String>,
        /// Skip this many hidden items first (for paging).
        #[serde(default)]
        skip: usize,
        /// How many to list (default 25, at most 200).
        #[serde(default)]
        n: Option<usize>,
        /// With `q`: also list this many elements after each match (default 3), so a matching table row or product card
        /// comes with its other cells.
        #[serde(default)]
        ctx: Option<usize>,
    },
    Back,
    Done {
        #[serde(default)]
        t: String,
        #[serde(default = "yes")]
        ok: bool,
    },
}

fn yes() -> bool {
    true
}

impl Action {
    /// A short description for the history. Typed text is never stored, only its length: it may be a password.
    pub fn describe(&self) -> String {
        match self {
            Self::Go { url } => format!("go {url}"),
            Self::Click { h } => format!("click {h}"),
            Self::Type { h, t, .. } => format!("type {h} [{} chars]", t.chars().count()),
            Self::Select { h, .. } => format!("select {h}"),
            Self::Scroll { d } => format!("scroll {}", if *d == Dir::Down { "down" } else { "up" }),
            Self::More { h, q, skip, .. } => match q {
                Some(q) => format!("more {h} q={q:?}"),
                None if *skip > 0 => format!("more {h} skip={skip}"),
                None => format!("more {h}"),
            },
            Self::Back => "back".into(),
            Self::Done { ok, .. } => format!("done ok={ok}"),
        }
    }
}

/// Most actions accepted in one reply.
pub(crate) const MAX_BATCH: usize = 10;

const VERBS: [&str; 8] = ["go", "click", "type", "select", "scroll", "more", "back", "done"];

fn first_word(line: &str) -> &str {
    line.split_once(' ').map_or(line, |(w, _)| w)
}

fn handle_of(s: &str) -> Option<u32> {
    // digits only: `+5`, ` 5` and `5x` are not handles
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

impl Action {
    /// The one-line form of the action (`click 12`, `type 5 some text`), or `None` when it cannot be written as one line: text with
    /// a line break, or a `type` that keeps what is in the field (`clear: false`), or `more` with paging options. Those use JSON.
    pub fn to_line(&self) -> Option<String> {
        let one_line = |t: &str| !t.contains(['\n', '\r']);
        Some(match self {
            Self::Go { url } if !url.is_empty() && !url.contains(char::is_whitespace) => format!("go {url}"),
            Self::Click { h } => format!("click {h}"),
            Self::Type { h, t, clear: true } if one_line(t) && t.trim_end() == t => format!("type {h} {t}"),
            Self::Select { h, t } if one_line(t) && !t.is_empty() && t.trim_end() == t => format!("select {h} {t}"),
            Self::Scroll { d } => format!("scroll {}", if *d == Dir::Down { "down" } else { "up" }),
            Self::More { h, q, skip: 0, n: None, ctx: None } => match q {
                Some(q) if one_line(q) && !q.is_empty() && q.trim() == q => format!("more {h} {q}"),
                None => format!("more {h}"),
                Some(_) => return None,
            },
            Self::Back => "back".into(),
            // the answer runs to the end of the reply, so it may have line breaks
            Self::Done { t, ok } => {
                let word = if *ok { "ok" } else { "fail" };
                if t.is_empty() { format!("done {word}") } else { format!("done {word} {t}") }
            }
            _ => return None,
        })
    }
}

/// One action in its line form. The whole line must match: `click 12 to continue` is not an action.
fn parse_line(verb: &str, rest: Option<&str>) -> Result<Action, String> {
    let bad = || {
        format!(
            "`{}` is not a valid action line",
            [Some(verb), rest].into_iter().flatten().collect::<Vec<_>>().join(" ")
        )
    };
    match (verb, rest) {
        ("back", None) => Ok(Action::Back),
        ("go", Some(u)) if !u.is_empty() && !u.contains(char::is_whitespace) => Ok(Action::Go { url: u.to_owned() }),
        ("click", Some(h)) => handle_of(h).map(|h| Action::Click { h }).ok_or_else(bad),
        ("scroll", Some("down")) => Ok(Action::Scroll { d: Dir::Down }),
        ("scroll", Some("up")) => Ok(Action::Scroll { d: Dir::Up }),
        ("type" | "select" | "more", Some(rest)) => {
            let (h, text) = match rest.split_once(' ') {
                Some((h, t)) => (h, Some(t)),
                None => (rest, None),
            };
            let h = handle_of(h).ok_or_else(bad)?;
            match (verb, text) {
                ("type", t) => Ok(Action::Type { h, t: t.unwrap_or_default().to_owned(), clear: true }),
                ("select", Some(t)) if !t.is_empty() => Ok(Action::Select { h, t: t.to_owned() }),
                ("more", q) => Ok(Action::More {
                    h,
                    q: q.filter(|q| !q.trim().is_empty()).map(|q| q.trim().to_owned()),
                    skip: 0,
                    n: None,
                    ctx: None,
                }),
                _ => Err(bad()),
            }
        }
        _ => Err(bad()),
    }
}

/// A reply written as action lines, one per line: `Some` when its first line starts with an action word. Every line that starts
/// with an action word must be a whole, valid action or the whole reply is rejected; other lines (a remark, a code fence) are
/// ignored. `done ok|fail answer` ends the reply: the answer is everything after it.
fn parse_lines(reply: &str) -> Option<Result<Vec<Action>, String>> {
    let mut lines = reply
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("```"));
    let first = lines.clone().next()?;
    if !VERBS.contains(&first_word(first)) {
        return None;
    }
    let all: Vec<&str> = lines.by_ref().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let line = all[i];
        i += 1;
        let (verb, rest) = line.split_once(' ').map_or((line, None), |(v, r)| (v, Some(r)));
        if !VERBS.contains(&verb) {
            continue;
        }
        if verb == "done" {
            let Some(rest) = rest else { return Some(Err("`done` needs `ok` or `fail`: `done ok the answer`".into())) };
            let (word, answer) = rest.split_once(' ').map_or((rest, ""), |(w, a)| (w, a));
            let ok = match word {
                "ok" => true,
                "fail" => false,
                _ => return Some(Err("`done` needs `ok` or `fail`: `done ok the answer`".into())),
            };
            let mut text = answer.to_owned();
            for more in &all[i..] {
                text.push('\n');
                text.push_str(more);
            }
            let text = text.trim_end().trim_end_matches("```").trim_end().to_owned();
            out.push(Action::Done { t: text, ok });
            break;
        }
        match parse_line(verb, rest) {
            Ok(a) => out.push(a),
            Err(e) => return Some(Err(e)),
        }
    }
    Some(match out.len() {
        0 => Err("no action found".into()),
        n if n > MAX_BATCH => Err(format!("too many actions in one reply ({n}); send at most {MAX_BATCH}")),
        _ => Ok(out),
    })
}

/// One action, or a JSON array of up to [`MAX_BATCH`] actions (for several steps that need no new look at the page, such as
/// filling the fields of a form). An array with any invalid member is invalid as a whole, so a half-understood batch never runs.
pub(crate) fn parse_actions(reply: &str) -> Result<Vec<Action>, String> {
    if let Some(r) = parse_lines(reply) {
        return r;
    }
    let (first_obj, first_arr) = (reply.find('{'), reply.find('['));
    if let (Some(open), true) = (first_arr, first_arr < first_obj || first_obj.is_none()) {
        let bytes = reply.as_bytes();
        let (mut depth, mut in_str, mut esc, mut end) = (0usize, false, false, None);
        for (i, &b) in bytes.iter().enumerate().skip(open) {
            if in_str {
                match (esc, b) {
                    (true, _) => esc = false,
                    (false, b'\\') => esc = true,
                    (false, b'"') => in_str = false,
                    _ => {}
                }
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(end) = end {
            let list: Vec<Action> = serde_json::from_str(&reply[open..end]).map_err(|e| {
                format!("invalid action list: {e}; reply with one JSON action, or an array of at most {MAX_BATCH}")
            })?;
            return match list.len() {
                0 => Err("the action list is empty".into()),
                n if n > MAX_BATCH => Err(format!("too many actions in one reply ({n}); send at most {MAX_BATCH}")),
                _ => Ok(list),
            };
        }
    }
    parse_action(reply).map(|a| vec![a])
}

/// The first balanced `{...}` in `text`, respecting strings and escapes, that parses as an [`Action`]. Models often wrap the
/// object in prose or a code fence; that is tolerated, a missing or invalid object is not.
pub fn parse_action(reply: &str) -> Result<Action, String> {
    let bytes = reply.as_bytes();
    let mut start = 0;
    let mut last_error = None;
    while let Some(off) = reply[start..].find('{') {
        let begin = start + off;
        let (mut depth, mut in_str, mut esc) = (0usize, false, false);
        let mut end = None;
        for (i, &b) in bytes.iter().enumerate().skip(begin) {
            if in_str {
                match (esc, b) {
                    (true, _) => esc = false,
                    (false, b'\\') => esc = true,
                    (false, b'"') => in_str = false,
                    _ => {}
                }
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { break };
        match serde_json::from_str::<Action>(&reply[begin..end]) {
            Ok(a) => return Ok(a),
            Err(e) => last_error = Some(e.to_string()),
        }
        start = begin + 1;
    }
    Err(last_error.map_or_else(
        || "no JSON object found; reply with exactly one JSON action".to_owned(),
        |e| format!("invalid action: {e}; reply with exactly one JSON action"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_action() {
        assert_eq!(
            parse_action(r#"{"a":"go","url":"https://x.test"}"#).unwrap(),
            Action::Go { url: "https://x.test".into() }
        );
        assert_eq!(parse_action(r#"{"a":"click","h":12}"#).unwrap(), Action::Click { h: 12 });
        assert_eq!(
            parse_action(r#"{"a":"type","h":5,"t":"hi"}"#).unwrap(),
            Action::Type { h: 5, t: "hi".into(), clear: true }
        );
        assert_eq!(
            parse_action(r#"{"a":"type","h":5,"t":"hi","clear":false}"#).unwrap(),
            Action::Type { h: 5, t: "hi".into(), clear: false }
        );
        assert_eq!(parse_action(r#"{"a":"scroll","d":"up"}"#).unwrap(), Action::Scroll { d: Dir::Up });
        assert_eq!(
            parse_action(r#"{"a":"more","h":40}"#).unwrap(),
            Action::More { h: 40, q: None, skip: 0, n: None, ctx: None }
        );
        assert_eq!(
            parse_action(r#"{"a":"more","h":40,"q":"model 50","skip":10,"n":5}"#).unwrap(),
            Action::More { h: 40, q: Some("model 50".into()), skip: 10, n: Some(5), ctx: None }
        );
        assert_eq!(parse_action(r#"{"a":"more","h":40,"q":"x"}"#).unwrap().describe(), "more 40 q=\"x\"");
        assert_eq!(parse_action(r#"{"a":"back"}"#).unwrap(), Action::Back);
        assert_eq!(
            parse_action(r#"{"a":"done","t":"42","ok":false}"#).unwrap(),
            Action::Done { t: "42".into(), ok: false }
        );
        assert_eq!(parse_action(r#"{"a":"done"}"#).unwrap(), Action::Done { t: String::new(), ok: true });
    }

    #[test]
    fn tolerates_prose_fences_and_braces_in_strings() {
        let a = parse_action("Sure! I will click.\n```json\n{\"a\":\"click\",\"h\":7}\n```\nDone.").unwrap();
        assert_eq!(a, Action::Click { h: 7 });
        let b = parse_action(r#"{"a":"done","t":"use {braces} and \"quotes\" } here","ok":true}"#).unwrap();
        assert_eq!(b, Action::Done { t: "use {braces} and \"quotes\" } here".into(), ok: true });
        assert_eq!(
            parse_action(r#"thinking {not json} then {"a":"back"}"#).unwrap(),
            Action::Back,
            "skips earlier objects that are not actions"
        );
    }

    #[test]
    fn rejects_garbage_with_a_helpful_message() {
        for bad in [
            "",
            "click 5",
            "{",
            r#"{"a":"fly"}"#,
            r#"{"a":"click"}"#,
            r#"{"a":"click","h":-1}"#,
            r#"{"a":"click","h":"x"}"#,
            "}{",
        ] {
            let e = parse_action(bad).unwrap_err();
            assert!(e.contains("JSON"), "{bad:?} -> {e}");
        }
    }

    #[test]
    fn history_description_never_contains_typed_text() {
        let a = Action::Type { h: 3, t: "hunter2-secret".into(), clear: true };
        assert_eq!(a.describe(), "type 3 [14 chars]");
        assert!(!a.describe().contains("hunter2"));
        assert_eq!(Action::Scroll { d: Dir::Down }.describe(), "scroll down");
    }

    #[test]
    fn a_reply_may_be_one_action_or_a_short_list() {
        use super::parse_actions;
        assert_eq!(parse_actions(r#"{"a":"back"}"#).unwrap(), vec![Action::Back]);
        let list =
            parse_actions(r#"Sure: [{"a":"type","h":1,"t":"a"},{"a":"type","h":2,"t":"b]"},{"a":"click","h":3}] done"#)
                .unwrap();
        assert_eq!(list.len(), 3, "{list:?}");
        assert!(matches!(&list[1], Action::Type { t, .. } if t == "b]"), "brackets inside strings do not end the list");
        assert!(parse_actions("[]").is_err());
        assert!(parse_actions(r#"[{"a":"back"},{"a":"nonsense"}]"#).is_err(), "one bad member rejects the whole list");
        let eleven = format!("[{}]", [r#"{"a":"back"}"#; 11].join(","));
        assert!(parse_actions(&eleven).unwrap_err().contains("too many"));
        assert_eq!(parse_actions(&format!("[{}]", [r#"{"a":"back"}"#; 10].join(","))).unwrap().len(), 10);
        // an object that happens to contain an array is still one action
        assert_eq!(parse_actions(r#"{"a":"done","t":"[1,2]","ok":true}"#).unwrap().len(), 1);
    }

    #[test]
    fn action_lines_are_parsed_whole_or_not_at_all() {
        let list = parse_actions("click 12").unwrap();
        assert_eq!(list, vec![Action::Click { h: 12 }]);
        let list = parse_actions("```\ntype 5 me@example.com\ntype 6 two words\nclick 9\n```").unwrap();
        assert_eq!(
            list,
            vec![
                Action::Type { h: 5, t: "me@example.com".into(), clear: true },
                Action::Type { h: 6, t: "two words".into(), clear: true },
                Action::Click { h: 9 }
            ]
        );
        assert_eq!(
            parse_actions("select 9 Norway\nscroll down\nback\ngo https://x.test/a?b=1").unwrap(),
            vec![
                Action::Select { h: 9, t: "Norway".into() },
                Action::Scroll { d: Dir::Down },
                Action::Back,
                Action::Go { url: "https://x.test/a?b=1".into() }
            ]
        );
        assert_eq!(
            parse_actions("more 40 model 50").unwrap(),
            vec![Action::More { h: 40, q: Some("model 50".into()), skip: 0, n: None, ctx: None }]
        );
        assert_eq!(
            parse_actions("more 40").unwrap(),
            vec![Action::More { h: 40, q: None, skip: 0, n: None, ctx: None }]
        );
        assert_eq!(
            parse_actions("done ok The total is 5.\nSecond line.").unwrap(),
            vec![Action::Done { t: "The total is 5.\nSecond line.".into(), ok: true }]
        );
        assert_eq!(parse_actions("done fail").unwrap(), vec![Action::Done { t: String::new(), ok: false }]);
        // remarks that do not start with an action word are ignored
        assert_eq!(parse_actions("click 3\nThat should do it.").unwrap(), vec![Action::Click { h: 3 }]);
        // JSON is still accepted, also when the reply starts with prose
        assert_eq!(parse_actions("Sure: {\"a\":\"back\"}").unwrap(), vec![Action::Back]);
    }

    #[test]
    fn a_line_that_starts_with_an_action_word_must_match_completely() {
        for bad in [
            "click 12 to continue",
            "click",
            "click twelve",
            "click +12",
            "click 12\nscroll sideways",
            "type x hello",
            "select 9",
            "scroll",
            "go",
            "go two words",
            "back now",
            "done",
            "done maybe fine",
            "click the button",
            "type 5 ok\nclick 12 please",
        ] {
            assert!(parse_actions(bad).is_err(), "{bad:?} must be rejected as a whole");
        }
        let many = (1..=11).map(|i| format!("click {i}")).collect::<Vec<_>>().join("\n");
        assert!(parse_actions(&many).unwrap_err().contains("too many"));
        assert_eq!(parse_actions(&many.replace("\nclick 11", "")).unwrap().len(), 10);
    }

    fn arb_action() -> impl proptest::strategy::Strategy<Value = Action> {
        use proptest::prelude::*;
        let text = "[ -~]{0,30}".prop_map(|s| s.trim_end().to_owned());
        let word =
            "[a-zA-Z0-9][ -~]{0,20}".prop_map(|s| s.trim().to_owned()).prop_filter("non-empty", |s| !s.is_empty());
        prop_oneof![
            "https?://[a-z0-9./?=&-]{1,30}".prop_map(|url| Action::Go { url }),
            any::<u32>().prop_map(|h| Action::Click { h }),
            (any::<u32>(), text.clone()).prop_map(|(h, t)| Action::Type { h, t, clear: true }),
            (any::<u32>(), word.clone()).prop_map(|(h, t)| Action::Select { h, t }),
            prop_oneof![Just(Dir::Up), Just(Dir::Down)].prop_map(|d| Action::Scroll { d }),
            (any::<u32>(), proptest::option::of(word)).prop_map(|(h, q)| Action::More {
                h,
                q,
                skip: 0,
                n: None,
                ctx: None
            }),
            Just(Action::Back),
            (text, any::<bool>()).prop_map(|(t, ok)| Action::Done { t, ok }),
        ]
    }

    proptest::proptest! {
        /// Everything that can be written as a line is read back as the same action, alone or among others.
        #[test]
        fn every_action_round_trips_through_its_line(a in arb_action(), b in arb_action()) {
            let line = a.to_line().expect("these actions have a line form");
            proptest::prop_assert_eq!(parse_actions(&line).unwrap(), vec![a.clone()], "{}", line);
            if !matches!(a, Action::Done { .. }) {
                let two = format!("{line}\n{}", b.to_line().unwrap());
                let got = parse_actions(&two).unwrap();
                proptest::prop_assert_eq!(&got[0], &a);
                proptest::prop_assert_eq!(got.last().unwrap(), &b, "{}", two);
            }
        }

        #[test]
        fn the_history_of_a_line_action_never_holds_its_text(h in proptest::prelude::any::<u32>(), t in "[ -~]{8,30}") {
            let parsed = parse_actions(&format!("type {h} {t}")).unwrap();
            proptest::prop_assert!(!parsed[0].describe().contains(t.as_str()));
        }
    }
}
