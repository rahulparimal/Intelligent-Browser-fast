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
/// A run of letters and digits this long is rarely one token piece: it is an identifier, a hash, base64 or a very long word.
const LONG_RUN: u32 = 12;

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
        let (mut run, mut run_digit, mut run_switch, mut prev_upper) = (0u32, false, false, None::<bool>);
        let close_run = |run: &mut u32, digit: &mut bool, switch: &mut bool, prev: &mut Option<bool>| -> f64 {
            // mixed digits and letters or mixed case (hashes, base64, identifiers) cost about 0.6 per character, plain
            // long words about a quarter
            let cost =
                if *run >= LONG_RUN { f64::from(*run) * if *digit || *switch { 0.6 } else { 0.25 } } else { 0.0 };
            (*run, *digit, *switch, *prev) = (0, false, false, None);
            cost
        };
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || (c.is_alphabetic() && is_latin(c)) {
                run += 1;
                if c.is_ascii_digit() {
                    run_digit = true;
                } else {
                    let up = c.is_uppercase();
                    // a capital after a lowercase letter inside a run (camelCase, base64) is a switch; a leading capital is not
                    if prev_upper == Some(false) && up {
                        run_switch = true;
                    }
                    prev_upper = Some(up);
                }
            } else {
                extra += close_run(&mut run, &mut run_digit, &mut run_switch, &mut prev_upper);
            }
            if c.is_alphabetic() && is_latin(c) {
                alpha += 1;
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
            } else if c.is_alphabetic() || c.is_numeric() {
                extra += if is_han(c) { HAN_RATE } else { OTHER_SCRIPT_RATE };
            } else if c.is_whitespace() || matches!(u32::from(c), 0x2000..=0x206F) {
                // general punctuation and spaces cost what ASCII punctuation costs
                if !c.is_whitespace() {
                    punct += 1;
                }
            } else {
                extra += SYMBOL_RATE;
            }
        }
        extra += close_run(&mut run, &mut run_digit, &mut run_switch, &mut prev_upper);
        let est = 1.387 * f64::from(words) - 0.068 * f64::from(alpha)
            + 0.434 * f64::from(digits)
            + 0.779 * f64::from(punct)
            + 1.251 * f64::from(lines);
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
