//! Owns the span-preserving lexical tree of a JSON document.

use std::collections::HashSet;

use serde_json::value::RawValue;

use super::MAX_DEPTH;
use super::MAX_DOCUMENT_BYTES;
use super::MAX_NODES;
use super::bounded_json_error;

pub(super) struct Node {
    pub(super) len: usize,
    pub(super) nodes: usize,
    pub(super) children: Option<Vec<Entry>>,
    pub(super) object: bool,
}

pub(super) struct Entry {
    pub(super) key: Option<String>,
    // Offsets are relative to the parent container's opening delimiter.
    pub(super) start: usize,
    pub(super) value_start: usize,
    pub(super) value: Node,
}

impl Entry {
    pub(super) fn value_end(&self, parent_start: usize) -> usize {
        parent_start + self.value_start + self.value.len
    }
}

pub(super) fn parse(source: &str, depth: usize, node_limit: usize) -> Result<(usize, Node), String> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err("JSON structured editing supports documents up to 8 MiB".into());
    }
    // RawValue validates JSON syntax without normalizing numbers or strings.
    // Walk its delimiters once to capture offsets; only object keys need
    // decoding, to reject duplicate keys with different escape spellings.
    let raw: &RawValue = serde_json::from_str(source).map_err(|error| bounded_json_error(&error))?;
    let text = raw.get();
    let start = text.as_ptr() as usize - source.as_ptr() as usize;
    let mut parser = LexicalParser {
        text,
        cursor: 0,
        remaining_nodes: node_limit,
    };
    let root = parser.node(depth)?;
    Ok((start, root))
}

struct LexicalParser<'a> {
    text: &'a str,
    cursor: usize,
    remaining_nodes: usize,
}

impl LexicalParser<'_> {
    pub(super) fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.cursor).copied()
    }

    pub(super) fn whitespace(&mut self) {
        while matches!(self.byte(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.cursor += 1;
        }
    }

    // Called only on strings whose grammar was checked by RawValue. The
    // skipped byte after a backslash cannot be a string delimiter.
    fn string(&mut self) {
        self.cursor += 1;
        while let Some(byte) = self.byte() {
            self.cursor += 1;
            match byte {
                b'"' => break,
                b'\\' => self.cursor += 1,
                _ => {}
            }
        }
    }

    fn node(&mut self, depth: usize) -> Result<Node, String> {
        // Depth counts enclosing containers. A scalar fits at the limit,
        // but another container (even an empty one) would exceed it.
        if depth > MAX_DEPTH || (depth == MAX_DEPTH && matches!(self.byte(), Some(b'{' | b'['))) {
            return Err(format!("JSON nesting exceeds {MAX_DEPTH} levels"));
        }
        let before = self.remaining_nodes;
        self.remaining_nodes = before
            .checked_sub(1)
            .ok_or_else(|| format!("JSON structured editing supports at most {MAX_NODES} nodes"))?;
        let start = self.cursor;
        let object = self.byte() == Some(b'{');
        let children = match self.byte() {
            Some(b'{' | b'[') => {
                self.cursor += 1;
                let end = if object { b'}' } else { b']' };
                let mut entries = Vec::new();
                let mut keys = HashSet::new();
                self.whitespace();
                while self.byte() != Some(end) {
                    let entry_start = self.cursor;
                    let key = if object {
                        self.string();
                        let key: String = serde_json::from_str(&self.text[entry_start..self.cursor])
                            .map_err(|error| bounded_json_error(&error))?;
                        if !keys.insert(key.clone()) {
                            const KEY_EXCERPT_BYTES: usize = 96;
                            let excerpt = &key[..key.floor_char_boundary(KEY_EXCERPT_BYTES.min(key.len()))];
                            let truncated = if excerpt.len() < key.len() { "…" } else { "" };
                            return Err(format!(
                                "ambiguous duplicate JSON key {excerpt:?}{truncated} ({} decoded bytes) at byte {entry_start} of the JSON value",
                                key.len()
                            ));
                        }
                        self.whitespace();
                        self.cursor += 1; // Colon.
                        self.whitespace();
                        Some(key)
                    } else {
                        None
                    };
                    let value_start = self.cursor;
                    let value = self.node(depth + 1)?;
                    entries.push(Entry {
                        key,
                        start: entry_start - start,
                        value_start: value_start - start,
                        value,
                    });
                    self.whitespace();
                    if self.byte() == Some(b',') {
                        self.cursor += 1;
                        self.whitespace();
                    }
                }
                self.cursor += 1;
                Some(entries)
            }
            Some(b'"') => {
                self.string();
                None
            }
            _ => {
                while self.byte().is_some_and(|byte| {
                    !matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | b',' | b'}' | b']')
                }) {
                    self.cursor += 1;
                }
                None
            }
        };
        Ok(Node {
            len: self.cursor - start,
            nodes: before - self.remaining_nodes,
            children,
            object,
        })
    }
}

pub(super) fn indexed_node<'a>(mut node: &'a Node, path: &[usize]) -> Option<&'a Node> {
    for &index in path {
        node = &node.children.as_ref()?.get(index)?.value;
    }
    Some(node)
}

/// Re-index the subtree touched by this operation. Ancestors keep their
/// existing children and just shift subsequent sibling offsets.
pub(super) fn replace_indexed_node(node: &mut Node, path: &[usize], replacement: Node) -> Option<()> {
    let Some((&index, rest)) = path.split_first() else {
        *node = replacement;
        return Some(());
    };
    let children = node.children.as_mut()?;
    let child = &mut children.get_mut(index)?.value;
    let (old_len, old_nodes) = (child.len, child.nodes);
    replace_indexed_node(child, rest, replacement)?;
    let (new_len, new_nodes) = (child.len, child.nodes);
    node.nodes = node.nodes - old_nodes + new_nodes;
    if old_len != new_len {
        node.len = node.len - old_len + new_len;
        for entry in &mut children[index + 1..] {
            entry.start = entry.start - old_len + new_len;
            entry.value_start = entry.value_start - old_len + new_len;
        }
    }
    Some(())
}
