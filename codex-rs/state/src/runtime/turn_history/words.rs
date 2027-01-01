//! Owns how texts and queries become index words: names in code are also found by their parts.

use std::collections::BTreeSet;

/// A question of this many different words is specific enough.
const MAX_TERMS: usize = 48;
/// They occur in most turns, so they only cost time.
const COMMON: &[&str] = &[
    "a", "about", "all", "an", "and", "any", "are", "as", "at", "be", "but", "by", "can", "did", "do", "does", "for",
    "from", "had", "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "me", "my", "no", "not", "of",
    "on", "or", "our", "should", "so", "that", "the", "their", "them", "then", "there", "these", "they", "this", "to",
    "up", "was", "we", "were", "what", "when", "where", "which", "why", "will", "with", "would", "you", "your",
];

/// The parts of `TurnContext`, which the tokenizer keeps in one piece. It splits `turn_context` itself.
fn camel_parts(word: &str) -> Option<Vec<&str>> {
    let bytes = word.as_bytes();
    let mut starts = vec![0];
    for index in 1..bytes.len() {
        let after_lower = bytes[index - 1].is_ascii_lowercase() || bytes[index - 1].is_ascii_digit();
        // `HTTPServer` is `HTTP` and `Server`.
        let ends_capitals = bytes[index - 1].is_ascii_uppercase()
            && bytes.get(index + 1).is_some_and(u8::is_ascii_lowercase);
        if bytes[index].is_ascii_uppercase() && (after_lower || ends_capitals) {
            starts.push(index);
        }
    }
    (starts.len() > 1).then(|| {
        let ends = starts.iter().skip(1).copied().chain([word.len()]);
        starts.iter().zip(ends).map(|(&start, end)| &word[start..end]).collect()
    })
}

fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric()).filter(|word| !word.is_empty())
}

/// The text with the parts of its compound names at the end.
pub(super) fn indexed(text: &str) -> String {
    let parts = split(text).filter_map(camel_parts).flatten().collect::<BTreeSet<_>>();
    let mut indexed = text.to_owned();
    for part in parts {
        indexed.push(' ');
        indexed.push_str(part);
    }
    indexed
}

pub(super) fn queried(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    split(text)
        .flat_map(|word| std::iter::once(word).chain(camel_parts(word).unwrap_or_default()))
        .map(str::to_lowercase)
        .filter(|word| word.len() > 1 && !COMMON.contains(&word.as_str()) && seen.insert(word.clone()))
        .take(MAX_TERMS)
        .collect()
}

/// Any of the words may match. The ranking prefers turns with more of them, and with rarer ones.
pub(super) fn expression(terms: &[String]) -> String {
    terms.iter().map(|term| format!("\"{term}\"")).collect::<Vec<_>>().join(" OR ")
}
