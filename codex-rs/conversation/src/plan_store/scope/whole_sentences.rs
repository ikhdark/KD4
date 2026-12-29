//! Preserve surrounding words when matching a withdrawal quote. Meaning is not inferred here.

use codex_protocol::ResponseItemId;

use super::PlanInputReference;
use super::Quoted;

/// Marks that surround a sentence without being part of it.
const OPENING: &[char] = &[' ', '"', '\'', '(', '[', '*', '_', '`', '>', '-', '\u{2022}'];
const CLOSING: &[char] = &['"', '\'', ')', ']', '*', '_', '`'];

/// What was said, without the spacing, case and typographic punctuation that a quote may lose.
pub(super) fn as_spoken(text: &str) -> String {
    let plain = text.chars().map(codex_utils_string::plain_punctuation).collect::<String>();
    plain.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

pub(super) fn find_quote(text: &str, quote: &str, id: &ResponseItemId) -> Quoted {
    let words = as_spoken(text);
    let quote = quote.trim_start_matches(OPENING)
        .trim_end_matches(|ch| matches!(ch, ' ' | '.' | '!') || CLOSING.contains(&ch));
    if quote.is_empty() {
        return Quoted::Missing;
    }
    // As across messages, do not reuse an earlier standalone occurrence
    // when the user repeats it inside a later sentence.
    let Some(start) = words.rfind(quote) else {
        return Quoted::Missing;
    };
    let before = words[..start].trim_end_matches(OPENING);
    if (before.is_empty() || (words[before.len()..start].contains(' ') && ends_sentence(before)))
        && sentence_ends_at(&words, start + quote.len())
    {
        Quoted::Whole(PlanInputReference::to(id, text))
    } else {
        Quoted::Part
    }
}

/// A line break ends no sentence: the words above a list can say what the list means.
fn ends_sentence(text: &str) -> bool {
    let text = text.trim_end_matches(CLOSING);
    let Some(rest) = text.strip_suffix('.') else {
        return text.ends_with(['!', '?']);
    };
    // Neither an ellipsis nor the period of "e.g.", an initial or a list number.
    let word = rest.rsplit([' ', '(']).next().unwrap_or_default();
    word.chars().count() > 1
        && !word.contains('.')
        && !word.chars().all(|ch| ch.is_ascii_digit())
}

fn sentence_ends_at(text: &str, end: usize) -> bool {
    let rest = &text[end..];
    if rest.trim_start_matches(CLOSING).is_empty() {
        return true;
    }
    let mark = rest.len() - rest.trim_start_matches(|ch| matches!(ch, '.' | '!') || CLOSING.contains(&ch)).len();
    let after = &rest[mark..];
    // Text that goes on without a space, or with "?", is still the same sentence.
    (after.is_empty() || after.starts_with(' ')) && (after.is_empty() || ends_sentence(&text[..end + mark]))
}
