use std::borrow::Cow;

use serde_json::Value;

use crate::{
    path::{JsonPointerNode, JsonPointerSegment},
    resource::unescape_segment,
};

/// Decode once before classifying the fragment and splitting pointer tokens.
pub(crate) fn decode_fragment(fragment: &str) -> Result<Cow<'_, str>, crate::Error> {
    percent_encoding::percent_decode_str(fragment)
        .decode_utf8()
        .map_err(|err| crate::Error::invalid_percent_encoding(fragment, err))
}

pub(crate) fn valid_escapes(segment: &str) -> bool {
    segment.split('~').skip(1).all(|tail| tail.starts_with(['0', '1']))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedPointer {
    pub(crate) segments: Vec<ParsedPointerSegment>,
}

impl ParsedPointer {
    pub(crate) fn from_json_pointer(pointer: &str) -> Option<Self> {
        if pointer.is_empty() {
            return Some(Self::default());
        }
        if !pointer.starts_with('/') {
            return None;
        }

        let mut segments = Vec::new();
        for segment in pointer.split('/').skip(1) {
            if !valid_escapes(segment) {
                return None;
            }
            let token = unescape_segment(segment);
            if let Some(index) = parse_index(&token) {
                segments.push(ParsedPointerSegment::Index(index));
            } else {
                segments.push(ParsedPointerSegment::Key(
                    token.into_owned().into_boxed_str(),
                ));
            }
        }
        Some(Self { segments })
    }

    pub(crate) fn from_pointer_node(path: &JsonPointerNode<'_, '_>) -> Self {
        let mut segments = Vec::new();
        let mut head = path;

        while let Some(parent) = head.parent() {
            segments.push(match head.segment() {
                JsonPointerSegment::Key(key) => ParsedPointerSegment::Key(key.as_ref().into()),
                JsonPointerSegment::Index(idx) => ParsedPointerSegment::Index(*idx),
            });
            head = parent;
        }

        segments.reverse();
        Self { segments }
    }

    pub(crate) fn lookup<'a>(&self, document: &'a Value) -> Option<&'a Value> {
        self.segments
            .iter()
            .try_fold(document, |target, token| token.lookup(target))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ParsedPointerSegment {
    Key(Box<str>),
    Index(usize),
}

impl ParsedPointerSegment {
    pub(crate) fn lookup<'a>(&self, target: &'a Value) -> Option<&'a Value> {
        match self {
            Self::Key(key) => target.as_object()?.get(key.as_ref()),
            // A numeric token is an index only in an array. In an object
            // its canonical spelling is the property name.
            Self::Index(index) => match target {
                Value::Array(list) => list.get(*index),
                Value::Object(map) => map.get(&index.to_string()),
                _ => None,
            },
        }
    }
}

/// Look up a value by a JSON Pointer.
///
/// **NOTE**: A slightly faster version of pointer resolution based on `Value::pointer` from `serde_json`.
#[must_use]
pub fn pointer<'a>(document: &'a Value, pointer: &str) -> Option<&'a Value> {
    walk_pointer(document, pointer, |_| {})
}

pub(crate) fn walk_pointer<'a>(
    document: &'a Value,
    pointer: &str,
    mut visit: impl FnMut(&'a Value),
) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(document);
    }
    if !pointer.starts_with('/') {
        return None;
    }
    pointer.split('/').skip(1).try_fold(document, |target, segment| {
        if !valid_escapes(segment) {
            return None;
        }
        let token = unescape_segment(segment);
        let next = match target {
            Value::Object(map) => map.get(&*token),
            Value::Array(list) => parse_index(&token).and_then(|x| list.get(x)),
            _ => None,
        }?;
        visit(next);
        Some(next)
    })
}

// Taken from `serde_json`.
#[must_use]
pub fn parse_index(s: &str) -> Option<usize> {
    if s.starts_with('+') || (s.starts_with('0') && s.len() != 1) {
        return None;
    }
    s.parse().ok()
}
