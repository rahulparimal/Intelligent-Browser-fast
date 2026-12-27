//! Finding a saved value that a text holds in several pieces with other text between them.
//!
//! [`spans`](crate::loose::spans) finds a value whose characters follow each other. A page that shows a value piece by piece in one
//! place (`S3cr3t`, then `&Canar`, then `y 4471`) puts other lines between the pieces once the views are read one after the other.
//! Here the question is only whether the value *can be put together* from the text, and from how few pieces: the caller compares
//! two texts it could send. Nothing is located and nothing is replaced.

use crate::loose::fold;

/// A piece inside a longer line has at least this many characters (a shorter one only if it is the whole line).
const MIN_PIECE: usize = 3;
/// A stretch this long counts as a piece even in the middle of a word.
const MIN_INSIDE: usize = 6;

/// The words of a line: runs of letters and digits, and every other visible character by itself, folded.
fn atoms(line: &str) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    let mut in_word = false;
    for c in line.chars() {
        let word = c.is_alphanumeric();
        match raw.last_mut() {
            Some(w) if word && in_word => w.push(c),
            _ if !c.is_whitespace() => raw.push(c.to_string()),
            _ => {}
        }
        in_word = word;
    }
    raw.iter().map(|a| fold(a).text.clone()).filter(|a| !a.is_empty()).collect()
}

/// Lines prepared for [`fewest`]: the words of each, and its folded text.
pub(crate) struct Text(Vec<(Vec<String>, String)>);

impl Text {
    pub(crate) fn new<'a>(lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut seen = std::collections::HashSet::new();
        Self(
            lines
                .into_iter()
                .filter(|l| !l.trim().is_empty() && seen.insert(*l))
                .map(|l| {
                    let a = atoms(l);
                    let whole = a.concat();
                    (a, whole)
                })
                .collect(),
        )
    }
}

/// The fewest pieces found in `text` that make up `value` (folded) when put one after the other; `None` if they do not. The pieces
/// may stand in any order and in any lines. A number needs pieces of 3 digits or more on average, or every page with a few numbers
/// on it would hold a saved card number.
pub(crate) fn fewest(value: &str, text: &Text) -> Option<usize> {
    // (start, end) in bytes of `value` of everything that the text holds of it
    let mut found: Vec<(usize, usize)> = Vec::new();
    for (words, whole) in &text.0 {
        for (first, word) in words.iter().enumerate() {
            // every place, also where two overlap (`match_indices` skips those)
            for start in value.char_indices().map(|(i, _)| i).filter(|&i| value[i..].starts_with(word.as_str())) {
                let mut end = start;
                for (last, w) in words.iter().enumerate().skip(first) {
                    if !value[end..].starts_with(w.as_str()) {
                        break;
                    }
                    end += w.len();
                    if value[start..end].chars().count() >= MIN_PIECE || (first == 0 && last + 1 == words.len()) {
                        found.push((start, end));
                    }
                }
            }
        }
        if whole.len() >= MIN_INSIDE {
            for (start, _) in value.char_indices() {
                let ends = || value[start..].char_indices().map(|(i, c)| start + i + c.len_utf8());
                let Some(first) = ends().nth(MIN_INSIDE - 1) else { break };
                if whole.contains(&value[start..first]) {
                    let end = ends().skip(MIN_INSIDE).take_while(|&e| whole.contains(&value[start..e])).last();
                    found.push((start, end.unwrap_or(first)));
                }
            }
        }
    }
    let (mut at, mut n) = (0, 0);
    while at < value.len() {
        at = found.iter().filter(|(s, e)| *s <= at && *e > at).map(|(_, e)| *e).max()?;
        n += 1;
    }
    let digits_only = value.bytes().all(|b| b.is_ascii_digit());
    (!digits_only || n <= value.len().div_ceil(MIN_PIECE)).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(value: &str, lines: &[&str]) -> Option<usize> {
        fewest(&fold(value).text, &Text::new(lines.iter().copied()))
    }

    const PW: &str = "S3cr3t&Canary 4471";

    #[test]
    fn pieces_are_found_with_other_lines_and_words_around_them_and_in_any_order() {
        assert_eq!(n(PW, &["S3cr3t", "Need help? Ask us", "&Canar", "Part 2 of 3", "y 4471"]), Some(3));
        assert_eq!(n(PW, &["y 4471", "x", "first part: S3cr3t", "(&Canar)"]), Some(3));
        assert_eq!(n(PW, &["S3cr3t", "y 4471", "Need help?"]), None, "the middle is missing");
        // one character at a time, each a line of its own
        let each: Vec<String> = PW.chars().filter(|c| *c != ' ').map(|c| c.to_string()).collect();
        assert!(n(PW, &each.iter().map(String::as_str).collect::<Vec<_>>()).is_some());
        // glued to other letters, from 6 characters on
        assert_eq!(n(PW, &["abS3cr3t&xy", "zzCanary4471zz"]), Some(2));
        assert_eq!(n("4242424242424242", &["4242 42", "a", "42 4242", "b", "4242"]), Some(3));
    }

    #[test]
    fn ordinary_words_and_numbers_do_not_make_up_a_value() {
        let text = "The commander can carry examples of this company at com, and 1 2 3 4 5 6 7 8 9 0 pages of 42 rows";
        assert_eq!(n("ada.canaryson@example.com", &[text]), None);
        assert_eq!(n(PW, &[text, "S", "C", "4"]), None);
        let digits: Vec<String> = (0..10).map(|d| d.to_string()).collect();
        assert_eq!(n("5555341244441111", &digits.iter().map(String::as_str).collect::<Vec<_>>()), None);
    }

    #[test]
    fn a_piece_is_tried_at_every_place_it_fits_also_where_two_overlap() {
        assert_eq!(n("#Kq7#eee&", &["ee&", "Need help?", "#Kq7#e"]), Some(2));
    }

    proptest::proptest! {
        #[test]
        fn a_value_cut_anywhere_into_pieces_of_three_is_put_together(
            value in "[A-Za-z0-9&#é]{9,30}", cuts in proptest::collection::vec(3usize..7, 1..8), noise in "[a-z ]{0,20}"
        ) {
            let c: Vec<char> = value.chars().collect();
            let (mut lines, mut at) = (Vec::new(), 0);
            for k in cuts {
                if at + k + 3 > c.len() { break; }
                lines.push(c[at..at + k].iter().collect::<String>());
                lines.push(noise.clone());
                at += k;
            }
            lines.push(c[at..].iter().collect());
            lines.reverse();
            let got = n(&value, &lines.iter().map(String::as_str).collect::<Vec<_>>());
            proptest::prop_assert!(got.is_some(), "{value:?} {lines:?}");
        }
    }
}
