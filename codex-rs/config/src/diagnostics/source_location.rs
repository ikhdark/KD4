//! Owns locating a config path or byte span in TOML source text.

use codex_execpolicy::TextPosition;
use codex_execpolicy::TextRange;
use serde_path_to_error::Path as SerdePath;
use serde_path_to_error::Segment as SerdeSegment;
use toml_edit::Document;
use toml_edit::Item;
use toml_edit::Table;
use toml_edit::Value;

pub(super) fn named_feature_for_error(message: &str) -> Option<&str> {
    message
        .strip_prefix("feature `")
        .and_then(|rest| rest.strip_suffix("` must be a boolean"))
        .or_else(|| {
            (message == "network_proxy was removed; refusing to run without the requested network enforcement")
                .then_some("network_proxy")
        })
}

pub(crate) fn text_range_from_span(contents: &str, span: std::ops::Range<usize>) -> TextRange {
    let start = position_for_offset(contents, span.start);
    let end_index = if span.end > span.start {
        span.end - 1
    } else {
        span.end
    };
    let end = position_for_offset(contents, end_index);
    TextRange { start, end }
}

fn position_for_offset(contents: &str, index: usize) -> TextPosition {
    let mut index = index.min(contents.len());
    // An offset inside a UTF-8 scalar points at that scalar's start.
    while !contents.is_char_boundary(index) {
        index -= 1;
    }
    let prefix = &contents[..index];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let column = prefix.rsplit('\n').next().unwrap_or_default().chars().count();
    TextPosition {
        line: line + 1,
        column: column + 1,
    }
}

pub(crate) fn default_range() -> TextRange {
    let position = TextPosition { line: 1, column: 1 };
    TextRange {
        start: position,
        end: position,
    }
}

pub(super) enum TomlNode<'a> {
    Item(&'a Item),
    Table(&'a Table),
    Value(&'a Value),
}

impl TomlNode<'_> {
    pub(super) fn span(&self) -> Option<std::ops::Range<usize>> {
        match self {
            Self::Item(item) => item.span(),
            Self::Table(table) => table.span(),
            Self::Value(value) => value.span(),
        }
    }
}

pub(super) fn span_for_config_error(
    contents: &str,
    path: &SerdePath,
    message: &str,
    native_span: Option<std::ops::Range<usize>>,
) -> Option<std::ops::Range<usize>> {
    let Ok(doc) = contents.parse::<Document<String>>() else {
        return native_span;
    };
    let node = node_for_path(doc.as_item(), path);
    if matches!(path.iter().next_back(), Some(SerdeSegment::Map { key }) if key == "features") {
        if let Some(span) = node.as_ref().and_then(|node| {
            let feature = named_feature_for_error(message)?;
            map_child(node, feature)?.span()
        }) {
            return Some(span);
        }
        // Do not guess which child of a containing table caused an error.
        return native_span.or_else(|| node?.span());
    }
    // An empty Serde path resolves to the entire document, not a better location.
    if path.iter().next().is_none() {
        return native_span;
    }
    node.and_then(|node| node.span()).or(native_span)
}

pub(crate) fn span_for_toml_key_path(
    contents: &str,
    path: &[String],
) -> Option<std::ops::Range<usize>> {
    let doc = contents.parse::<Document<String>>().ok()?;
    let mut node = TomlNode::Item(doc.as_item());
    for (index, segment) in path.iter().enumerate() {
        if index + 1 == path.len() {
            let key_span = match &node {
                TomlNode::Item(item) => item
                    .as_table_like()
                    .and_then(|table| table.get_key_value(segment))
                    .and_then(|(key, _)| key.span()),
                TomlNode::Table(table) => {
                    table.get_key_value(segment).and_then(|(key, _)| key.span())
                }
                TomlNode::Value(Value::InlineTable(table)) => {
                    table.get_key_value(segment).and_then(|(key, _)| key.span())
                }
                _ => None,
            };
            if key_span.is_some() {
                return key_span;
            }
        }

        if let Some(next) = map_child(&node, segment) {
            node = next;
            continue;
        }

        let index = segment.parse::<usize>().ok()?;
        node = seq_child(&node, index)?;
    }

    node.span()
}

fn node_for_path<'a>(item: &'a Item, path: &SerdePath) -> Option<TomlNode<'a>> {
    let segments: Vec<_> = path.iter().collect();
    let mut node = TomlNode::Item(item);
    let mut index = 0;
    while index < segments.len() {
        match &segments[index] {
            SerdeSegment::Map { key } | SerdeSegment::Enum { variant: key } => {
                if let Some(next) = map_child(&node, key) {
                    node = next;
                    index += 1;
                    continue;
                }

                if index + 1 < segments.len() {
                    index += 1;
                    continue;
                }
                return None;
            }
            SerdeSegment::Seq { index: seq_index } => {
                node = seq_child(&node, *seq_index)?;
                index += 1;
            }
            SerdeSegment::Unknown => return None,
        }
    }
    Some(node)
}

pub(super) fn map_child<'a>(node: &TomlNode<'a>, key: &str) -> Option<TomlNode<'a>> {
    match node {
        TomlNode::Item(item) => {
            let table = item.as_table_like()?;
            table.get(key).map(TomlNode::Item)
        }
        TomlNode::Table(table) => table.get(key).map(TomlNode::Item),
        TomlNode::Value(Value::InlineTable(table)) => table.get(key).map(TomlNode::Value),
        _ => None,
    }
}

pub(super) fn seq_child<'a>(node: &TomlNode<'a>, index: usize) -> Option<TomlNode<'a>> {
    match node {
        TomlNode::Item(Item::Value(Value::Array(array))) => array.get(index).map(TomlNode::Value),
        TomlNode::Item(Item::ArrayOfTables(array)) => array.get(index).map(TomlNode::Table),
        TomlNode::Value(Value::Array(array)) => array.get(index).map(TomlNode::Value),
        _ => None,
    }
}
