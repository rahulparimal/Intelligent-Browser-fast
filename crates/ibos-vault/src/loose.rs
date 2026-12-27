#![allow(clippy::many_single_char_names)]
//! Finding a saved value that a page repeats in another form than the one that was typed.
//!
//! A page can show a value in capitals (`toUpperCase()`, `text-transform`), broken over inline tags or lines (`S3cr3t&Ca nary 4471`),
//! in an address (`%26`, `+`, a form that was submitted with GET), or HTML-escaped (`&amp;`). All of these are the same text once
//! it is decoded, folded to lower case and stripped of white space, so that is how it is compared: the saved value and the page text
//! are both *folded*, the folded value is searched in the folded text, and the match is mapped back to the span of the original text
//! that produced it. The saved date `1987-03-14` is also searched for in the other usual orders and separators.
//!
//! This is a safety net on top of exact matching, so it errs on the side of removing too much.

use std::ops::Range;

use zeroize::Zeroize;

/// Text folded for comparison, with where every folded character came from.
pub(crate) struct Folded {
    pub text: String,
    /// Byte offset in `text` of each character.
    starts: Vec<u32>,
    /// Byte range in the original text of each character.
    spans: Vec<(u32, u32)>,
}

impl Drop for Folded {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The character an HTML entity at the start of `s` stands for, and how many bytes it takes.
fn entity(s: &str) -> Option<(char, usize)> {
    let end = s.char_indices().take(12).find(|(_, c)| *c == ';')?.0;
    let body = &s[1..end];
    let c = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let num = body.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

/// Characters that take no space in the text a person reads.
fn invisible(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '+' | '-' | '\u{ad}' | '\u{2010}'..='\u{2015}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}')
}

pub(crate) fn fold(text: &str) -> Folded {
    let mut f = Folded { text: String::with_capacity(text.len()), starts: Vec::new(), spans: Vec::new() };
    let push = |f: &mut Folded, c: char, from: usize, to: usize| {
        // full-width letters, digits and signs are the ASCII ones
        let c =
            if ('\u{ff01}'..='\u{ff5e}').contains(&c) { char::from_u32(u32::from(c) - 0xfee0).unwrap_or(c) } else { c };
        if invisible(c) {
            return;
        }
        let mut emit = |c: char| {
            f.starts.push(u32::try_from(f.text.len()).unwrap_or(u32::MAX));
            f.spans.push((u32::try_from(from).unwrap_or(u32::MAX), u32::try_from(to).unwrap_or(u32::MAX)));
            f.text.push(c);
        };
        if c == '\u{df}' || c == '\u{1e9e}' {
            emit('s');
            emit('s');
        } else {
            for l in c.to_lowercase() {
                emit(l);
            }
        }
    };
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() {
            // a run of %XX bytes is read as UTF-8 text; `%2526` (encoded twice) is the byte `%26`, `%252526` the same, and so on
            let (mut j, mut bytes, mut ends) = (i, Vec::<u8>::new(), Vec::<(usize, usize)>::new());
            while j + 2 < b.len() && b[j] == b'%' {
                let mut q = j + 1;
                while q + 3 < b.len() && &b[q..q + 2] == b"25" && hex(b[q + 2]).is_some() && hex(b[q + 3]).is_some() {
                    q += 2;
                }
                match (b.get(q).copied().and_then(hex), b.get(q + 1).copied().and_then(hex)) {
                    (Some(h), Some(l)) => bytes.push((h << 4) | l),
                    _ => break,
                }
                ends.push((j, q + 2));
                j = q + 2;
            }
            let mut at = 0;
            while at < bytes.len() {
                let (s, good, skip) = match std::str::from_utf8(&bytes[at..]) {
                    Ok(s) => (s, bytes.len() - at, bytes.len() - at),
                    Err(e) => {
                        let good = e.valid_up_to();
                        let s = std::str::from_utf8(&bytes[at..at + good]).unwrap_or("");
                        (s, good, good + e.error_len().unwrap_or(bytes.len() - at - good).max(1))
                    }
                };
                let mut k = at;
                for c in s.chars() {
                    let n = c.len_utf8();
                    push(&mut f, c, ends[k].0, ends[k + n - 1].1);
                    k += n;
                }
                let _ = good;
                at += skip;
            }
            i = j;
            continue;
        }
        let Some(c) = text[i..].chars().next() else { break };
        // `\u0026` as JSON writes it
        if c == '\\'
            && b.get(i + 1) == Some(&b'u')
            && let Some(code) = text.get(i + 2..i + 6).and_then(|h| u32::from_str_radix(h, 16).ok())
            && let Some(d) = char::from_u32(code)
        {
            push(&mut f, d, i, i + 6);
            i += 6;
            continue;
        }
        if c == '&'
            && let Some((d, n)) = entity(&text[i..])
        {
            push(&mut f, d, i, i + n);
            i += n;
            continue;
        }
        push(&mut f, c, i, i + c.len_utf8());
        i += c.len_utf8();
    }
    f
}

/// A folded value to look for, and what replaces it.
pub(crate) struct Key {
    pub folded: String,
    pub marker: String,
    /// The ASCII letters, digits and symbols the folded value is made of (bit 127: anything else), to skip texts that cannot hold it.
    mask: u128,
}

impl Drop for Key {
    fn drop(&mut self) {
        self.folded.zeroize();
        self.marker.zeroize();
    }
}

fn mask_of(s: &str) -> u128 {
    s.chars().fold(0u128, |m, c| m | 1u128 << if c.is_ascii() { u32::from(c) } else { 127 })
}

impl Key {
    /// A key for text that is already folded (a part of a folded value).
    pub(crate) fn from_folded(folded: String, marker: &str, min: usize) -> Option<Self> {
        (folded.chars().count() >= min).then(|| Self { mask: mask_of(&folded), folded, marker: marker.to_owned() })
    }

    /// `None` if the folded value is shorter than `min` characters (too short to look for in another form without hiding
    /// ordinary text).
    pub(crate) fn new(value: &str, marker: &str, min: usize) -> Option<Self> {
        let folded = fold(value).text.clone();
        (folded.chars().count() >= min).then(|| Self { mask: mask_of(&folded), folded, marker: marker.to_owned() })
    }
}

/// The spans of `text` that hold one of `keys` in any form, merged where they overlap, with the marker of the first key that
/// matched. Sorted.
pub(crate) fn spans(text: &str, keys: &[Key]) -> Vec<(Range<usize>, usize)> {
    if keys.is_empty() || text.len() < 4 {
        return Vec::new();
    }
    // Without a `%` or an `&` an ASCII text is not decoded, so its letters can be counted before it is folded
    let text_mask = if text.is_ascii() && !text.contains(['%', '&', '\\']) {
        text.bytes().fold(0u128, |m, b| m | 1u128 << b.to_ascii_lowercase())
    } else {
        u128::MAX
    };
    let maybe: Vec<usize> = (0..keys.len()).filter(|&k| keys[k].mask & !text_mask == 0).collect();
    if maybe.is_empty() {
        return Vec::new();
    }
    let f = fold(text);
    let mut found: Vec<(usize, usize, usize)> = Vec::new();
    for k in maybe {
        let key = &keys[k];
        if key.folded.is_empty() {
            continue;
        }
        for (pos, _) in f.text.match_indices(key.folded.as_str()) {
            let first = f.starts.partition_point(|s| (*s as usize) < pos);
            let end_byte = pos + key.folded.len();
            let last = f.starts.partition_point(|s| (*s as usize) < end_byte);
            if first < last && last <= f.spans.len() {
                found.push((f.spans[first].0 as usize, f.spans[last - 1].1 as usize, k));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<(Range<usize>, usize)> = Vec::new();
    for (s, e, k) in found {
        match out.last_mut() {
            Some((r, _)) if s < r.end => r.end = r.end.max(e),
            _ => out.push((s..e, k)),
        }
    }
    out
}

/// `text` with every span found by [`spans`] replaced by the marker of its key.
pub(crate) fn replace(text: &str, keys: &[Key]) -> String {
    let found = spans(text, keys);
    if found.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (r, k) in found {
        if let Some(p) = text.get(at..r.start) {
            out.push_str(p);
        }
        out.push_str(&keys[k].marker);
        at = r.end.max(at);
    }
    out.push_str(text.get(at..).unwrap_or(""));
    out
}

const MONTHS: [(&str, &str); 12] = [
    ("january", "jan"),
    ("february", "feb"),
    ("march", "mar"),
    ("april", "apr"),
    ("may", "may"),
    ("june", "jun"),
    ("july", "jul"),
    ("august", "aug"),
    ("september", "sep"),
    ("october", "oct"),
    ("november", "nov"),
    ("december", "dec"),
];

/// The month names of other languages a browser may print a date in (German, French, Spanish, Italian, Dutch), index = month - 1.
const MONTHS_OTHER: [[&str; 5]; 12] = [
    ["januar", "janvier", "enero", "gennaio", "januari"],
    ["februar", "f\u{e9}vrier", "febrero", "febbraio", "februari"],
    ["m\u{e4}rz", "mars", "marzo", "marzo", "maart"],
    ["april", "avril", "abril", "aprile", "april"],
    ["mai", "mai", "mayo", "maggio", "mei"],
    ["juni", "juin", "junio", "giugno", "juni"],
    ["juli", "juillet", "julio", "luglio", "juli"],
    ["august", "ao\u{fb}t", "agosto", "agosto", "augustus"],
    ["september", "septembre", "septiembre", "settembre", "september"],
    ["oktober", "octobre", "octubre", "ottobre", "oktober"],
    ["november", "novembre", "noviembre", "novembre", "november"],
    ["dezember", "d\u{e9}cembre", "diciembre", "dicembre", "december"],
];

/// `(year, month, day)` if `value` is a calendar date written with digits and one kind of separator, in the order year-month-day or
/// day-month-year / month-day-year (both readings are returned for the last, since a number such as 03/04/1987 is ambiguous).
fn parse_date(value: &str) -> Vec<(u32, u32, u32)> {
    let v = value.trim();
    let Some(sep) = v.chars().find(|c| matches!(c, '-' | '/' | '.')) else { return Vec::new() };
    let parts: Vec<&str> = v.split(sep).collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_digit())) {
        return Vec::new();
    }
    let n: Vec<u32> = parts.iter().filter_map(|p| p.parse().ok()).collect();
    let ok = |y: u32, m: u32, d: u32| (1000..=2999).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d);
    let mut out = Vec::new();
    if parts[0].len() == 4 && ok(n[0], n[1], n[2]) {
        out.push((n[0], n[1], n[2]));
    } else if parts[2].len() == 4 {
        if ok(n[2], n[1], n[0]) {
            out.push((n[2], n[1], n[0]));
        }
        if ok(n[2], n[0], n[1]) {
            out.push((n[2], n[0], n[1]));
        }
    }
    out
}

/// The other ways a saved date is written on a page: other orders, separators, with or without leading zeros, as 8 digits, and with
/// the month spelled out in English. Empty if `value` is not a date.
pub(crate) fn date_forms(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (y, m, d) in parse_date(value) {
        for sep in ["-", "/", ".", " "] {
            for (a, b, c) in [(y, m, d), (d, m, y), (m, d, y)] {
                let f = |x: u32, width: usize, pad: bool| if pad { format!("{x:0width$}") } else { x.to_string() };
                for pad in [true, false] {
                    let w = |x: u32| if x == y { f(x, 4, pad) } else { f(x, 2, pad) };
                    out.push(format!("{}{sep}{}{sep}{}", w(a), w(b), w(c)));
                    // a two-digit year
                    let w2 = |x: u32| if x == y { format!("{:02}", y % 100) } else { f(x, 2, pad) };
                    if sep != " " {
                        out.push(format!("{}{sep}{}{sep}{}", w2(a), w2(b), w2(c)));
                    }
                }
            }
        }
        out.push(format!("{y:04}{m:02}{d:02}"));
        let (long, short) = MONTHS[(m - 1) as usize];
        for name in [long, short] {
            for pad in [true, false] {
                let day = if pad { format!("{d:02}") } else { d.to_string() };
                out.push(format!("{day} {name} {y}"));
                out.push(format!("{name} {day}, {y}"));
                out.push(format!("{name} {day} {y}"));
                out.push(format!("{name} {day}th {y}"));
                out.push(format!("{day}th {name} {y}"));
            }
        }
        for name in MONTHS_OTHER[(m - 1) as usize] {
            for pad in [true, false] {
                let day = if pad { format!("{d:02}") } else { d.to_string() };
                out.push(format!("{day}. {name} {y}"));
                out.push(format!("{day} {name} {y}"));
                out.push(format!("{day}. {name}, {y}"));
                out.push(format!("{day} de {name} de {y}"));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Standard and URL-safe base64 of `value`, with and without padding: a link or a data attribute may carry the value this way.
pub(crate) fn base64_forms(value: &str) -> Vec<String> {
    let enc = |url: bool, pad: bool| {
        let alpha: &[u8; 64] = if url {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
        } else {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        };
        let mut out = String::new();
        for chunk in value.as_bytes().chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for k in 0..=chunk.len() {
                out.push(alpha[((n >> (18 - 6 * k)) & 63) as usize] as char);
            }
            if pad {
                for _ in chunk.len() + 1..4 {
                    out.push('=');
                }
            }
        }
        out
    };
    let mut v = vec![enc(false, true), enc(false, false), enc(true, true), enc(true, false)];
    v.sort();
    v.dedup();
    v
}

/// The text a value takes inside a longer base64 text, at the three alignments (the value may begin after 0, 1 or 2 bytes of
/// another text such as `user:`), standard and URL-safe, without the characters that depend on what comes before or after.
pub(crate) fn base64_inside(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for lead in 0..3usize {
        let mut bytes = vec![0u8; lead];
        bytes.extend_from_slice(value.as_bytes());
        for url in [false, true] {
            let alpha: &[u8; 64] = if url {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
            } else {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
            };
            let mut enc = String::new();
            for chunk in bytes.chunks(3) {
                let n = (u32::from(chunk[0]) << 16)
                    | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                    | u32::from(*chunk.get(2).unwrap_or(&0));
                for k in 0..=chunk.len() {
                    enc.push(alpha[((n >> (18 - 6 * k)) & 63) as usize] as char);
                }
            }
            let skip = [0, 2, 3][lead];
            let chars: Vec<char> = enc.chars().collect();
            if chars.len() > skip + 2 {
                out.push(chars[skip..chars.len() - 2].iter().collect());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The bytes of `value` in hexadecimal, in lower and upper case.
pub(crate) fn hex_forms(value: &str) -> Vec<String> {
    use std::fmt::Write as _;
    let (mut lo, mut up) = (String::new(), String::new());
    for b in value.bytes() {
        let _ = write!(lo, "{b:02x}");
        let _ = write!(up, "{b:02X}");
    }
    vec![lo, up]
}

/// `Last, First` and `Last First` for a value of two words (a name written the other way round).
pub(crate) fn swapped_name(value: &str) -> Vec<String> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    match parts.as_slice() {
        [a, b] if a.chars().all(char::is_alphabetic) && b.chars().all(char::is_alphabetic) => {
            vec![format!("{b}, {a}"), format!("{b} {a}")]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(v: &str) -> Vec<Key> {
        Key::new(v, "[p]", 5).into_iter().collect()
    }

    #[test]
    fn case_spacing_encoding_and_entities_do_not_hide_a_value() {
        let k = key("S3cr3t&Canary 4471");
        for text in [
            "x S3CR3T&CANARY 4471 y",
            "x S3cr3t&Ca nary 4471 y",
            "x S3cr3t%26Canary%204471 y",
            "x S3cr3t%26Canary+4471 y",
            "x S3cr3t&amp;Canary&nbsp;4471 y",
            "x s3cr3t&canary\n4471 y",
            "x S3cr3t&#38;Canary 4471 y",
        ] {
            assert_eq!(replace(text, &k), "x [p] y", "{text}");
        }
        assert_eq!(replace("nothing to see", &k), "nothing to see");
    }

    #[test]
    fn a_match_maps_back_to_the_original_text() {
        let k = key("hunter2hunter2");
        let text = "é hunter2%68unter2 é";
        let out = replace(text, &k);
        assert_eq!(out, "é [p] é");
    }

    #[test]
    fn dates_come_in_the_usual_orders() {
        let forms = date_forms("1987-03-14");
        for want in [
            "14/03/1987",
            "03/14/1987",
            "14.03.1987",
            "1987/03/14",
            "19870314",
            "14 march 1987",
            "march 14, 1987",
            "14/3/1987",
        ] {
            assert!(forms.iter().any(|f| f == want), "{want} missing");
        }
        assert!(date_forms("not a date").is_empty());
        assert!(date_forms("1234").is_empty());
    }

    #[test]
    fn base64_forms_are_right() {
        assert!(base64_forms("Man").contains(&"TWFu".to_owned()));
        assert!(base64_forms("Ma").contains(&"TWE=".to_owned()) && base64_forms("Ma").contains(&"TWE".to_owned()));
        assert!(base64_forms("??>").contains(&"Pz8-".to_owned()) && base64_forms("??>").contains(&"Pz8+".to_owned()));
    }
}
