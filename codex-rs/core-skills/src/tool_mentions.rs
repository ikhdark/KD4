//! Shared syntax for skill, plugin, app and MCP mentions.
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use crate::SKILL_CATALOG_LOCATOR_PREFIX;
use codex_plugin::mention_syntax::TOOL_MENTION_SIGIL;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;

pub struct ToolMentions<'a> {
    names: HashSet<&'a str>,
    paths: HashSet<&'a str>,
    pub(crate) plain_names: HashSet<&'a str>,
    linked_paths: HashSet<(&'a str, &'a str)>,
}

impl<'a> ToolMentions<'a> {
    pub fn plain_names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.plain_names.iter().copied()
    }

    pub fn names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.names.iter().copied()
    }

    pub fn paths(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.paths.iter().copied()
    }

    pub fn linked_paths(&self) -> impl Iterator<Item = (&'a str, &'a str)> + '_ {
        self.linked_paths.iter().copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkedToolMention<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMentionKind {
    App,
    Mcp,
    Plugin,
    Skill,
    Other,
}

const APP_PATH_PREFIX: &str = "app://";
const MCP_PATH_PREFIX: &str = "mcp://";
const PLUGIN_PATH_PREFIX: &str = "plugin://";
pub(crate) const SKILL_PATH_PREFIX: &str = "skill://";
const SKILL_FILENAME: &str = "SKILL.md";

pub fn tool_kind_for_path(path: &str) -> ToolMentionKind {
    if path.starts_with(APP_PATH_PREFIX) {
        ToolMentionKind::App
    } else if path.starts_with(MCP_PATH_PREFIX) {
        ToolMentionKind::Mcp
    } else if path.starts_with(PLUGIN_PATH_PREFIX) {
        ToolMentionKind::Plugin
    } else if path.starts_with(SKILL_PATH_PREFIX) || is_catalog_locator(path) || is_skill_filename(path) {
        ToolMentionKind::Skill
    } else {
        ToolMentionKind::Other
    }
}

pub(crate) fn is_catalog_locator(path: &str) -> bool {
    path.starts_with(SKILL_CATALOG_LOCATOR_PREFIX) && !path.starts_with(SKILL_PATH_PREFIX)
}

fn is_skill_filename(path: &str) -> bool {
    let native = Path::new(path);
    let convention = if native.is_absolute() {
        PathConvention::native()
    } else {
        LegacyAppPathString::from_path(native)
            .infer_absolute_path_convention()
            .unwrap_or_else(PathConvention::native)
    };
    convention
        .path_segments(path)
        .next_back()
        .is_some_and(|file_name| file_name.eq_ignore_ascii_case(SKILL_FILENAME))
}

pub fn app_id_from_path(path: &str) -> Option<&str> {
    path.strip_prefix(APP_PATH_PREFIX)
        .filter(|value| !value.is_empty())
}

/// Ignore app/browser targeting parameters when matching the plugin identity.
pub fn plugin_config_name_from_path(path: &str) -> Option<&str> {
    path.strip_prefix(PLUGIN_PATH_PREFIX)
        .map(|value| value.split_once('?').map_or(value, |(identity, _)| identity))
        .filter(|value| !value.is_empty())
}

pub fn normalize_skill_path(path: &str) -> &str {
    path.strip_prefix(SKILL_PATH_PREFIX).unwrap_or(path)
}

/// Extract `$tool-name` mentions from a single text input.
///
/// Supports explicit resource links in the form `[$tool-name](resource path)`. When a
/// resource path is present, it is captured for exact path or owner-locator matching.
/// Only plain mentions are subject to environment-variable filtering.
pub fn extract_tool_mentions(text: &str) -> ToolMentions<'_> {
    extract_tool_mentions_with_sigil(text, TOOL_MENTION_SIGIL)
}

pub fn extract_tool_mentions_with_sigil(text: &str, sigil: char) -> ToolMentions<'_> {
    let text_bytes = text.as_bytes();
    if !text_bytes.contains(&(sigil as u8)) {
        return ToolMentions {
            names: HashSet::new(),
            paths: HashSet::new(),
            plain_names: HashSet::new(),
            linked_paths: HashSet::new(),
        };
    }
    let literal_ranges = markdown_literal_ranges(text);
    let mut literals = literal_ranges.iter().peekable();
    let mut mentioned_names: HashSet<&str> = HashSet::new();
    let mut mentioned_paths: HashSet<&str> = HashSet::new();
    let mut plain_names: HashSet<&str> = HashSet::new();
    let mut linked_paths = HashSet::new();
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
            && let Some(LinkedToolMention {
                name,
                path,
                end: end_index,
            }) = parse_linked_tool_mention_with(text, index, sigil, |path_start| {
                parenthesis_ends
                    .get_or_insert_with(|| matched_parentheses(text_bytes))
                    .get(&path_start)
                    .copied()
            })
        {
            if !matches!(
                tool_kind_for_path(path),
                ToolMentionKind::App | ToolMentionKind::Mcp | ToolMentionKind::Plugin
            ) {
                mentioned_names.insert(name);
            }
            mentioned_paths.insert(path);
            linked_paths.insert((name, path));
            index = end_index;
            continue;
        }

        if byte != sigil as u8 {
            index += 1;
            continue;
        }

        let name_start = index + 1;
        let Some(first_name_byte) = text_bytes.get(name_start) else {
            index += 1;
            continue;
        };
        if !is_mention_name_char(*first_name_byte) {
            index += 1;
            continue;
        }

        let mut name_end = name_start + 1;
        while let Some(next_byte) = text_bytes.get(name_end)
            && is_mention_name_char(*next_byte)
        {
            name_end += 1;
        }

        let name = &text[name_start..name_end];
        if !is_common_env_var(name) {
            mentioned_names.insert(name);
            plain_names.insert(name);
        }
        index = name_end;
    }

    ToolMentions {
        names: mentioned_names,
        paths: mentioned_paths,
        plain_names,
        linked_paths,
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

pub fn parse_linked_tool_mention<'a>(
    text: &'a str,
    start: usize,
    sigil: char,
) -> Option<LinkedToolMention<'a>> {
    parse_linked_tool_mention_with(text, start, sigil, |path_start| {
        let mut depth = 1;
        for (offset, byte) in text.as_bytes()[path_start + 1..].iter().copied().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(path_start + 1 + offset);
                    }
                }
                _ => {}
            }
        }
        None
    })
}

fn parse_linked_tool_mention_with(
    text: &str,
    start: usize,
    sigil: char,
    matching_end: impl FnOnce(usize) -> Option<usize>,
) -> Option<LinkedToolMention<'_>> {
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

    let name = &text[name_start..name_end];
    Some(LinkedToolMention {
        name,
        path,
        end: path_end + 1,
    })
}

pub fn is_common_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "HOME"
            | "USER"
            | "SHELL"
            | "PWD"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "LANG"
            | "TERM"
            | "XDG_CONFIG_HOME"
    )
}

pub fn is_mention_name_char(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b':')
}

pub fn is_mention_name_char_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':')
}
