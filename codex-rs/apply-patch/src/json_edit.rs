//! Revision-bound JSON edits. Only changed lexical spans are serialized; the
//! surrounding document never passes through a Value round trip.
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;
use std::ops::Range;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::ApplyPatchError;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::UpdateLineKind;
use codex_utils_path_uri::PathUri;

// Match the whole-source read_file snapshot limit and bound lexical-tree memory.
const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 128;
const MAX_ERROR_REASON_CHARS: usize = 200;
const MAX_NODES: usize = 256 * 1024;
const MAX_OPERATIONS: usize = 1024;
// Each edit may scan or shift much more text than it replaces.
const MAX_EDIT_WORK_BYTES: usize = 256 * 1024 * 1024;

/// Retain the actionable location without echoing an unbounded type or field.
pub(crate) fn bounded_json_error(error: &serde_json::Error) -> String {
    struct Reason {
        text: String,
        remaining_chars: usize,
    }

    impl fmt::Write for Reason {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let mut chars = text.char_indices();
            if let Some((end, _)) = chars.nth(self.remaining_chars) {
                self.text.push_str(&text[..end]);
                return Err(fmt::Error);
            }
            self.remaining_chars -= text.chars().count();
            self.text.push_str(text);
            Ok(())
        }
    }

    let location = format!(" at line {} column {}", error.line(), error.column());
    let mut reason = Reason {
        text: String::new(),
        remaining_chars: MAX_ERROR_REASON_CHARS + location.len(),
    };
    if write!(reason, "{error}").is_ok() && reason.text.ends_with(&location) {
        reason.text.truncate(reason.text.len() - location.len());
    }
    if let Some((end, _)) = reason.text.char_indices().nth(MAX_ERROR_REASON_CHARS) {
        reason.text.truncate(end);
        reason.text.push('…');
    }
    reason.text.push_str(&location);
    reason.text
}

pub(crate) fn is_json_chunk(chunk: &UpdateFileChunk) -> bool {
    chunk
        .change_context
        .as_deref()
        .is_some_and(|context| context == "codex-json" || context.starts_with("codex-json "))
}

pub(crate) fn apply(
    path: &PathUri,
    source: &str,
    current: &str,
    chunks: &[UpdateFileChunk],
    newline: &str,
) -> Result<String, ApplyPatchError> {
    let invalid = |message: String| {
        ApplyPatchError::ComputeReplacements(format!(
            "{}: {message}", path.inferred_native_path_string(),
        ))
    };
    let [chunk] = chunks else {
        return Err(invalid("use exactly one codex-json chunk; do not mix JSON and textual chunks".into()));
    };
    let hash = chunk
        .change_context
        .as_deref()
        .and_then(|context| context.strip_prefix("codex-json sha256:"))
        .ok_or_else(|| invalid(format!("expected @@ codex-json {}", SourceHashRef::FORM)))?;
    let hash = SourceHashRef::parse(hash).map_err(|error| invalid(format!("codex-json: {error}")))?;
    if !hash.matches(current) {
        return Err(ApplyPatchError::RevisionGuardMismatch(format!(
            "{}: codex-json source hash changed (current sha256:{current}); re-read and reconcile before editing",
            path.inferred_native_path_string(),
        )));
    }
    apply_operations(source, chunk, newline).map_err(invalid)
}

fn apply_operations(source: &str, chunk: &UpdateFileChunk, newline: &str) -> Result<String, String> {
    if !chunk.old_lines.is_empty()
        || chunk.is_end_of_file
        || chunk.new_lines.is_empty()
        || chunk
            .line_kinds
            .iter()
            .any(|kind| *kind != UpdateLineKind::Add)
    {
        return Err(
            "codex-json requires only + lines containing a nonempty JSON operation array".into(),
        );
    }
    let payload = chunk.new_lines.join(newline);
    let (_, operations_tree) =
        parse(&payload, 0, MAX_NODES).map_err(|error| format!("invalid JSON operations: {error}"))?;
    // Serde also accepts positional arrays for derived structs. Only
    // named operation objects are part of the structured patch grammar.
    let Some(entries) = operations_tree.children.as_ref().filter(|_| !operations_tree.object) else {
        return Err("codex-json requires a JSON operation array".into());
    };
    if entries.len() > MAX_OPERATIONS {
        return Err(format!("codex-json supports at most {MAX_OPERATIONS} operations"));
    }
    if entries.iter().any(|entry| !entry.value.object) {
        return Err("codex-json operations must be JSON objects".into());
    }
    // Serde's externally tagged enum representation also accepts
    // {"add":null}; an operation name must instead be a string.
    if entries.iter().any(|entry| {
        entry.value.children.iter().flatten().any(|member| {
            member.key.as_deref() == Some("op") && member.value.object
        })
    }) {
        return Err("codex-json operation names must be strings".into());
    }
    drop(operations_tree);
    let operations: Vec<Operation> = serde_json::from_str(&payload)
        .map_err(|error| format!("invalid JSON operations: {}", bounded_json_error(&error)))?;
    if operations.is_empty() {
        return Err("codex-json operation array must not be empty".into());
    }

    let (root_start, mut root) =
        parse(source, 0, MAX_NODES).map_err(|error| format!("invalid JSON document: {error}"))?;
    let mut result = source.to_owned();
    let mut remaining_work = MAX_EDIT_WORK_BYTES;
    for (index, operation) in operations.iter().enumerate() {
        let edit = edit(&result, root_start, &root, operation)
            .map_err(|error| format!("JSON operation {}: {error}", index + 1))?;
        let new_len = result.len() - edit.range.len() + edit.replacement.len();
        if new_len > MAX_DOCUMENT_BYTES {
            return Err("invalid JSON candidate: JSON structured editing supports documents up to 8 MiB".into());
        }
        // Conservatively charge a document-sized unit for the string edit,
        // pointer search, sibling offset updates, and parsing a dirty subtree.
        remaining_work = remaining_work
            .checked_sub(result.len().max(new_len))
            .ok_or("codex-json edits exceed the 256 MiB aggregate document-work limit")?;
        let new_end = edit.subtree.end - edit.range.len() + edit.replacement.len();
        let previous = indexed_node(&root, &edit.path).ok_or("JSON edit index unavailable")?;
        let unaffected_nodes = root.nodes - previous.nodes;
        result.replace_range(edit.range, &edit.replacement);
        let (_, replacement) = parse(
            &result[edit.subtree.start..new_end],
            edit.path.len(),
            MAX_NODES - unaffected_nodes,
        )
        .map_err(|error| {
            if index + 1 == operations.len() {
                format!("invalid JSON candidate: {error}")
            } else {
                format!("invalid JSON document: {error}")
            }
        })?;
        replace_indexed_node(&mut root, &edit.path, replacement)
            .ok_or("JSON edit index unavailable")?;
    }
    // The original tree and every re-indexed subtree were checked for decoded
    // duplicate keys; verify the complete final document's JSON framing too.
    serde_json::from_str::<&RawValue>(&result)
        .map_err(|error| format!("invalid JSON candidate: {}", bounded_json_error(&error)))?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    op: OperationKind,
    path: String,
    #[serde(default, deserialize_with = "present_value")]
    value: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum OperationKind {
    Add,
    Replace,
    Remove,
}

// Deserialize directly from JSON rather than an internally tagged enum's
// buffered Content, which cannot retain RawValue. Explicit null is a value,
// not a missing field.
fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(deserializer).map(Some)
}

struct Node {
    len: usize,
    nodes: usize,
    children: Option<Vec<Entry>>,
    object: bool,
}

struct Entry {
    key: Option<String>,
    // Offsets are relative to the parent container's opening delimiter.
    start: usize,
    value_start: usize,
    value: Node,
}

impl Entry {
    fn value_end(&self, parent_start: usize) -> usize {
        parent_start + self.value_start + self.value.len
    }
}

fn parse(source: &str, depth: usize, node_limit: usize) -> Result<(usize, Node), String> {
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
    fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.cursor).copied()
    }

    fn whitespace(&mut self) {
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

fn indexed_node<'a>(mut node: &'a Node, path: &[usize]) -> Option<&'a Node> {
    for &index in path {
        node = &node.children.as_ref()?.get(index)?.value;
    }
    Some(node)
}

/// Re-index the subtree touched by this operation. Ancestors keep their
/// existing children and just shift subsequent sibling offsets.
fn replace_indexed_node(node: &mut Node, path: &[usize], replacement: Node) -> Option<()> {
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

fn pointer(path: &str) -> Result<Vec<Cow<'_, str>>, String> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let path = path
        .strip_prefix('/')
        .ok_or("JSON pointer must be empty or start with /")?;
    // Count at most one component beyond the deepest possible target before
    // allocating decoded tokens. Escaped slashes are not component separators.
    let tokens: Vec<_> = path.split('/').take(MAX_DEPTH + 1).collect();
    if tokens.len() > MAX_DEPTH {
        return Err(format!("JSON pointer nesting exceeds {MAX_DEPTH} levels"));
    }
    tokens.into_iter().map(decode_pointer_token).collect()
}

fn decode_pointer_token(token: &str) -> Result<Cow<'_, str>, String> {
    if !token.contains('~') {
        return Ok(Cow::Borrowed(token));
    }
    let mut decoded = String::new();
    let mut chars = token.chars();
    while let Some(ch) = chars.next() {
        decoded.push(if ch == '~' {
            match chars.next() {
                Some('0') => '~',
                Some('1') => '/',
                _ => return Err("invalid JSON pointer escape; use ~0 or ~1".into()),
            }
        } else {
            ch
        });
    }
    Ok(Cow::Owned(decoded))
}

fn array_index(token: &str, len: usize, add: bool) -> Result<usize, String> {
    if add && token == "-" {
        return Ok(len);
    }
    if token.is_empty()
        || (token.len() > 1 && token.starts_with('0'))
        || !token.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("array index must be canonical unsigned decimal (or - for add)".into());
    }
    let index: usize = token.parse().map_err(|_| "array index is too large")?;
    if index > len || (!add && index == len) {
        return Err("array index is out of bounds".into());
    }
    Ok(index)
}

struct Edit {
    range: Range<usize>,
    replacement: String,
    // Address of the node whose contents changed (not necessarily the
    // pointer target, e.g. the surviving parent of a removal).
    path: Vec<usize>,
    subtree: Range<usize>,
}

fn edit(
    source: &str,
    root_start: usize,
    root: &Node,
    operation: &Operation,
) -> Result<Edit, String> {
    let (replacement, add) = match (&operation.op, operation.value.as_deref()) {
        (OperationKind::Add, Some(value)) => (Some(value.get()), true),
        (OperationKind::Replace, Some(value)) => (Some(value.get()), false),
        (OperationKind::Remove, None) => (None, false),
        (OperationKind::Remove, Some(_)) => return Err("remove must omit value".into()),
        _ => return Err("add and replace require value (which may be null)".into()),
    };
    let tokens = pointer(&operation.path)?;
    let Some((last, parents)) = tokens.split_last() else {
        return replacement
            .map(|value| {
                let range = root_start..root_start + root.len;
                Edit {
                    subtree: range.clone(),
                    range,
                    replacement: value.to_owned(),
                    path: Vec::new(),
                }
            })
            .ok_or_else(|| "removing the document root would not leave a JSON document".into());
    };
    let mut parent = root;
    let mut parent_start = root_start;
    let mut path = Vec::new();
    for token in parents {
        let children = parent
            .children
            .as_ref()
            .ok_or("pointer traverses a scalar")?;
        let index = if parent.object {
            children
                .iter()
                .position(|entry| entry.key.as_deref() == Some(token.as_ref()))
                .ok_or("JSON pointer parent does not exist")?
        } else {
            array_index(token, children.len(), false)?
        };
        let entry = &children[index];
        path.push(index);
        parent_start += entry.value_start;
        parent = &entry.value;
    }
    let children = parent
        .children
        .as_ref()
        .ok_or("pointer parent is a scalar")?;
    let index = if parent.object {
        children
            .iter()
            .position(|entry| entry.key.as_deref() == Some(last.as_ref()))
    } else {
        Some(array_index(last, children.len(), add)?)
    };
    let parent_end = parent_start + parent.len;
    let in_parent = |range, replacement| Edit {
        range,
        replacement,
        path,
        subtree: parent_start..parent_end,
    };
    if let Some(index) = index.filter(|index| *index < children.len()) {
        if !add || parent.object {
            let entry = &children[index];
            return match replacement {
                Some(value) => {
                    let range = parent_start + entry.value_start..entry.value_end(parent_start);
                    let mut edit = in_parent(range.clone(), value.to_owned());
                    edit.path.push(index);
                    edit.subtree = range;
                    Ok(edit)
                }
                None => {
                    // Remove this member's leading trivia, not its successor's
                    // indentation. Last members consume the preceding comma.
                    let entry_start = parent_start + entry.start;
                    let entry_end = entry.value_end(parent_start);
                    let range = if let Some(next) = children.get(index + 1) {
                        let start = if index == 0 {
                            parent_start + 1
                        } else {
                            separator_end(
                                source,
                                children[index - 1].value_end(parent_start),
                                entry_start,
                            )?
                        };
                        start..separator_end(source, entry_end, parent_start + next.start)?
                    } else if index > 0 {
                        separator_end(
                            source,
                            children[index - 1].value_end(parent_start),
                            entry_start,
                        )? - 1..entry_end
                    } else {
                        entry_start..entry_end
                    };
                    Ok(in_parent(range, String::new()))
                }
            };
        }
    } else if !add {
        return Err("JSON pointer target does not exist".into());
    }
    let value = replacement.ok_or("add requires a value")?;
    let member = if parent.object {
        let colon = children
            .first()
            .map(|entry| {
                let prefix = &source[parent_start + entry.start..parent_start + entry.value_start];
                &prefix[prefix.rfind(':').unwrap_or(prefix.len())..]
            })
            .unwrap_or(": ");
        format!(
            "{}{colon}{value}",
            serde_json::to_string(last.as_ref()).map_err(|error| bounded_json_error(&error))?
        )
    } else {
        value.to_owned()
    };
    let index = index.unwrap_or(children.len());
    if children.is_empty() {
        let inner = &source[parent_start + 1..parent_end - 1];
        // Existing closing whitespace is untouched; use it to lay out the new
        // first member, adding one indent level only for multiline containers.
        if inner.contains('\n') {
            return Ok(in_parent(
                parent_start + 1..parent_start + 1,
                format!("{inner}{}{member}", indent_unit(source)),
            ));
        }
        let end = parent_end - 1;
        return Ok(in_parent(end..end, format!("{member}{inner}")));
    }
    let sibling = index.min(children.len() - 1);
    let separator_start = if sibling == 0 {
        parent_start + 1
    } else {
        separator_end(
            source,
            children[sibling - 1].value_end(parent_start),
            parent_start + children[sibling].start,
        )?
    };
    let whitespace = &source[separator_start..parent_start + children[sibling].start];
    if index < children.len() {
        let start = parent_start + children[index].start;
        Ok(in_parent(start..start, format!("{member},{whitespace}")))
    } else {
        let end = children[children.len() - 1].value_end(parent_start);
        Ok(in_parent(end..end, format!(",{whitespace}{member}")))
    }
}

fn separator_end(source: &str, left: usize, right: usize) -> Result<usize, String> {
    source[left..right]
        .find(',')
        .map(|offset| left + offset + 1)
        .ok_or_else(|| "JSON separator unavailable".into())
}

fn indent_unit(source: &str) -> &str {
    source
        .lines()
        .find_map(|line| {
            let length = line.len() - line.trim_start_matches([' ', '\t']).len();
            (length > 0).then_some(&line[..length])
        })
        .unwrap_or("  ")
}
