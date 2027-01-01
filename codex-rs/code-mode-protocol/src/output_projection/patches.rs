use serde_json::Value;

use super::compact_failed_action_echoes;
use crate::PatchChangeKind;
use crate::output_projection::encoded_json_len;
use serde_json::Map;
use serde_json::json;

// Texts the apply-patch crate writes. Neither crate depends on the other, so a change there needs one here.
const INVALID_REPLACE_OPENING: &str = "Invalid codex-replace in ";
const INVALID_REPLACE_REASON: &str =
    ": every chunk must be count-guarded; do not mix with line hunks";
const PATCH_EXCERPT_OPENING: &str = "\nExpected patch excerpt (bounded;";
const COMMITTED_SUMMARY_HEADER: &str = "Success. Updated the following files:\n";

/// Starts the text of a patch refused before any write.
pub const PATCH_VERIFICATION_FAILED: &str = "apply_patch verification failed: ";
/// The `kind` of the diagnostic for a file that had changed since the revision that a patch names.
pub const MERGED_WITH_LATER_CHANGE: &str = "merged_with_later_change";

fn refused_without_effects(raw: &Value) -> bool {
    raw["success"] == false && super::failure_without_effects(raw)
}

/// No-op refusals can repeat the complete before image for each unapplied
/// file. Keep the retry plan, status, independent state and diagnostics.
pub(super) fn compact_refused_patch(raw: &Value, printed: &mut Value) {
    if !refused_without_effects(raw) || raw["changes_exact"] != true {
        return;
    }
    if let Some(manifest) = printed.get_mut("manifest").and_then(Value::as_array_mut) {
        for row in manifest.iter_mut().filter_map(Value::as_object_mut) {
            if row.get("before").is_some_and(|before| {
                // The usual digest-bearing image is worth replacing; a bare
                // absent/unknown state can cost less than the reference.
                before.is_object() && before.to_string().len() >= 24
            })
                && row.get("before") == row.get("after")
                && !row.contains_key("after_same_as_before")
            {
                row.shift_remove("after");
                row.insert("after_same_as_before".into(), Value::Bool(true));
            }
            if let Some(hunk) = row.get("hunk_ordinal").filter(|hunk| hunk.is_u64())
                && row.get("hunk_ordinals").and_then(Value::as_array)
                    .is_some_and(|hunks| hunks.as_slice() == std::slice::from_ref(hunk))
            {
                row.shift_remove("hunk_ordinals");
            }
            if let Some(operation) = row.get("operation").filter(|operation| operation.is_string())
                && row.get("operations").and_then(Value::as_array)
                    .is_some_and(|operations| operations.as_slice() == std::slice::from_ref(operation))
            {
                row.shift_remove("operations");
            }
        }
    }
    if let Some(object) = printed.as_object_mut() {
        compact_failed_action_echoes(raw, object);
    }
}

/// Diagnostic kind of a changed declaration whose other uses were left behind.
pub const STALE_USES: &str = "stale_uses";
/// Diagnostic kind of what a manifest edit does to the package architecture.
pub const ARCHITECTURE_CHANGE: &str = "architecture_change";
const PRINTED_STALE_USES: usize = 6;
const PRINTED_FINDINGS: usize = 5;

/// A script gets every advisory. A print shows the first ones and how many more there are.
pub(super) fn shorten_advisories(printed: &mut Value) {
    let Some(diagnostics) = printed.get_mut("diagnostics").and_then(Value::as_array_mut) else { return };
    let mut stale = 0;
    diagnostics.retain(|row| {
        stale += usize::from(row["kind"] == STALE_USES);
        row["kind"] != STALE_USES || stale <= PRINTED_STALE_USES
    });
    for row in diagnostics.iter_mut().filter(|row| row["kind"] == ARCHITECTURE_CHANGE) {
        if let Some(findings) = row["findings"].as_array_mut()
            && findings.len() > PRINTED_FINDINGS
        {
            let more = findings.len() - PRINTED_FINDINGS;
            findings.truncate(PRINTED_FINDINGS);
            row["findings_not_printed"] = more.into();
        }
    }
    if stale > PRINTED_STALE_USES {
        printed["stale_uses_not_printed"] = (stale - PRINTED_STALE_USES).into();
    }
}

/// Keep the committed delta, retry receipt and diagnostics. Omit only an
/// exact generic summary or an exact mirror of the typed owner's diagnosis.
pub(super) fn patch_without_repeated_summary(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let mut projected = object.clone();
    if raw["success"] == true
        && raw["changes_exact"] == true
        && let (Some(text), Some(changes)) = (raw["text"].as_str(), raw["changes"].as_array())
        && generic_patch_summary(text, changes)
    {
        projected.shift_remove("text");
    } else if refused_without_effects(raw)
        && let Some(diagnostic) = raw["text"].as_str()
            .and_then(|text| text.strip_prefix(PATCH_VERIFICATION_FAILED))
    {
        let details = &raw["tool_failure"]["details"];
        let owner_diagnostic = details["owner_diagnostic"].as_str();
        if owner_diagnostic == Some(diagnostic)
            || details["revision_guard_diagnostic"].as_str() == Some(diagnostic)
        {
            projected.shift_remove("text");
        }
        if owner_diagnostic == Some(diagnostic)
            && let Some((reason, source)) = diagnostic.split_once("\nFile: ")
            && reason.starts_with(INVALID_REPLACE_OPENING)
            && reason.ends_with(INVALID_REPLACE_REASON)
            && let Some((identity, _)) = source.split_once(PATCH_EXCERPT_OPENING)
        {
            projected["tool_failure"]["details"]["owner_diagnostic"] =
                Value::String(format!("{reason}\nFile: {identity}"));
        }
    }
    // Register even when nothing can be removed: fallback display must not
    // replace a partial delta or custom diagnostic with a generic success.
    Some(Value::Object(projected))
}

/// Display each typed conflict body once without hiding unique repair notes
/// or changing the native patch receipt.
pub(super) fn reference_printed_patch_conflict_duplicates(raw: &Value, projected: &mut Value) {
    if !refused_without_effects(raw) {
        return;
    }
    let guard_report_path = "/tool_failure/details/revision_guard_diagnostic";
    if let Some(report) = raw.pointer(guard_report_path).and_then(Value::as_str)
        && projected.pointer(guard_report_path).and_then(Value::as_str) == Some(report)
        && let Some(text) = projected["text"].as_str()
        && let Some(suffix) = text
            .strip_prefix(PATCH_VERIFICATION_FAILED)
            .and_then(|body| body.strip_prefix(report))
    {
        let reference = serde_json::json!({
            "prefix": PATCH_VERIFICATION_FAILED,
            "same_as": "tool_failure.details.revision_guard_diagnostic",
            "suffix": suffix,
        });
        if reference.to_string().len() < text.len() {
            projected["text"] = reference;
        }
    }
    let conflict_path = "/tool_failure/details/conflicts/0";
    let Some(conflict) = raw.pointer(conflict_path) else {
        return;
    };
    if projected.pointer(conflict_path) != Some(conflict) {
        return;
    }
    let Some(diagnostics) = projected.get_mut("diagnostics").and_then(Value::as_array_mut) else {
        return;
    };
    const IDENTITY: [(&str, &str); 7] = [
        ("canonical_path", "path"),
        ("hunk_ordinal", "hunk"),
        ("chunk_ordinal", "chunk"),
        ("kind", "kind"),
        ("current_content_sha256", "current_content_sha256"),
        ("current_line_start", "current_line_start"),
        ("current_line_end", "current_line_end"),
    ];
    for diagnostic in diagnostics {
        if !IDENTITY.iter().all(|(diagnostic_key, conflict_key)| {
            conflict.get(*conflict_key).is_some_and(|value| {
                !value.is_null() && diagnostic.get(*diagnostic_key) == Some(value)
            })
        }) || diagnostic.get("edits_result_of_hunk").filter(|v| !v.is_null())
            != conflict.get("edits_result_of_hunk").filter(|v| !v.is_null())
        {
            continue;
        }
        for field in ["current_excerpt", "expected_excerpt"] {
            if let Some(excerpt) = conflict[field].as_str()
                && diagnostic[field].as_str() == Some(excerpt)
            {
                let reference = serde_json::json!({
                    "same_as": format!("tool_failure.details.conflicts[0].{field}"),
                });
                if reference.to_string().len() < excerpt.len() {
                    diagnostic[field] = reference;
                }
            }
        }
    }
}

/// The generic summary names each file as the patch wrote it, while the delta
/// carries resolved paths. Lines must match the delta's kinds and order.
fn generic_patch_summary(text: &str, changes: &[Value]) -> bool {
    let Some(lines) = text.strip_prefix(COMMITTED_SUMMARY_HEADER) else {
        return false;
    };
    let lines = match lines.strip_suffix('\n') {
        Some(lines) => lines.split('\n').collect::<Vec<_>>(),
        None if lines.is_empty() => Vec::new(),
        None => return false,
    };
    lines.len() == changes.len()
        && lines.iter().zip(changes).all(|(line, change)| {
            let (Some(kind), Some(path)) = (
                change["kind"].as_str().and_then(PatchChangeKind::from_wire),
                change["path"].as_str(),
            ) else {
                return false;
            };
            let prefix = match kind {
                PatchChangeKind::Add => "A ",
                PatchChangeKind::Delete => "D ",
                PatchChangeKind::Update => "M ",
            };
            let Some(written) = line.strip_prefix(prefix) else {
                return false;
            };
            match change.get("move_path").filter(|v| !v.is_null()) {
                None => names_resolved_path(written, path),
                Some(destination) => {
                    kind == PatchChangeKind::Update
                        && destination.as_str().is_some_and(|destination| {
                            written.split_once(" -> ").is_some_and(|(from, to)| {
                                names_resolved_path(from, path)
                                    && names_resolved_path(to, destination)
                            })
                        })
                }
            }
        })
}

/// The committed summary can use relative spelling while the change records
/// use resolved paths. Compare exact components; case can distinguish files.
fn names_resolved_path(written: &str, resolved: &str) -> bool {
    let (written, resolved) = (written.replace('\\', "/"), resolved.replace('\\', "/"));
    let written = written.strip_prefix("./").unwrap_or(&written);
    !written.is_empty()
        && !written.split('/').any(|component| component == "..")
        && (resolved == written
            || (!written.starts_with('/')
                && resolved.strip_suffix(written).is_some_and(|head| head.ends_with('/'))))
}

/// Preserve change order and zero-based diagnostic indexes. Only the outer
/// display is tabular; JS and canonical recovery still have named fields.
pub(in crate::output_projection) fn change_columns(printed: &mut Map<String, Value>) {
    let Some(rows) = printed.get("changes").and_then(Value::as_array) else {
        return;
    };
    if !(2..=64).contains(&rows.len()) || printed.contains_key("change_columns") {
        return;
    }
    let Some(first) = rows[0].as_object().filter(|row| !row.is_empty()) else {
        return;
    };
    if !rows.iter().all(|row| {
        row.as_object().is_some_and(|fields| fields.keys().eq(first.keys()))
    }) {
        return;
    }
    // Values and row punctuation are unchanged. Replace N copies of the
    // quoted keys and their colons with one ordered list and its field name.
    let columns = json!(first.keys().collect::<Vec<_>>());
    let list_bytes = encoded_json_len(&columns);
    let key_bytes = list_bytes.saturating_sub(1);
    if key_bytes.saturating_mul(rows.len()) <= list_bytes.saturating_add(r#","change_columns":"#.len()) {
        return;
    }
    let Some(Value::Array(rows)) = printed.shift_remove("changes") else {
        return;
    };
    let table = rows.into_iter().map(|row| match row {
        Value::Object(fields) => Value::Array(fields.into_iter().map(|(_, value)| value).collect()),
        other => other,
    });
    printed.insert("change_columns".into(), columns);
    printed.insert("changes".into(), Value::Array(table.collect()));
}
