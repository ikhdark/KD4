use serde_json::Value;

use super::compact_failed_action_echoes;
use super::omit_first_attempt_history;

/// No-op refusals can repeat the complete before image for each unapplied
/// file. Keep the retry plan, status, independent state and diagnostics.
pub(super) fn compact_refused_patch(raw: &Value, printed: &mut Value) {
    if raw["success"] != false
        || raw["changes_exact"] != true
        || raw["tool_failure"]["execution_state"] != "not_started"
        || raw["tool_failure"]["effects"] != "none"
    {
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
    if let Some(diagnostics) = printed.get_mut("diagnostics").and_then(Value::as_array_mut) {
        for note in diagnostics {
            compact_unreported_patch_review(note);
        }
    }
    if let Some(object) = printed.as_object_mut() {
        compact_failed_action_echoes(raw, object);
    }
}

pub(super) fn compact_committed_patch_digests(raw: &Value, projected: &mut Value) {
    if raw["success"] != true || raw["outcome"] != "committed" || raw["changes_exact"] != true {
        return;
    }
    let Some(changes) = projected.get("changes").and_then(Value::as_array) else {
        return;
    };
    let mut changes_by_digest = std::collections::HashMap::new();
    for (index, change) in changes.iter().enumerate() {
        if let Some(sha) = change.pointer("/write_receipt/sha256").and_then(Value::as_str)
            .filter(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            changes_by_digest.entry(sha.to_owned()).and_modify(|owner| *owner = None).or_insert(Some(index));
        }
    }
    let Some(diagnostics) = projected.get_mut("diagnostics").and_then(Value::as_array_mut) else {
        return;
    };
    for diagnostic in diagnostics {
        let Some(overlap) = diagnostic.get_mut("overlap").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(sha) = overlap.get("after_sha256").and_then(Value::as_str) else {
            continue;
        };
        // This is an equality reference to a literal digest, not an
        // attribution to the other path or proof that overlapping fixes ran.
        if let Some(Some(index)) = changes_by_digest.get(sha)
            && !overlap.contains_key("after_sha256_from_change")
        {
            overlap.shift_remove("after_sha256");
            overlap.insert("after_sha256_from_change".into(), Value::from(*index));
        }
    }
}

/// The unchanged v1 no-report placeholder contains no observed evidence.
/// Preserve the unknown status; only the exact default shape can be compacted.
pub(super) fn compact_unreported_patch_review(note: &mut Value) {
    static UNREPORTED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    if note["kind"] != "prior_evidence_review" || note["status"] != "not_reported" {
        return;
    }
    let default = UNREPORTED.get_or_init(|| serde_json::json!({
        "kind": "prior_evidence_review",
        "schema_version": 1,
        "advisory_only": true,
        "status": "not_reported",
        "consideration": "unknown",
        "observation_boundary": "before_patch_dispatch",
        "provider_delivery": "not_measured",
        "applicability": "agent_reported_not_semantically_verified",
        "coverage": "same-turn local full-read read_file snapshots only; other tools, prior turns and omitted reads remain unknown"
    }));
    if *note == *default {
        *note = serde_json::json!({
            "kind": "prior_evidence_review",
            "status": "not_reported",
            "consideration": "unknown",
        });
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
    } else if raw["success"] == false
        && raw["tool_failure"]["execution_state"] == "not_started"
        && raw["tool_failure"]["effects"] == "none"
        && let Some(diagnostic) = raw["text"].as_str()
            .and_then(|text| text.strip_prefix("apply_patch verification failed: "))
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
            && reason.starts_with("Invalid codex-replace in ")
            && reason.ends_with(": every chunk must be count-guarded; do not mix with line hunks")
            && let Some((identity, _)) = source.split_once("\nExpected patch excerpt (bounded;")
        {
            projected["tool_failure"]["details"]["owner_diagnostic"] =
                Value::String(format!("{reason}\nFile: {identity}"));
        }
    }
    omit_first_attempt_history(&mut projected);
    // Register even when nothing can be removed: fallback display must not
    // replace a partial delta or custom diagnostic with a generic success.
    Some(Value::Object(projected))
}

/// Display each typed conflict body once without hiding unique repair notes
/// or changing the native patch receipt.
pub(super) fn reference_printed_patch_conflict_duplicates(raw: &Value, projected: &mut Value) {
    if raw["success"] != false
        || raw["tool_failure"]["execution_state"] != "not_started"
        || raw["tool_failure"]["effects"] != "none"
    {
        return;
    }
    let guard_report_path = "/tool_failure/details/revision_guard_diagnostic";
    if let Some(report) = raw.pointer(guard_report_path).and_then(Value::as_str)
        && projected.pointer(guard_report_path).and_then(Value::as_str) == Some(report)
        && let Some(text) = projected["text"].as_str()
        && let Some(suffix) = text
            .strip_prefix("apply_patch verification failed: ")
            .and_then(|body| body.strip_prefix(report))
    {
        let reference = serde_json::json!({
            "prefix": "apply_patch verification failed: ",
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
    let Some(lines) = text.strip_prefix("Success. Updated the following files:\n") else {
        return false;
    };
    let lines = match lines.strip_suffix('\n') {
        Some(lines) => lines.split('\n').collect::<Vec<_>>(),
        None if lines.is_empty() => Vec::new(),
        None => return false,
    };
    lines.len() == changes.len()
        && lines.iter().zip(changes).all(|(line, change)| {
            let (prefix, Some(path)) = (
                match change["kind"].as_str() {
                    Some("add") => "A ",
                    Some("delete") => "D ",
                    Some("update") => "M ",
                    _ => return false,
                },
                change["path"].as_str(),
            ) else {
                return false;
            };
            let Some(written) = line.strip_prefix(prefix) else {
                return false;
            };
            match change.get("move_path").filter(|v| !v.is_null()) {
                None => names_resolved_path(written, path),
                Some(destination) => {
                    prefix == "M "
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
/// use resolved paths. Compare exact components; case can distinguish files
/// even on Windows, and backslash can be a filename byte on Unix.
fn names_resolved_path(written: &str, resolved: &str) -> bool {
    let windows = matches!(resolved.as_bytes(), [drive, b':', b'/' | b'\\', ..]
        if drive.is_ascii_alphabetic()) || resolved.starts_with("\\\\");
    let (written, resolved) = if windows {
        (std::borrow::Cow::Owned(written.replace('\\', "/")),
         std::borrow::Cow::Owned(resolved.replace('\\', "/")))
    } else {
        (std::borrow::Cow::Borrowed(written), std::borrow::Cow::Borrowed(resolved))
    };
    let written = written.strip_prefix("./").unwrap_or(&written);
    !written.is_empty()
        && !written.split('/').any(|component| component == "..")
        && (resolved == written
            || (!written.starts_with('/')
                && resolved.strip_suffix(written).is_some_and(|head| head.ends_with('/'))))
}
