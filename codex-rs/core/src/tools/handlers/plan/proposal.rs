//! Owns which items of the previous answer a new plan has to cover.

use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use std::ops::Range;

/// Fewer items than this fit into a few steps without getting lost.
const WORTH_TRACKING: usize = 5;
/// A shorter list is rarely a list of work.
const SMALLEST_GROUP: usize = 3;
/// An answer that lists more than this is a report. Nobody can say which part the user means.
const MOST_ITEMS: usize = 60;

/// This turn's first plan already got the items.
pub(super) struct ItemsAdded;

/// Numbers in a longer message are rarely a selection.
const SELECTION_CHARS: usize = 300;
const SHOWN_CHARS: usize = 200;
const FROM_ANSWER: &str = "From your last answer: ";

/// The items of the last answer that the user took up and that no step of the new plan covers, as
/// further steps. Nothing when the request is about something else.
pub(super) fn missing_items(answer: &str, request: &str, steps: &[&str]) -> Vec<String> {
    let listed = groups(answer).unwrap_or_default().into_iter()
        .filter(|rows| rows.len() >= SMALLEST_GROUP)
        .map(|rows| rows.into_iter().filter_map(|row| first_line(answer.get(row)?)).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let items = listed.iter().map(Vec::len).sum::<usize>();
    if !(WORTH_TRACKING..=MOST_ITEMS).contains(&items) || items <= steps.len() {
        return Vec::new();
    }
    let chosen = match listed.as_slice() {
        // "Do 1, 3 and 5" names positions only where there is one list.
        [only] if !named_numbers(request, only.len()).is_empty() => {
            named_numbers(request, only.len()).into_iter().map(|number| only[number - 1]).collect::<Vec<_>>()
        }
        _ => {
            let all = listed.iter().flatten().copied().collect::<Vec<_>>();
            let related = steps.iter().filter(|step| all.iter().any(|item| covers(step, item))).count();
            if related < 2 || related * 2 < steps.len() {
                return Vec::new();
            }
            all
        }
    };
    let mut added = Vec::new();
    for item in chosen.into_iter().filter(|item| !steps.iter().any(|step| covers(step, item))) {
        let step = format!("{FROM_ANSWER}{}", codex_utils_string::truncate_middle_chars(item, SHOWN_CHARS));
        if !added.contains(&step) {
            added.push(step);
        }
    }
    added
}

fn first_line(row: &str) -> Option<&str> {
    let line = row.trim_start_matches(|first: char| {
        first.is_ascii_digit() || first.is_whitespace() || matches!(first, '-' | '*' | '+' | '.' | ')' | '|')
    }).lines().next()?.trim_end_matches(|last: char| last.is_whitespace() || last == '|');
    (!line.is_empty()).then_some(line)
}

/// The item numbers of a short request that selects by number, in order. Empty when any number in
/// it cannot be one, because then the numbers mean something else.
fn named_numbers(request: &str, items: usize) -> Vec<usize> {
    if request.chars().count() > SELECTION_CHARS {
        return Vec::new();
    }
    let mut numbers = std::collections::BTreeSet::new();
    let mut from = None;
    let mut rest = request;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let between = &rest[..start];
        let end = rest[start..].find(|c: char| !c.is_ascii_digit()).map_or(rest.len(), |length| start + length);
        let glued = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '/' | '\\' | '_' | ':'));
        let after = &rest[end..];
        // Part of a word, a version or a path.
        let inside = glued(between.chars().next_back())
            || after.chars().next().is_some_and(char::is_alphabetic)
            || after.strip_prefix(['.', ':', '/']).is_some_and(|next| next.starts_with(|c: char| c.is_alphanumeric()));
        let Some(number) = rest[start..end].parse::<usize>().ok().filter(|n| (1..=items).contains(n) && !inside) else {
            return Vec::new();
        };
        match from.filter(|_| matches!(between.trim(), "-" | "–" | "to" | "bis")) {
            Some(first) => numbers.extend(first..=number),
            None => { numbers.insert(number); }
        }
        from = Some(number);
        rest = after;
    }
    numbers.into_iter().collect()
}

/// Whether a step is about this item: they share two telling words, or all that the shorter one has.
fn covers(step: &str, item: &str) -> bool {
    let words = |text: &str| text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() > 3)
        .map(str::to_lowercase)
        .collect::<std::collections::HashSet<_>>();
    let (step, item) = (words(step), words(item));
    let shared = step.intersection(&item).count();
    shared >= 2 || (shared == 1 && step.len().min(item.len()) == 1)
}
/// The rows of every top-level list and table.
/// Exclude examples in quotes and fences; a nested list stays with its parent.
fn groups(text: &str) -> Option<Vec<Vec<Range<usize>>>> {
    let mut depth = 0;
    let mut rows = Vec::new();
    let mut groups = Vec::new();
    let mut in_group = false;
    let parser = Parser::new_ext(text, Options::ENABLE_TABLES);
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    in_group = matches!(tag, Tag::List(_) | Tag::Table(_));
                } else if in_group && depth == 1 && matches!(tag, Tag::Item | Tag::TableRow) {
                    text.get(range.clone())?;
                    rows.push(range);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth -= 1;
                if depth == 0 && !rows.is_empty() {
                    groups.push(std::mem::take(&mut rows));
                }
            }
            _ => {}
        }
    }
    Some(groups)
}
