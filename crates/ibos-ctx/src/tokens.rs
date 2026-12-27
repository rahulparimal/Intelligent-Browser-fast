//! Token counting. Budgets are in tokens, not characters.

/// Counts tokens for budgeting. Implementations must be cheap enough to run on every step.
pub trait Tokenizer: Send + Sync {
    fn count(&self, text: &str) -> usize;
    fn name(&self) -> &'static str;
}

/// Model-agnostic estimate: one token per four characters, rounded up.
///
/// Deliberately simple. It is the fallback when no exact tokenizer is available, and the thing exact counting replaces.
#[derive(Debug, Default, Clone, Copy)]
pub struct ApproxTokenizer;

impl Tokenizer for ApproxTokenizer {
    fn count(&self, text: &str) -> usize {
        text.chars().count().div_ceil(4)
    }

    fn name(&self) -> &'static str {
        "approx-chars/4"
    }
}

/// Model-agnostic estimate fitted to the pages the agent shows (`o200k_base`, 118 harness pages in both views): words, digits,
/// punctuation and line breaks each cost what they cost in a real tokenizer. A list of short lines is under-counted by characters
/// divided by four ([`ApproxTokenizer`] is off by up to 73% on these pages); this one is off by at most 7.3%.
///
/// Fitted to page text and action lines; on running prose it is a rougher guide. It is the fallback when no exact tokenizer is
/// available.
#[derive(Debug, Default, Clone, Copy)]
pub struct FittedTokenizer;

/// Estimated tokens per character for text outside the Latin script, measured against `o200k_base` and rounded up so the
/// estimate errs on the high side (a page cap must hold): Han ideographs cost 0.65-0.7 token each, kana, Hangul, Thai, Cyrillic,
/// Greek, Arabic, Hebrew and Indic letters 0.2-0.4, symbols and emoji 1.5.
const HAN_RATE: f64 = 1.0;
const OTHER_SCRIPT_RATE: f64 = 0.45;
const SYMBOL_RATE: f64 = 1.5;
/// Scripts that `o200k_base` has hardly any pieces for (Ethiopic, Tibetan, Lao, Cherokee, Canadian syllabics, mathematical letters,
/// full-width Latin, regional indicators): about two tokens a character, measured.
const RARE_SCRIPT_RATE: f64 = 2.1;
/// Combining marks (accents on Latin, vowel points of Hebrew and Arabic) cost about a token each.
const MARK_RATE: f64 = 1.9;

/// The cost class of a character outside Latin and Han (see the rates above).
fn rate_of(c: char) -> f64 {
    match u32::from(c) {
        0x1200..=0x139F
        | 0x2D80..=0x2DDF
        | 0xAB00..=0xAB2F
        | 0x1400..=0x167F
        | 0x0F00..=0x0FFF
        | 0x0E80..=0x0EFF
        | 0x1D400..=0x1D7FF
        | 0xFF21..=0xFF5A
        | 0x1F1E6..=0x1F1FF => RARE_SCRIPT_RATE,
        0x13A0..=0x13FF | 0xAB70..=0xABBF => 3.4,
        0x1F000..=0x1FAFF | 0x2600..=0x27BF => 2.0,
        0x0300..=0x036F | 0x0591..=0x05C7 | 0x064B..=0x065F | 0x200D | 0xFE00..=0xFE0F => MARK_RATE,
        _ => OTHER_SCRIPT_RATE,
    }
}
/// A run of letters and digits this long is rarely one token piece: it is an identifier, a hash, base64 or a very long word.
const LONG_RUN: u32 = 12;

/// A run of letters and digits being read.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct Run {
    len: u32,
    digit: bool,
    letter: bool,
    switch: bool,
    accented: bool,
    prev_upper: Option<bool>,
}

impl Run {
    /// What the run costs on top of its words, and start the next one. Mixed digits and letters or mixed case (hashes, base64,
    /// identifiers, short codes such as `aB3xQ9`) cost about 0.6 per character when long and 0.8 when short; plain long words
    /// about a quarter, and long words with accents (Finnish compounds) about half.
    fn close(&mut self) -> f64 {
        let mixed = (self.digit && self.letter) || self.switch;
        let cost = if self.len >= LONG_RUN {
            f64::from(self.len)
                * if mixed {
                    0.6
                } else if self.accented {
                    0.45
                } else {
                    0.25
                }
        } else if self.len >= 5 && mixed {
            f64::from(self.len) * 0.5
        } else {
            0.0
        };
        *self = Self::default();
        cost
    }
}

fn is_han(c: char) -> bool {
    matches!(u32::from(c), 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x2_0000..=0x3_134F)
}

/// Latin letters, with their accents and extensions.
fn is_latin(c: char) -> bool {
    let u = u32::from(c);
    u < 0x250 || (0x1E00..=0x1EFF).contains(&u)
}

impl Tokenizer for FittedTokenizer {
    fn count(&self, text: &str) -> usize {
        let (mut words, mut alpha, mut digits, mut punct, mut lines) = (0u32, 0u32, 0u32, 0u32, 0u32);
        let mut in_word = false;
        // text outside the Latin script, and long runs of letters and digits, are costed by length, separately
        let mut extra = 0.0f64;
        // letters with accents (they split into more pieces), runs of white space, and groups of digits that a space separates
        let (mut accented, mut gaps) = (0u32, 0.0f64);
        let (mut prev_space_run, mut prev_digit, mut digit_space) = (false, false, false);
        let mut run = Run::default();
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || (c.is_alphabetic() && is_latin(c)) {
                run.len += 1;
                if !c.is_ascii() {
                    run.accented = true;
                }
                if c.is_ascii_digit() {
                    run.digit = true;
                } else {
                    run.letter = true;
                    let up = c.is_uppercase();
                    // a capital after a lowercase letter inside a run (camelCase, base64) is a switch; a leading capital is not
                    if run.prev_upper == Some(false) && up {
                        run.switch = true;
                    }
                    run.prev_upper = Some(up);
                }
            } else {
                extra += run.close();
            }
            // a second white space character in a row (indentation, tabs) is a piece of its own
            let space = c.is_whitespace() && c != '\n';
            if space && prev_space_run {
                gaps += 0.5;
            }
            prev_space_run = space;
            // `+47 912 34 567`: a space between groups of digits is a token of its own
            if c.is_ascii_digit() && digit_space {
                gaps += 1.3;
            }
            digit_space = c == ' ' && prev_digit;
            prev_digit = c.is_ascii_digit();
            if c.is_alphabetic() && is_latin(c) {
                alpha += 1;
                if !c.is_ascii() {
                    accented += 1;
                }
                if !in_word {
                    words += 1;
                    in_word = true;
                }
                continue;
            }
            in_word = false;
            if c.is_ascii_digit() {
                digits += 1;
            } else if c == '\n' {
                lines += 1;
            } else if c.is_ascii() {
                if !c.is_whitespace() {
                    punct += 1;
                }
            } else if c.is_alphabetic() || c.is_numeric() || rate_of(c) != OTHER_SCRIPT_RATE {
                extra += if is_han(c) { if u32::from(c) > 0xFFFF { 3.0 } else { HAN_RATE } } else { rate_of(c) };
            } else if c.is_whitespace() || matches!(u32::from(c), 0x2000..=0x206F) {
                // general punctuation and spaces cost what ASCII punctuation costs
                if !c.is_whitespace() {
                    punct += 1;
                }
            } else {
                extra += SYMBOL_RATE;
            }
        }
        extra += run.close();
        let mut est = 1.387 * f64::from(words) - 0.068 * f64::from(alpha)
            + 0.434 * f64::from(digits)
            + 0.779 * f64::from(punct)
            + 1.251 * f64::from(lines);
        // languages whose words carry accents (Polish, Turkish, Czech, Vietnamese) split into more pieces than English words do
        if alpha > 0 && accented > 0 {
            est *= 1.0 + (f64::from(accented) / f64::from(alpha) * 14.0).min(0.9);
        }
        est += gaps;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = (est.max(0.0) + extra).ceil() as usize;
        // never below one token per eight bytes, however the text is made up (ordinary English runs at about 6.8 bytes per token)
        let floor = text.len().div_ceil(8);
        if text.is_empty() { 0 } else { n.max(floor).max(1) }
    }

    fn name(&self) -> &'static str {
        "approx-fitted"
    }
}

/// Exact counts for OpenAI-family models (`o200k_base`).
#[cfg(feature = "openai-tokenizer")]
pub struct OpenAiTokenizer {
    bpe: tiktoken_rs::CoreBPE,
}

#[cfg(feature = "openai-tokenizer")]
impl std::fmt::Debug for OpenAiTokenizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiTokenizer").field("encoding", &"o200k_base").finish()
    }
}

#[cfg(feature = "openai-tokenizer")]
impl OpenAiTokenizer {
    /// # Errors
    /// If the bundled tables fail to load.
    pub fn o200k() -> Result<Self, String> {
        tiktoken_rs::o200k_base().map(|bpe| Self { bpe }).map_err(|e| e.to_string())
    }
}

#[cfg(feature = "openai-tokenizer")]
impl Tokenizer for OpenAiTokenizer {
    fn count(&self, text: &str) -> usize {
        self.bpe.encode_ordinary(text).len()
    }

    fn name(&self) -> &'static str {
        "openai-o200k"
    }
}

/// Truncate `text` to at most `max_tokens`, cutting on a character boundary and appending a marker that says how much was
/// omitted, so the model knows the text is incomplete. Returns the text unchanged if it already fits.
pub fn truncate_to_tokens(text: &str, max_tokens: usize, tok: &dyn Tokenizer) -> String {
    if tok.count(text) <= max_tokens {
        return text.to_owned();
    }
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).collect();
    let (mut lo, mut hi) = (0usize, boundaries.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if tok.count(&text[..boundaries[mid]]) <= max_tokens {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let kept = &text[..boundaries[lo]];
    let omitted = tok.count(text).saturating_sub(tok.count(kept));
    format!("{kept}... [+{omitted} tokens omitted]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn approx_counts_chars_not_bytes() {
        let t = ApproxTokenizer;
        assert_eq!(t.count(""), 0);
        assert_eq!(t.count("abcd"), 1);
        assert_eq!(t.count("abcde"), 2);
        assert_eq!(t.count("日本語日"), 1, "four characters, twelve bytes");
    }

    #[test]
    fn truncation_marks_omission_and_respects_unicode() {
        let t = ApproxTokenizer;
        let text = "héllo wörld ".repeat(50);
        let out = truncate_to_tokens(&text, 20, &t);
        assert!(out.contains("tokens omitted]"));
        assert!(t.count(out.split("... [").next().unwrap()) <= 20);
        assert_eq!(truncate_to_tokens("short", 20, &t), "short");
    }

    proptest! {
        #[test]
        fn truncated_text_never_exceeds_budget(s in "\\PC{0,400}", max in 1usize..60) {
            let t = ApproxTokenizer;
            let out = truncate_to_tokens(&s, max, &t);
            let body = out.split("... [+").next().unwrap();
            prop_assert!(t.count(body) <= max);
        }
    }

    #[cfg(feature = "openai-tokenizer")]
    #[test]
    fn exact_tokenizer_counts_known_strings() {
        let t = OpenAiTokenizer::o200k().unwrap();
        assert_eq!(t.count("hello world"), 2);
        assert!(t.count("The quick brown fox jumps over the lazy dog.") >= 9);
        assert_eq!(t.name(), "openai-o200k");
    }
}
