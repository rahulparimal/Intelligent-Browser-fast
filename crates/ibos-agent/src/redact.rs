//! The one place where text that leaves the process is cleaned of saved private values.
//!
//! Everything the agent sends on (the next prompt, the history the prompt is built from, the audit log, the step log and the
//! progress output, the question put to the user, the error text of a stopped run) is cleaned here, and **always before it is cut
//! short**: a value cut in half is no longer a value that any search can find, and the half that is left is part of the secret.
//! Two kinds of cleaning exist: [`Redaction::for_prompt`] (what the model reads: values typed during this run and every sensitive
//! value) and [`Redaction::for_log`] (what only people read: every saved value, used or not).
//!
//! A value that a page shows in pieces (over several elements, over several dialogs) is found in the pieces taken together: see
//! [`redact_pieces`] and [`Redaction::pieces`].

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use ibos_vault::{Redactor, Vault};

/// The places where text is cleaned. Several of them see the same text on its way out, on purpose: if one is broken, the next one
/// still finds the value. Every call names its place, so that a unit test can leave one on and all others off and see that it does
/// its work alone (`only`, which exists in unit tests of this crate and nowhere else: no build that is shipped can switch one off).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    /// The task, for the prompt.
    Task,
    /// Page text inside the distiller, before it is cut to its maximum length.
    Distiller,
    /// Title, address and every element of the page view.
    Page,
    /// A value over several elements of the page view.
    PageAcross,
    /// The name of an element that was not in the view, looked up in the whole page (for the guard's question).
    Lookup,
    LookupAcross,
    /// What `more` lists, element by element; and the whole note for the next prompt.
    MoreAcross,
    Note,
    /// The name a target has now, when that changed (for the guard's question).
    TargetName,
    /// The messages of dialogs, taken together.
    Dialogs,
    /// Why an action was not run: its target changed; the guard or the user said no; a private value could not be typed.
    Refused,
    Denied,
    NotPrepared,
    /// What a step did.
    StepText,
    /// The error that ended the run.
    StopText,
    /// The action itself, in the logs and the history.
    ActionText,
    /// The outcome in the step log and the history.
    StepLog,
    /// Every string of an audit line.
    Audit,
    /// Lines of the history that were written before a value was used.
    History,
}

struct Cached {
    edits: u64,
    used: HashSet<String>,
    redactor: Arc<Redactor>,
}

/// The pieces of recent output of this run that are still remembered, so that a value shown half in one message and half in the
/// next is seen as one text.
const RECENT: usize = 8;

#[derive(Default)]
pub(crate) struct Redaction {
    vault: Option<Arc<Mutex<Vault>>>,
    /// The redaction patterns for the vault as it was and the labels used so far, prepared once and rebuilt when either changes.
    scoped: Mutex<Option<Cached>>,
    /// The same for every saved value, used or not.
    all: Mutex<Option<Cached>>,
    recent: Mutex<VecDeque<String>>,
    /// Every message of a dialog that the model was told of in this run: the history holds them all, so every prompt does (C149).
    told: Mutex<Vec<String>>,
    /// Unit tests: the places that still clean; `None` is all of them.
    #[cfg(test)]
    pub(crate) only: Option<Vec<Layer>>,
}

impl Redaction {
    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    const fn on(&self, _: Layer) -> bool {
        true
    }

    #[cfg(test)]
    fn on(&self, layer: Layer) -> bool {
        self.only.as_ref().is_none_or(|o| o.contains(&layer))
    }

    pub(crate) fn set_vault(&mut self, vault: Arc<Mutex<Vault>>) {
        self.vault = Some(vault);
    }

    /// The prepared patterns for the values typed during this run (`used`) and every sensitive value. `None` without a vault.
    pub(crate) fn scoped(&self, layer: Layer, used: &HashSet<String>) -> Option<Arc<Redactor>> {
        if !self.on(layer) {
            return None;
        }
        let v = self.vault.as_ref()?.lock().unwrap_or_else(PoisonError::into_inner);
        let mut cache = self.scoped.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.as_ref()
            && c.edits == v.edits()
            && &c.used == used
        {
            return Some(Arc::clone(&c.redactor));
        }
        let redactor = Arc::new(v.redactor(used));
        *cache = Some(Cached { edits: v.edits(), used: used.clone(), redactor: Arc::clone(&redactor) });
        Some(redactor)
    }

    /// The prepared patterns for every saved value. `None` without a vault.
    fn everything(&self, layer: Layer) -> Option<Arc<Redactor>> {
        if !self.on(layer) {
            return None;
        }
        let vault = self.vault.as_ref()?;
        let v = vault.lock().unwrap_or_else(PoisonError::into_inner);
        let mut cache = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        let all: HashSet<String> = v.labels_ever();
        if let Some(c) = cache.as_ref()
            && c.edits == v.edits()
            && c.used == all
        {
            return Some(Arc::clone(&c.redactor));
        }
        let redactor = Arc::new(v.redactor(&all));
        *cache = Some(Cached { edits: v.edits(), used: all, redactor: Arc::clone(&redactor) });
        Some(redactor)
    }

    /// For the model: the values typed during this run and every sensitive value are replaced; the text is cut to `max`
    /// characters (if given) only afterwards.
    pub(crate) fn for_prompt(&self, layer: Layer, text: &str, used: &HashSet<String>, max: Option<usize>) -> String {
        let clean = self.scoped(layer, used).map_or_else(|| text.to_owned(), |r| r.apply(text));
        cut(clean, max)
    }

    /// For logs and for what people read: every saved value is replaced, used or not; cut to `max` characters afterwards.
    pub(crate) fn for_log(&self, layer: Layer, text: &str, max: Option<usize>) -> String {
        let clean = self.everything(layer).map_or_else(|| text.to_owned(), |r| r.apply(text));
        cut(clean, max)
    }

    /// Several messages of one source, cleaned as one text together with the messages that came before them in this run: a value
    /// that is cut in two (`alert(first half); alert(second half)`) is found, and the part in each message is replaced. The
    /// result is cut to `max` characters each, afterwards. A message that would complete a value whose other pieces stand in earlier
    /// ones, with words around them (`Part 1: S3cr3t`), is withheld (C149): the history keeps them all. `logs` selects [`for_log`](Self::for_log)'s rules.
    pub(crate) fn pieces(
        &self,
        layer: Layer,
        new: &[String],
        used: &HashSet<String>,
        logs: bool,
        max: Option<usize>,
    ) -> Vec<String> {
        let r = if logs { self.everything(layer) } else { self.scoped(layer, used) };
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(r) = r else { return new.iter().map(|s| cut(s.clone(), max)).collect() };
        let before = recent.len();
        let mut all: Vec<String> = recent.iter().cloned().collect();
        all.extend(new.iter().cloned());
        redact_pieces(&r, &mut all);
        let mut out: Vec<String> = all.split_off(before).into_iter().map(|s| r.apply(&s)).collect();
        if !logs {
            let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
            for s in &mut out {
                if r.easier_to_put_together(told.iter().map(String::as_str).chain([s.as_str()]), []) {
                    WITHHELD.clone_into(s);
                } else if !told.contains(s) {
                    told.push(s.clone());
                }
            }
            for s in new {
                recent.push_back(s.clone());
            }
            while recent.len() > RECENT {
                recent.pop_front();
            }
        }
        out.into_iter().map(|s| cut(s, max)).collect()
    }

    /// Can a value that is private *now* (it was saved, or its label used, since) be put together from the dialogs the model was told
    /// of? Then they are forgotten here, and the caller takes them out of the history with [`without_dialogs`].
    pub(crate) fn dialogs_spell_a_value(&self, used: &HashSet<String>) -> bool {
        let Some(r) = self.scoped(Layer::Dialogs, used) else { return false };
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        let found = r.easier_to_put_together(told.iter().map(String::as_str), []);
        if found {
            told.clear();
        }
        found
    }
}

/// What stands for the message of a dialog that would complete a saved value.
const WITHHELD: &str = "[not shown: together with the dialogs before it, it spells a private value]";

/// How the note about dialogs starts in the outcome of a step.
pub(crate) const DIALOG_NOTE: &str = "(a dialog appeared: ";

/// A line of the history without what its dialogs said.
pub(crate) fn without_dialogs(line: &str) -> String {
    line.find(DIALOG_NOTE)
        .map_or_else(|| line.to_owned(), |i| format!("{}(a dialog appeared; what it said is not shown)", &line[..i]))
}

/// `text` cut to `max` characters, with `...` where it was cut.
fn cut(text: String, max: Option<usize>) -> String {
    let Some(max) = max else { return text };
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// The part of an element's text that holds what the page shows: not the state flags (`[disabled]`) and, for a field, not its
/// label (`Name = "value"` is the value).
pub(crate) fn window(text: &str) -> Range<usize> {
    let mut end = text.len();
    if text.ends_with(']')
        && let Some(i) = text.rfind(" [")
    {
        end = i;
    }
    let mut start = 0;
    if text[..end].ends_with('"')
        && let Some(i) = text[..end].find(" = \"")
    {
        start = i + 4;
        end -= 1;
    }
    start..end.max(start)
}

/// Remove saved values that are shown in several pieces: the pieces are searched as one text (each piece's window, in order), and
/// every part of a match is taken out of the piece it sits in. A match over several pieces counts only if the value has a letter in
/// it or every part has 3 characters or more, so that a number saved as a PIN is not found in the page numbers `1 2 3 4 5 6`.
/// Matches inside one piece have been dealt with already.
pub(crate) fn redact_pieces(r: &Redactor, pieces: &mut [String]) {
    let mut joined = String::new();
    let mut at: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(pieces.len());
    for (i, p) in pieces.iter().enumerate() {
        let w = window(p);
        at.push((i, joined.len(), joined.len() + w.len(), w.start));
        joined.push_str(&p[w]);
        joined.push('\n');
    }
    let spans = r.spans(&joined);
    for (range, marker) in spans.into_iter().rev() {
        let parts: Vec<&(usize, usize, usize, usize)> =
            at.iter().filter(|(_, s, e, _)| range.start.max(*s) < range.end.min(*e)).collect();
        if parts.len() > 1 {
            let letter = joined[range.clone()].chars().any(char::is_alphabetic);
            let big = parts.iter().all(|(_, s, e, _)| {
                joined[range.start.max(*s)..range.end.min(*e)].chars().filter(|c| !c.is_whitespace()).count() >= 3
            });
            if !(letter || big) {
                continue;
            }
        }
        let mut first = true;
        for (i, start, end, off) in parts {
            let (lo, hi) = (range.start.max(*start), range.end.min(*end));
            let p = &mut pieces[*i];
            let (a, b) = (lo - start + off, hi - start + off);
            if p.is_char_boundary(a) && p.is_char_boundary(b) {
                // the first piece that holds a part of the match shows the marker, the others lose their part
                p.replace_range(a..b, if first { marker.as_str() } else { "" });
                first = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(v: &[(&str, &str, bool)]) -> Redaction {
        let d = tempfile::tempdir().unwrap();
        let mut vault = Vault::create(&d.path().join("v"), "x", ibos_vault::KdfParams::light()).unwrap();
        for (l, val, s) in v {
            vault.set(l, val, &["127.0.0.1"], *s).unwrap();
        }
        let mut red = Redaction::default();
        red.set_vault(Arc::new(Mutex::new(vault)));
        red
    }

    #[test]
    fn the_text_is_cleaned_before_it_is_cut() {
        let red = r(&[("site_pw", "S3cr3t&Canary 4471", true)]);
        let none = HashSet::new();
        let text = format!("{} S3cr3t&Canary 4471 end", "x".repeat(190));
        let out = red.for_prompt(Layer::Page, &text, &none, Some(200));
        assert!(!out.contains("S3cr3t") && !out.contains("S3c"), "{out}");
        let out = red.for_log(Layer::StepLog, &text, Some(200));
        assert!(!out.contains("S3cr3t") && out.ends_with("..."), "{out}");
    }

    #[test]
    fn the_logs_keep_no_ordinary_value_that_was_removed_or_replaced() {
        let red = r(&[("full_name", "Ada Canaryson", false), ("home_city", "Canaryville", false)]);
        {
            let mut v = red.vault.as_ref().unwrap().lock().unwrap();
            assert!(v.remove("full_name"));
            v.set("home_city", "Springfield", &["127.0.0.1"], false).unwrap();
        }
        let out = red.for_log(Layer::StepLog, "Ada Canaryson of Canaryville", None);
        assert!(!out.contains("Canary"), "{out}");
    }

    #[test]
    fn a_value_shown_over_two_messages_is_found_in_both() {
        let red = r(&[("site_pw", "S3cr3t&Canary 4471", true)]);
        let none = HashSet::new();
        let out = red.pieces(Layer::Dialogs, &["S3cr3t&Ca".into(), "nary 4471".into()], &none, false, Some(200));
        assert!(!out.concat().contains("S3cr3t") && !out.concat().contains("4471"), "{out:?}");
        // and over two calls
        let red = r(&[("site_pw", "S3cr3t&Canary 4471", true), ("full_name", "Ada Canaryson", false)]);
        let a = red.pieces(Layer::Dialogs, &["hello".into()], &none, false, None);
        let b = red.pieces(Layer::Dialogs, &["Ada Cana".into()], &none, false, None);
        let c = red.pieces(Layer::Dialogs, &["ryson ok".into()], &none, false, None);
        assert_eq!(
            (a[0].as_str(), b[0].as_str()),
            ("hello", "Ada Cana"),
            "an unused value that is not sensitive stays"
        );
        assert_eq!(c[0], "ryson ok");
    }

    #[test]
    fn page_numbers_are_not_a_split_pin_but_a_split_password_is_found() {
        let red = r(&[("pin_code", "123456", true)]);
        let none = HashSet::new();
        let mut v: Vec<String> = "1234567".chars().map(|c| c.to_string()).collect();
        redact_pieces(&red.scoped(Layer::PageAcross, &none).unwrap(), &mut v);
        assert_eq!(v.concat(), "1234567");
        // a number of 8 digits is looked for in other spacings too: only the rule about short parts keeps the page numbers
        let red = r(&[("account_no", "12345678", true)]);
        let mut v: Vec<String> = "123456789".chars().map(|c| c.to_string()).collect();
        redact_pieces(&red.scoped(Layer::PageAcross, &none).unwrap(), &mut v);
        assert_eq!(v.concat(), "123456789");
        let mut v = vec!["1234".to_owned(), "5678".to_owned()];
        redact_pieces(&red.scoped(Layer::PageAcross, &none).unwrap(), &mut v);
        assert_eq!(v.concat(), "[private:account_no]", "parts of 3 characters or more are the number");
    }
}
