//! Exact bounded-span selection; preflight and conditional publication remain
//! with the existing patch owner, rather than a separate editing tool.
use crate::ApplyPatchError;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::UpdateLineKind;
use crate::json_edit::bounded_json_error;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;

const EXACT: &str = "codex-anchor-exact";

pub(crate) fn is_exact_chunk(chunk: &UpdateFileChunk) -> bool {
    chunk.change_context.as_deref().is_some_and(|context| {
        context == EXACT || context.starts_with("codex-anchor-exact ")
    })
}

pub(crate) fn is_anchor_chunk(chunk: &UpdateFileChunk) -> bool {
    is_exact_chunk(chunk) || chunk
        .change_context
        .as_deref()
        .is_some_and(|context| context == "codex-anchor" || context.starts_with("codex-anchor "))
}

pub(crate) fn edit<'a>(
    path: &PathUri,
    source: &str,
    current_sha256: impl FnOnce() -> &'a str,
    chunks: &[UpdateFileChunk],
    materialize: bool,
) -> Result<Option<String>, ApplyPatchError> {
    let exact = chunks.iter().any(is_exact_chunk);
    let form = if exact { EXACT } else { "codex-anchor" };
    let invalid = |message: &str| {
        ApplyPatchError::ComputeReplacements(format!(
            "Invalid {form} in {}: {message}",
            path.inferred_native_path_string()
        ))
    };
    let [chunk] = chunks else {
        return Err(invalid(&format!(
            "use exactly one {form} chunk per file; do not mix with other chunks",
        )));
    };
    if exact {
        if chunk.change_context.as_deref() != Some(EXACT) {
            return Err(invalid("expected @@ codex-anchor-exact with no arguments"));
        }
    } else {
        let hash = chunk
            .change_context
            .as_deref()
            .and_then(|context| context.strip_prefix("codex-anchor sha256:"))
            .ok_or_else(|| invalid(&format!("expected @@ codex-anchor {}", SourceHashRef::FORM)))?;
        let hash = SourceHashRef::parse(hash).map_err(|error| invalid(&error.to_string()))?;
        let current = current_sha256();
        if !hash.matches(current) {
            return Err(ApplyPatchError::RevisionGuardMismatch(format!(
                "codex-anchor revision guard failed for {}: expected {hash}, current {current}. Re-read and reconcile before submitting a fresh patch.",
                path.inferred_native_path_string()
            )));
        }
    }
    let fields = if exact {
        "before, expected, after, and replacement"
    } else {
        "before, after, and replacement"
    };
    if !chunk.old_lines.is_empty()
        || chunk.new_lines.len() != 1
        || !chunk.new_lines[0].trim_start().starts_with('{')
        || chunk.is_end_of_file
        || chunk
            .line_kinds
            .iter()
            .any(|kind| *kind != UpdateLineKind::Add)
    {
        return Err(invalid(&format!(
            "expected one + line containing a JSON object with {fields} strings"
        )));
    }
    let bad_fields = |error| {
        invalid(&format!(
            "expected a JSON object with only {fields} strings: {}",
            bounded_json_error(&error)
        ))
    };
    let (edit, expected) = if exact {
        let ExactAnchorReplacement { before, expected, after, replacement } =
            serde_json::from_str(&chunk.new_lines[0]).map_err(bad_fields)?;
        if expected.is_empty() {
            return Err(invalid("expected interior must be nonempty"));
        }
        (AnchorReplacement { before, after, replacement }, Some(expected))
    } else {
        (serde_json::from_str(&chunk.new_lines[0]).map_err(bad_fields)?, None)
    };
    let site_conflict = |message: &str| {
        if exact {
            ApplyPatchError::RevisionGuardMismatch(format!(
                "{EXACT} target guard failed for {}: {message}",
                path.inferred_native_path_string()
            ))
        } else {
            invalid(message)
        }
    };
    if edit.before.is_empty() || edit.after.is_empty() {
        return Err(invalid("before and after anchors must be nonempty"));
    }
    let unique = |anchor: &str, name: &str| -> Result<usize, ApplyPatchError> {
        let start = source
            .find(anchor)
            .ok_or_else(|| site_conflict(&format!("{name} anchor is missing")))?;
        // Unlike non-overlapping match iteration, first/last comparison also
        // rejects overlapping duplicates (for example, "aa" in "aaa").
        if source.rfind(anchor) != Some(start) {
            return Err(site_conflict(&format!("{name} anchor is ambiguous")));
        }
        Ok(start)
    };
    let start = unique(&edit.before, "before")? + edit.before.len();
    let end = unique(&edit.after, "after")?;
    if start > end {
        return Err(site_conflict(
            "anchors are reversed or overlapping; before must end at or before after starts",
        ));
    }
    if expected.as_deref().is_some_and(|expected| source.get(start..end) != Some(expected)) {
        return Err(site_conflict("bytes between the anchors no longer match the expected interior"));
    }
    // Retain both anchors and every other byte outside the selected interior,
    // including BOM, mixed line endings and the final-newline state.
    Ok(materialize.then(|| {
        let mut result = source.to_owned();
        result.replace_range(start..end, &edit.replacement);
        result
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnchorReplacement {
    before: String,
    after: String,
    replacement: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExactAnchorReplacement {
    before: String,
    expected: String,
    after: String,
    replacement: String,
}
