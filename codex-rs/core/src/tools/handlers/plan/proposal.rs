//! Locate the complete Markdown proposal groups in the previous answer.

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

const REGISTER_ITEMS: &str = concat!(
    "If the user asked for these items, register them before you start, with one inventory.proposal {user_words, item} call per group. ",
    "Then each item needs its own outcome, and none gets lost in a broader step. If the request is about something else, ignore this.",
);

/// This turn's receipts already pointed to the items.
pub(super) struct PreviousAnswerShown;

/// The items of an answer, when it lists more of them than the plan that follows has steps.
pub(super) fn untracked_items(answer: &str, steps: usize) -> Option<serde_json::Value> {
    let groups = groups(answer)?;
    let listed = groups.iter().filter(|rows| rows.len() >= SMALLEST_GROUP).collect::<Vec<_>>();
    let items = listed.iter().map(|rows| rows.len()).sum::<usize>();
    if !(WORTH_TRACKING..=MOST_ITEMS).contains(&items) || items <= steps {
        return None;
    }
    let named = listed.into_iter()
        .filter_map(|rows| {
            let item = rows.iter().find_map(|row| fragment(answer, &groups, answer.get(row.clone())?))?;
            Some(serde_json::json!({"items": rows.len(), "item": item}))
        })
        .collect::<Vec<_>>();
    (!named.is_empty()).then(|| serde_json::json!({"items": items, "groups": named, "next": REGISTER_ITEMS}))
}

/// The shortest readable start of a row that names it alone.
fn fragment(answer: &str, groups: &[Vec<Range<usize>>], row: &str) -> Option<String> {
    let line = row.trim_start_matches(|first: char| {
        first.is_ascii_digit() || first.is_whitespace() || matches!(first, '-' | '*' | '+' | '.' | ')' | '|')
    }).lines().next()?.trim_end();
    [32, 64, 128].into_iter()
        .map(|length| line.char_indices().nth(length).map_or(line, |(end, _)| line[..end].trim_end()))
        .find(|start| !start.is_empty() && named_by(answer, groups, start).is_some())
        .map(str::to_owned)
}

/// Select by a unique row fragment, not by guessing the meaning of a heading.
pub(super) fn group(text: &str, item: &str) -> Option<Vec<Range<usize>>> {
    let groups = groups(text)?;
    named_by(text, &groups, item).cloned()
}

/// The group with the only row that contains this text.
fn named_by<'a>(text: &str, groups: &'a [Vec<Range<usize>>], item: &str) -> Option<&'a Vec<Range<usize>>> {
    let mut named = groups.iter().flat_map(|rows| {
        rows.iter().filter(|row| text.get((*row).clone()).is_some_and(|row| row.contains(item))).map(move |_| rows)
    });
    named.next().filter(|_| named.next().is_none())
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
