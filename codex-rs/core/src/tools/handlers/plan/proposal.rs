//! Locate one complete Markdown proposal group in the previous answer.

use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use std::ops::Range;

/// Select by a unique row fragment, not by guessing the meaning of a heading.
/// Exclude examples in quotes and fences; a nested list stays with its parent.
pub(super) fn group(text: &str, item: &str) -> Option<Vec<Range<usize>>> {
    let mut depth = 0;
    let mut rows = Vec::new();
    let mut selected = None;
    let mut matched = false;
    let mut in_group = false;
    let parser = Parser::new_ext(text, Options::ENABLE_TABLES);
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    in_group = matches!(tag, Tag::List(_) | Tag::Table(_));
                } else if in_group && depth == 1 && matches!(tag, Tag::Item | Tag::TableRow) {
                    if text.get(range.clone())?.contains(item) {
                        if matched || selected.is_some() {
                            return None;
                        }
                        matched = true;
                    }
                    rows.push(range);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth -= 1;
                if depth == 0 && in_group {
                    if matched {
                        selected = Some(std::mem::take(&mut rows));
                        matched = false;
                    } else {
                        rows.clear();
                    }
                }
            }
            _ => {}
        }
    }
    selected
}
