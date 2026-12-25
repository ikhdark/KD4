//! Revision-bound JSON edits. Only changed lexical spans are serialized; the
//! surrounding document never passes through a Value round trip.
mod lexical_tree;

use std::borrow::Cow;
use std::fmt;
use std::fmt::Write as _;
use std::ops::Range;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::ApplyPatchError;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::UpdateLineKind;
use crate::parser::CHANGE_CONTEXT_MARKER;
use crate::parser::JSON_FORM;
use crate::parser::form_arguments;
use codex_utils_path_uri::PathUri;
use lexical_tree::Node;
use lexical_tree::indexed_node;
use lexical_tree::parse;
use lexical_tree::replace_indexed_node;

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
        .is_some_and(|context| context == JSON_FORM || form_arguments(context, JSON_FORM).is_some())
}

const ONE_JSON_CHUNK: &str = "use exactly one codex-json chunk; do not mix JSON and textual chunks";

fn json_source_changed(path: impl std::fmt::Display, current: &str) -> String {
    format!("{path}: codex-json source hash changed (current sha256:{current}); re-read and reconcile before editing")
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
        return Err(invalid(ONE_JSON_CHUNK.into()));
    };
    let hash = chunk
        .change_context
        .as_deref()
        .and_then(|context| form_arguments(context, JSON_FORM)?.strip_prefix(SourceHashRef::SCHEME))
        .ok_or_else(|| invalid(format!("expected {CHANGE_CONTEXT_MARKER}{JSON_FORM} {}", SourceHashRef::FORM)))?;
    let hash = SourceHashRef::parse(hash).map_err(|error| invalid(format!("{JSON_FORM}: {error}")))?;
    if !hash.matches(current) {
        return Err(ApplyPatchError::RevisionGuardMismatch(json_source_changed(path.inferred_native_path_string(), current)));
    }
    apply_operations(source, chunk, newline).map_err(invalid)
}

const EDIT_INDEX_UNAVAILABLE: &str = "JSON edit index unavailable";

fn invalid_operations(error: String) -> String {
    format!("invalid JSON operations: {error}")
}

fn invalid_document(error: String) -> String {
    format!("invalid JSON document: {error}")
}

fn invalid_candidate(error: String) -> String {
    format!("invalid JSON candidate: {error}")
}

fn document_too_large() -> String {
    format!("JSON structured editing supports documents up to {} MiB", MAX_DOCUMENT_BYTES / (1024 * 1024))
}

fn edit_work_exceeded() -> String {
    format!(
        "codex-json edits exceed the {} MiB aggregate document-work limit",
        MAX_EDIT_WORK_BYTES / (1024 * 1024),
    )
}

const JSON_CHUNK_FORM: &str = "codex-json requires only + lines containing a nonempty JSON operation array";
const JSON_OPERATION_ARRAY_REQUIRED: &str = "codex-json requires a JSON operation array";
const JSON_OPERATIONS_MUST_BE_OBJECTS: &str = "codex-json operations must be JSON objects";
const JSON_OPERATION_NAMES_MUST_BE_STRINGS: &str = "codex-json operation names must be strings";
const JSON_OPERATIONS_REQUIRED: &str = "codex-json operation array must not be empty";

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
            JSON_CHUNK_FORM.into(),
        );
    }
    let payload = chunk.new_lines.join(newline);
    let (_, operations_tree) =
        parse(&payload, 0, MAX_NODES).map_err(invalid_operations)?;
    // Serde also accepts positional arrays for derived structs. Only
    // named operation objects are part of the structured patch grammar.
    let Some(entries) = operations_tree.children.as_ref().filter(|_| !operations_tree.object) else {
        return Err(JSON_OPERATION_ARRAY_REQUIRED.into());
    };
    if entries.len() > MAX_OPERATIONS {
        return Err(format!("codex-json supports at most {MAX_OPERATIONS} operations"));
    }
    if entries.iter().any(|entry| !entry.value.object) {
        return Err(JSON_OPERATIONS_MUST_BE_OBJECTS.into());
    }
    // Serde's externally tagged enum representation also accepts
    // {"add":null}; an operation name must instead be a string.
    if entries.iter().any(|entry| {
        entry.value.children.iter().flatten().any(|member| {
            member.key.as_deref() == Some("op") && member.value.object
        })
    }) {
        return Err(JSON_OPERATION_NAMES_MUST_BE_STRINGS.into());
    }
    drop(operations_tree);
    let operations: Vec<Operation> = serde_json::from_str(&payload)
        .map_err(|error| invalid_operations(bounded_json_error(&error)))?;
    if operations.is_empty() {
        return Err(JSON_OPERATIONS_REQUIRED.into());
    }

    let (root_start, mut root) =
        parse(source, 0, MAX_NODES).map_err(invalid_document)?;
    let mut result = source.to_owned();
    let mut remaining_work = MAX_EDIT_WORK_BYTES;
    for (index, operation) in operations.iter().enumerate() {
        let edit = edit(&result, root_start, &root, operation)
            .map_err(|error| format!("JSON operation {}: {error}", index + 1))?;
        let new_len = result.len() - edit.range.len() + edit.replacement.len();
        if new_len > MAX_DOCUMENT_BYTES {
            return Err(invalid_candidate(document_too_large()));
        }
        // Conservatively charge a document-sized unit for the string edit,
        // pointer search, sibling offset updates, and parsing a dirty subtree.
        remaining_work = remaining_work
            .checked_sub(result.len().max(new_len))
            .ok_or_else(edit_work_exceeded)?;
        let new_end = edit.subtree.end - edit.range.len() + edit.replacement.len();
        let previous = indexed_node(&root, &edit.path).ok_or(EDIT_INDEX_UNAVAILABLE)?;
        let unaffected_nodes = root.nodes - previous.nodes;
        result.replace_range(edit.range, &edit.replacement);
        let (_, replacement) = parse(
            &result[edit.subtree.start..new_end],
            edit.path.len(),
            MAX_NODES - unaffected_nodes,
        )
        .map_err(|error| {
            if index + 1 == operations.len() {
                invalid_candidate(error)
            } else {
                invalid_document(error)
            }
        })?;
        replace_indexed_node(&mut root, &edit.path, replacement)
            .ok_or(EDIT_INDEX_UNAVAILABLE)?;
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

const POINTER_FORM: &str = "JSON pointer must be empty or start with /";

fn pointer(path: &str) -> Result<Vec<Cow<'_, str>>, String> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let path = path
        .strip_prefix('/')
        .ok_or(POINTER_FORM)?;
    // Count at most one component beyond the deepest possible target before
    // allocating decoded tokens. Escaped slashes are not component separators.
    let tokens: Vec<_> = path.split('/').take(MAX_DEPTH + 1).collect();
    if tokens.len() > MAX_DEPTH {
        return Err(format!("JSON pointer nesting exceeds {MAX_DEPTH} levels"));
    }
    tokens.into_iter().map(decode_pointer_token).collect()
}

const POINTER_ESCAPES: &str = "invalid JSON pointer escape; use ~0 or ~1";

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
                _ => return Err(POINTER_ESCAPES.into()),
            }
        } else {
            ch
        });
    }
    Ok(Cow::Owned(decoded))
}

const ARRAY_INDEX_FORM: &str = "array index must be canonical unsigned decimal (or - for add)";

fn array_index(token: &str, len: usize, add: bool) -> Result<usize, String> {
    if add && token == "-" {
        return Ok(len);
    }
    if token.is_empty()
        || (token.len() > 1 && token.starts_with('0'))
        || !token.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ARRAY_INDEX_FORM.into());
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

const REMOVE_TAKES_NO_VALUE: &str = "remove must omit value";
const ADD_AND_REPLACE_NEED_VALUE: &str = "add and replace require value (which may be null)";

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
        (OperationKind::Remove, Some(_)) => return Err(REMOVE_TAKES_NO_VALUE.into()),
        _ => return Err(ADD_AND_REPLACE_NEED_VALUE.into()),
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
