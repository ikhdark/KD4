//! Owns which part of a long text a row of the project history shows.

use std::collections::BTreeSet;

const GAP: &str = " … ";
/// Longer lines are cut, so that one of them cannot take the whole excerpt.
const MAX_LINE_BYTES: usize = 360;
/// Endings that the index ignores as well, so that `replays` is found by `replay`.
const ENDINGS: [&str; 4] = ["ing", "ed", "es", "s"];
const MIN_STEM_BYTES: usize = 3;

pub(super) fn start(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.len() <= limit {
        return text.to_owned();
    }
    format!("{}{}", &text[..text.floor_char_boundary(limit)], GAP.trim_end())
}

pub(super) fn stem(word: &str) -> &str {
    ENDINGS.iter().filter_map(|ending| word.strip_suffix(ending)).find(|stem| stem.len() >= MIN_STEM_BYTES).unwrap_or(word)
}

/// The first line, which says what the turn came to, and the lines with the most of the words, in their order.
pub(super) fn passages(text: &str, terms: &[String], limit: usize) -> String {
    let text = text.trim();
    if text.len() <= limit || terms.is_empty() {
        return start(text, limit);
    }
    let stems = terms.iter().map(|term| stem(term)).collect::<BTreeSet<_>>();
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>();
    let mut ranked = lines.iter().enumerate().skip(1).map(|(index, line)| {
        let line = line.to_lowercase();
        let words = line.split(|character: char| !character.is_alphanumeric()).map(stem).collect::<BTreeSet<_>>();
        (stems.intersection(&words).count(), index)
    }).filter(|(count, _)| *count > 0).collect::<Vec<_>>();
    ranked.sort_by_key(|(count, index)| (std::cmp::Reverse(*count), *index));
    let mut kept = BTreeSet::from([0]);
    let mut size = lines[0].len().min(MAX_LINE_BYTES);
    for (_, index) in ranked {
        let added = lines[index].len().min(MAX_LINE_BYTES) + GAP.len();
        if size + added <= limit {
            size += added;
            kept.insert(index);
        }
    }
    if kept.len() == 1 {
        return start(text, limit);
    }
    let mut excerpt = String::new();
    let mut last = None;
    for index in kept {
        match last {
            Some(last) if last + 1 == index => excerpt.push('\n'),
            Some(_) => excerpt.push_str(GAP),
            None => {}
        }
        excerpt.push_str(&start(lines[index], MAX_LINE_BYTES));
        last = Some(index);
    }
    excerpt
}
