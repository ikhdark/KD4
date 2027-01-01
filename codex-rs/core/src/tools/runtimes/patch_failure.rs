//! Owns the tool failure that describes a patch error.

const NON_UTF8_SOURCE: (&str, &str, &str) = (
    "The patch requires UTF-8 text, but a file is not valid UTF-8.",
    "UTF-8 source and destination text",
    "Exclude non-UTF-8 files from the text patch, including deletions.",
);

pub(crate) fn patch_failure_kind(error: &codex_apply_patch::ApplyPatchError) -> &'static str {
    use codex_apply_patch::ApplyPatchError;
    match error {
        ApplyPatchError::PatchContextMismatch(mismatch) => match mismatch.kind {
            codex_apply_patch::PatchContextMismatchKind::AmbiguousMatch => "ambiguous_match",
            _ => "context_mismatch",
        },
        ApplyPatchError::ParseError(_) => "parse",
        ApplyPatchError::IoError(_) => "io",
        ApplyPatchError::NonUtf8(_) => "non_utf8",
        ApplyPatchError::ComputeReplacements(_) => "replacement",
        ApplyPatchError::RevisionGuardMismatch(_) => "revision_guard_mismatch",
        ApplyPatchError::MultiplePatchConflicts { .. } => "multiple_conflicts",
        ApplyPatchError::PathUri(_) => "path",
        ApplyPatchError::PreflightRejected { error, .. } => patch_failure_kind(error),
    }
}

/// Classify only typed owner evidence, never diagnostic substrings or patch bodies.
pub(crate) fn patch_failure(error: &codex_apply_patch::ApplyPatchError) -> codex_protocol::tool_failure::ToolFailure {
    use codex_apply_patch::{ApplyPatchError, PatchContextMismatchKind};
    use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode, ToolFieldError};
    let guard_conflicts = error.revision_guard_conflicts();
    let error = error.primary_error();
    let mismatch_code = |kind| match kind {
        PatchContextMismatchKind::StaleRange => ToolFailureCode::StaleInput,
        PatchContextMismatchKind::AmbiguousMatch => ToolFailureCode::AmbiguousAnchor,
        PatchContextMismatchKind::ContextNotFound | PatchContextMismatchKind::ExpectedLinesNotFound => ToolFailureCode::MissingAnchor,
        PatchContextMismatchKind::MalformedRange => ToolFailureCode::InvalidSyntax,
        _ => ToolFailureCode::InvalidInput,
    };
    let mismatches = error.context_mismatches();
    let code = match error {
        ApplyPatchError::ParseError(_) => ToolFailureCode::InvalidSyntax,
        _ if error.is_revision_guard_mismatch() => ToolFailureCode::StaleInput,
        ApplyPatchError::IoError(error) => {
            if std::error::Error::source(error).and_then(|error| error.downcast_ref::<std::io::Error>())
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) {
                ToolFailureCode::PermissionDenied
            } else { ToolFailureCode::Failed }
        }
        _ => mismatches.first()
            .map(|mismatch| mismatch_code(mismatch.kind)).unwrap_or(ToolFailureCode::InvalidInput),
    };
    let (message, expected, correction) = match code {
        ToolFailureCode::InvalidSyntax => ("Patch syntax is invalid.", "the advertised patch grammar and valid range syntax", "Correct the syntax at the reported location."),
        ToolFailureCode::StaleInput => ("Patch source revision is stale.", "the current source revision after reconciling intended changes", "Where the report shows both versions, combine the edit from that. Otherwise reread the file and rebuild the edit on its current revision."),
        ToolFailureCode::MissingAnchor => ("Patch anchor or contiguous old lines were not found.", "an existing anchor followed immediately by the complete old lines", "Reread the reported region and use its exact current lines."),
        ToolFailureCode::AmbiguousAnchor => ("Patch anchor matches more than one location.", "one uniquely identified source location", "Add surrounding lines until one place matches, or use a range on the current revision."),
        ToolFailureCode::PermissionDenied => ("Patch filesystem access was denied.", "access permitted by the selected filesystem and host", "Continue permitted work; do not write through another route."),
        ToolFailureCode::Failed => ("Patch filesystem operation failed.", "an available target through the selected filesystem owner", "Resolve the reported filesystem error first."),
        _ if matches!(error, ApplyPatchError::NonUtf8(_)) => NON_UTF8_SOURCE,
        _ => ("Patch input does not match the source contract.", "valid paths and ordered, exact UTF-8 source preimages", "Check the reported conflicts before correcting the patch."),
    };
    let mut failure = if matches!(error, ApplyPatchError::IoError(_)) {
        ToolFailure::new(code, message).with_completed_execution()
    } else {
        ToolFailure::no_effects(code, message)
    };
    failure.field_errors.push(ToolFieldError {
        path: String::new(), expected: expected.into(), correction: correction.into(),
    });
    if !mismatches.is_empty() {
        // Preserve full typed evidence in the owner and manifest. Only
        // project what fits in a bounded model-facing diagnostic.
        const CONFLICT_BUDGET: usize = 24 * 1024;
        let mut bytes = 0usize;
        let mut projected = Vec::new();
        for mismatch in mismatches {
            let value = serde_json::json!({
            "code": mismatch_code(mismatch.kind), "kind": mismatch.kind,
            "path": mismatch.canonical_path, "hunk": mismatch.hunk_ordinal, "chunk": mismatch.chunk_ordinal,
            "current_content_sha256": mismatch.current_content_sha256,
            "expected_excerpt": mismatch.expected_excerpt,
            "expected_source_sha256": mismatch.expected_source_sha256,
            "current_line_start": mismatch.current_line_start, "current_line_end": mismatch.current_line_end,
            "current_excerpt": mismatch.current_excerpt,
            "candidate_locations": mismatch.candidate_locations,
            "edits_result_of_hunk": mismatch.edits_result_of_hunk,
            });
            let Ok(encoded) = serde_json::to_vec(&value) else { break };
            bytes = bytes.saturating_add(encoded.len() + 1);
            if bytes > CONFLICT_BUDGET {
                break;
            }
            projected.push(value);
        }
        failure.details = Some(serde_json::json!({
            "conflicts_omitted": mismatches.len() - projected.len(),
            "conflicts": projected,
        }));
    }
    if let ApplyPatchError::ParseError(codex_apply_patch::ParseError::InvalidHunkError { line_number, .. }) = error {
        failure.details = Some(serde_json::json!({"line": line_number}));
    }
    if let ApplyPatchError::ParseError(parse_error) = error {
        // The typed parser error names the failed rule and line. Keep the stable
        // message and `line` detail; add the owner's bounded text beside them.
        failure.details.get_or_insert_with(|| serde_json::json!({}))["owner_diagnostic"] =
            serde_json::Value::String(codex_utils_string::truncate_middle_chars(&parse_error.to_string(), 1_024));
    }
    if let ApplyPatchError::RevisionGuardMismatch(diagnostic) = error {
        // The owner already bounds each available source excerpt; preserve its
        // expected/current identities in the native receipt.
        failure.details = Some(serde_json::json!({"revision_guard_diagnostic": diagnostic}));
    }
    if let ApplyPatchError::MultiplePatchConflicts {
        report,
        revision_guard_mismatch: true,
        ..
    } = error {
        // Preflight already bounds the entire report. A second middle cut
        // can split a site row or lose which original hunk and hash own it.
        failure.details.get_or_insert_with(|| serde_json::json!({}))["revision_guard_diagnostic"] =
            serde_json::Value::String(report.clone());
    }
    if let ApplyPatchError::ComputeReplacements(diagnostic) | ApplyPatchError::NonUtf8(diagnostic) = error {
        failure.details = Some(serde_json::json!({"owner_diagnostic": diagnostic}));
    }
    if let Some(conflicts) = guard_conflicts {
        failure.details.get_or_insert_with(|| serde_json::json!({}))["revision_guard_conflicts"] =
            serde_json::json!(conflicts);
    }
    failure
}
