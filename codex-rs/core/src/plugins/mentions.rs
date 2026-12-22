use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::user_input::UserInput;

use crate::PLUGIN_TEXT_MENTION_SIGIL;

use super::PluginCapabilitySummary;

/// Collect explicit structured or linked `plugin://...` mentions.
pub(crate) fn collect_explicit_plugin_mentions(
    input: &[UserInput],
    plugins: &[PluginCapabilitySummary],
) -> Vec<PluginCapabilitySummary> {
    if plugins.is_empty() {
        return Vec::new();
    }

    let mut mentioned_config_names = HashSet::new();
    let mut collect_path = |path: &str| {
        if let Some(config_name) = plugin_config_name_from_path(path) {
            mentioned_config_names.insert(config_name.to_string());
        }
    };

    for item in input {
        match item {
            UserInput::Text { text, .. } => {
                // Plugin plaintext links use `@`, not the default `$` tool sigil.
                collect_linked_plugins(text, &mut collect_path);
            }
            UserInput::Mention { path, .. } => collect_path(path),
            _ => {}
        }
    }

    if mentioned_config_names.is_empty() {
        return Vec::new();
    }

    let mut mentioned_plugins: Vec<_> = plugins
        .iter()
        .filter(|plugin| mentioned_config_names.contains(plugin.config_name.as_str()))
        .cloned()
        .collect();
    // Canonicalize the model-facing projection, not the execution or UI inventory.
    mentioned_plugins.sort_unstable_by(|left, right| left.config_name.cmp(&right.config_name));
    mentioned_plugins
}

/// Ignore app/browser targeting parameters when matching the plugin identity.
fn plugin_config_name_from_path(path: &str) -> Option<&str> {
    path.strip_prefix("plugin://")
        .map(|value| {
            value
                .split_once('?')
                .map_or(value, |(identity, _)| identity)
        })
        .filter(|value| !value.is_empty())
}

fn collect_linked_plugins(text: &str, mut collect_path: impl FnMut(&str)) {
    let sigil = PLUGIN_TEXT_MENTION_SIGIL;
    let text_bytes = text.as_bytes();
    if !text_bytes.contains(&(sigil as u8)) {
        return;
    }
    let literal_ranges = markdown_literal_ranges(text);
    let mut literals = literal_ranges.iter().peekable();
    // Compute balanced endpoints once, and only when the scanner encounters a
    // plausible link. Failed candidates never walk overlapping path suffixes.
    let mut parenthesis_ends = None;

    let mut index = 0;
    while index < text_bytes.len() {
        while literals.peek().is_some_and(|range| range.end <= index) {
            literals.next();
        }
        if let Some(range) = literals.peek()
            && range.start <= index
        {
            index = range.end;
            continue;
        }
        if text_bytes[index] == b'\\' {
            index += 1;
            if index < text_bytes.len() {
                index += text[index..].chars().next().map_or(0, char::len_utf8);
            }
            continue;
        }
        let byte = text_bytes[index];
        if byte == b'['
            && let Some((path, end_index)) =
                parse_linked_tool_mention_with(text, index, sigil, |path_start| {
                    parenthesis_ends
                        .get_or_insert_with(|| matched_parentheses(text_bytes))
                        .get(&path_start)
                        .copied()
                })
        {
            collect_path(path);
            index = end_index;
            continue;
        }
        index += 1;
    }
}

/// Syntactic Markdown literals are examples, not invocations. Keep offsets into
/// the original text so selection still borrows names and qualified locators.
fn markdown_literal_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    use pulldown_cmark::Event;
    use pulldown_cmark::Tag;

    // CommonMark owns lazy blockquote continuation, nested lists and fences.
    // Its source ranges preserve the exact bytes needed by linked locators.
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (event, range) in pulldown_cmark::Parser::new(text).into_offset_iter() {
        if !matches!(
            event,
            Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_)) | Event::Code(_)
        ) {
            continue;
        }
        if let Some(previous) = ranges.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
        } else {
            ranges.push(range);
        }
    }
    ranges
}

fn matched_parentheses(text: &[u8]) -> HashMap<usize, usize> {
    let mut opens = Vec::new();
    let mut ends = HashMap::new();
    for (index, byte) in text.iter().copied().enumerate() {
        match byte {
            b'(' => opens.push(index),
            b')' => {
                if let Some(open) = opens.pop() {
                    ends.insert(open, index);
                }
            }
            _ => {}
        }
    }
    ends
}

fn parse_linked_tool_mention_with(
    text: &str,
    start: usize,
    sigil: char,
    matching_end: impl FnOnce(usize) -> Option<usize>,
) -> Option<(&str, usize)> {
    let text_bytes = text.as_bytes();
    let sigil_index = start + 1;
    if text_bytes.get(sigil_index) != Some(&(sigil as u8)) {
        return None;
    }

    let name_start = sigil_index + 1;
    let first_name_byte = text_bytes.get(name_start)?;
    if !is_mention_name_char(*first_name_byte) {
        return None;
    }

    let mut name_end = name_start + 1;
    while let Some(next_byte) = text_bytes.get(name_end)
        && is_mention_name_char(*next_byte)
    {
        name_end += 1;
    }

    if text_bytes.get(name_end) != Some(&b']') {
        return None;
    }

    let mut path_start = name_end + 1;
    while let Some(next_byte) = text_bytes.get(path_start)
        && next_byte.is_ascii_whitespace()
    {
        path_start += 1;
    }
    if text_bytes.get(path_start) != Some(&b'(') {
        return None;
    }

    let path_end = matching_end(path_start)?;
    let path = text[path_start + 1..path_end].trim();
    if path.is_empty() {
        return None;
    }

    Some((path, path_end + 1))
}

fn is_mention_name_char(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b':')
}
