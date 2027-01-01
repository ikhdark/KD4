mod added_line_advisories;

use codex_code_mode::{PatchChangeKind, PatchOutcome};
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::telemetry_preview;
use serde_json::Value as JsonValue;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;

use super::function_tool_response;
use added_line_advisories::scan_added_lines;

const PATCH_FAILED: &str = "Patch failed; inspect the retained diagnostic and change receipt.";
const INSPECT_UNREPORTED_CHANGES: &str =
    "details.files_now is what the files of this patch hold now; other changes may be unreported. Do not replay the patch.";
const RECONCILE_RETAINED_FILES: &str =
    "Inspect manifest[].cleanup_required and reconcile retained files before writing again.";
const USE_RETAINED_SUFFIX: &str =
    "Preserve the reported committed changes. Follow the retained retry receipt for the unfinished hunks; do not rebuild or replay the original patch.";
const RECONCILE_UNFINISHED_PATCH: &str =
    "Preserve the reported committed changes. No retry receipt is available; reconcile current files before any authorized follow-up patch.";
const ADVISORY_DIAGNOSTICS: &str = "Advisory patch diagnostics: ";
const PATCH_COMMITTED: &str = "Success. Updated the files.";
const PATCH_EFFECTS_UNKNOWN: &str =
    "Patch completed with unknown filesystem effects; inspect the affected files.";
const PUBLICATION_SCOPE: &str =
    "\nPublication is per file, not multi-file atomic; rollback is best-effort.";
const CHANGES_NOT_EXACT: &str =
    "\nchanges_exact=false: the committed change inventory is incomplete or uncertain.";
const APPLIED_CHANGES_HEADING: &str =
    "\nApplied changes (unified hunk +ranges are post-edit line numbers): ";

pub struct ApplyPatchToolOutput {
    pub text: String,
    pub success: bool,
    pub operation_id: String,
    outcome: PatchOutcome,
    pub changes: Vec<JsonValue>,
    pub manifest: Vec<codex_apply_patch::PatchManifestEntry>,
    pub changes_exact: bool,
    inserted_lines: usize,
    removed_lines: usize,
    pub retry: Option<JsonValue>,
    pub diagnostics: Vec<JsonValue>,
    pub tool_failure: Option<codex_protocol::tool_failure::ToolFailure>,
    /// Kept until the patch has given back the workspace, for the note about the architecture.
    pub(crate) manifest_edits: crate::tools::handlers::ManifestEdits,
    /// The same for the check of Rust names.
    pub(crate) rust_edits: crate::tools::source_graph::RustEdits,
}

struct PatchDiffDisplay {
    limit: usize,
    bytes: usize,
    prefix: String,
}

impl PatchDiffDisplay {
    fn new(limit: usize) -> Self {
        Self { limit, bytes: 0, prefix: String::new() }
    }
}

impl std::fmt::Write for PatchDiffDisplay {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if self.prefix.len() == self.bytes && self.bytes < self.limit {
            let end = text.floor_char_boundary(text.len().min(self.limit - self.bytes));
            self.prefix.push_str(&text[..end]);
        }
        self.bytes = self.bytes.saturating_add(text.len());
        Ok(())
    }
}

impl ApplyPatchToolOutput {
    pub(crate) fn from_delta(
        text: String,
        success: bool,
        delta: &codex_apply_patch::AppliedPatchDelta,
        operation_id: String,
    ) -> Self {
        use codex_apply_patch::AppliedPatchFileChange;
        let mut diagnostics = Vec::new();
        // The fourth member retains the display diff when it compares exactly
        // this entry's before/after pair, so added-line diagnostics reuse it.
        let mut syntax_changes = std::collections::BTreeMap::<
            std::path::PathBuf,
            (&std::path::Path, &str, &str, Option<similar::TextDiff<'_, '_, str>>),
        >::new();
        let mut remaining_diff_bytes = 32 * 1024usize;
        // Independent cap: exact change coordinates never displace the existing
        // context-bearing headers or count as a full diff when truncated.
        let mut remaining_changed_bytes = 8 * 1024usize;
        let mut inserted_lines = 0usize;
        let mut removed_lines = 0usize;
        let changes = delta
            .changes()
            .iter()
            .map(|applied| {
                let (old, new, diagnostic_path) = match &applied.change {
                    AppliedPatchFileChange::Add {
                        content,
                        overwritten_content,
                    } => (
                        overwritten_content.as_deref().unwrap_or(""),
                        content.as_str(),
                        &applied.path,
                    ),
                    AppliedPatchFileChange::Update {
                        old_content,
                        new_content,
                        move_path,
                        ..
                    } => (
                        old_content.as_str(),
                        new_content.as_str(),
                        move_path.as_ref().unwrap_or(&applied.path),
                    ),
                    AppliedPatchFileChange::Delete { content } => {
                        (content.as_str(), "", &applied.path)
                    }
                };
                let baseline = syntax_changes.remove(applied.path.as_path());
                let mut display_diff_is_diagnostic_diff = false;
                if !matches!(&applied.change, AppliedPatchFileChange::Delete { .. }) {
                    // Without an earlier section for this path, the diagnostic
                    // pair is exactly this change's old/new text.
                    display_diff_is_diagnostic_diff = baseline.is_none();
                    let (before_path, before, _, _) =
                        baseline.unwrap_or((applied.path.as_path(), old, new, None));
                    syntax_changes
                        .insert(diagnostic_path.to_path_buf(), (before_path, before, new, None));
                }
                let (kind, move_path) = match &applied.change {
                    AppliedPatchFileChange::Add { .. } => (PatchChangeKind::Add, None),
                    AppliedPatchFileChange::Delete { .. } => (PatchChangeKind::Delete, None),
                    AppliedPatchFileChange::Update { move_path, .. } => {
                        (PatchChangeKind::Update, move_path.as_ref())
                    }
                };
                // Successful known additions already appear in the submitted
                // patch. Add-overwrites retain the diff of displaced content.
                if success
                    && delta.is_exact()
                    && matches!(
                        &applied.change,
                        AppliedPatchFileChange::Add {
                            overwritten_content: None,
                            ..
                        }
                    )
                {
                    inserted_lines = inserted_lines.saturating_add(new.lines().count());
                    return serde_json::json!({
                        "path": applied.path, "kind": kind, "move_path": move_path,
                        "outcome": PatchOutcome::Committed.as_str(),
                        "write_receipt": applied.write_receipt,
                    });
                }
                let diff = similar::TextDiff::from_lines(old, new);
                for op in diff.ops() {
                    if op.tag() != similar::DiffTag::Equal {
                        inserted_lines = inserted_lines.saturating_add(op.new_range().len());
                        removed_lines = removed_lines.saturating_add(op.old_range().len());
                    }
                }
                // Hunk +coordinates refer to the committed post-edit source,
                // not the proposed patch or a later filesystem read.
                let headers_only = success && delta.is_exact() && kind == PatchChangeKind::Update;
                let mut unified = diff.unified_diff();
                unified.context_radius(3);
                let limit = remaining_diff_bytes.min(8 * 1024);
                let mut rendered = PatchDiffDisplay::new(limit);
                use std::fmt::Write as _;
                let mut changed = PatchDiffDisplay::new(remaining_changed_bytes);
                if headers_only {
                    for hunk in unified.iter_hunks() {
                        let _ = writeln!(rendered, "{}", hunk.header());
                        // Use the same LF-framed ops as the published diff. Equal
                        // lines separate independent changes within a single hunk.
                        if changed.bytes <= changed.limit {
                            for block in hunk.ops().split(|op| matches!(op, similar::DiffOp::Equal { .. })) {
                                if !block.is_empty() {
                                    let _ = writeln!(changed, "{}", similar::udiff::UnifiedHunkHeader::new(block));
                                }
                            }
                        }
                    }
                } else {
                    // Count the canonical text even beyond the display budget,
                    // without allocating an unbounded discarded string.
                    let _ = write!(rendered, "{unified}");
                }
                remaining_diff_bytes -= rendered.prefix.len();
                let mut change = serde_json::json!({
                    "path": applied.path, "kind": kind, "move_path": move_path,
                    "canonical_uri": applied.path_uri().to_string(),
                    "outcome": PatchOutcome::Committed.as_str(),
                    "write_receipt": applied.write_receipt,
                    "diff_complete": rendered.prefix.len() == rendered.bytes,
                    "diff_bytes": rendered.bytes,
                    "unified_diff": rendered.prefix,
                });
                if headers_only {
                    change["diff_format"] = "hunk_headers".into();
                    if changed.bytes == changed.prefix.len() && changed.bytes != 0 {
                        remaining_changed_bytes -= changed.bytes;
                        change["changed_headers"] = changed.prefix.into();
                    }
                }
                if let AppliedPatchFileChange::Update {
                    move_path: Some(_),
                    overwritten_move_content,
                    ..
                } = &applied.change
                {
                    change["destination_replaced"] = overwritten_move_content.is_some().into();
                    if let Some(before) = overwritten_move_content {
                        use sha2::Digest;
                        change["destination_before_sha256"] =
                            hex::encode(sha2::Sha256::digest(before.as_bytes())).into();
                        change["destination_before_bytes"] = before.len().into();
                        // Canonical/Code Mode retain the exact displaced bytes,
                        // including an identical occupied destination and CRLF.
                        change["overwritten_move_content"] = before.clone().into();
                    }
                }
                if display_diff_is_diagnostic_diff
                    && let Some(entry) = syntax_changes.get_mut(diagnostic_path.as_path())
                {
                    entry.3 = Some(diff);
                }
                change
            })
            .collect();
        // Repeated sections can break and then repair one file. Compare its
        // original preimage to its final committed bytes, not intermediate writes.
        scan_added_lines(&mut diagnostics, syntax_changes);
        Self {
            text,
            success,
            operation_id,
            // Filesystem effects are independent of call success: a failed
            // suffix can leave a committed prefix, and uncertainty wins even
            // when the executor returned success. Never infer atomicity.
            outcome: if !delta.is_exact() {
                PatchOutcome::Unknown
            } else if !delta.is_empty() {
                PatchOutcome::Committed
            } else if success {
                PatchOutcome::Unchanged
            } else {
                PatchOutcome::Failed
            },
            changes,
            manifest: delta.manifest(),
            changes_exact: delta.is_exact(),
            inserted_lines,
            removed_lines,
            retry: None,
            diagnostics,
            tool_failure: None,
            manifest_edits: Default::default(),
            rust_edits: Default::default(),
        }
    }

    pub(crate) fn with_retry(mut self, retry: Option<JsonValue>) -> Self {
        self.retry = retry;
        self
    }

    pub(crate) fn with_failure(mut self, failure: codex_protocol::tool_failure::ToolFailure) -> Self {
        self.tool_failure = Some(failure);
        self
    }

    /// The result is kept under an Operation ID that the patch declared. The same call again only
    /// returns it and applies nothing.
    pub(crate) fn bind_to_declared_operation(&mut self) {
        if let Some(failure) = &mut self.tool_failure {
            failure.retry_safe = false;
        }
    }

    /// The patch does not know what it left behind, so look.
    fn files_now(&self) -> JsonValue {
        const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
        self.manifest.iter().take(32).map(|entry| {
            use sha2::Digest;
            let path = std::path::Path::new(&entry.path);
            let bytes = match path.metadata() {
                Ok(file) if file.len() <= MAX_FILE_BYTES => std::fs::read(path).map_err(|error| error.kind()),
                Ok(file) => return serde_json::json!({"path": entry.path, "bytes": file.len()}),
                Err(error) => Err(error.kind()),
            };
            match bytes {
                Ok(bytes) => serde_json::json!({
                    "path": entry.path, "bytes": bytes.len(),
                    "sha256": hex::encode(sha2::Sha256::digest(&bytes)),
                }),
                Err(std::io::ErrorKind::NotFound) => serde_json::json!({"path": entry.path, "exists": false}),
                Err(error) => serde_json::json!({"path": entry.path, "unreadable": error.to_string()}),
            }
        }).collect()
    }

    pub(crate) fn failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        use codex_protocol::tool_failure::{ToolEffectsState, ToolFailure, ToolFailureCode};
        if self.success && self.changes_exact { return None; }
        let mut failure = self.tool_failure.clone().unwrap_or_else(||
            ToolFailure::new(ToolFailureCode::Failed, PATCH_FAILED));
        let cleanup = self.manifest.iter().any(|entry| !entry.cleanup_required.is_empty());
        // Only the refusing owner can offer the same patch again, and only if nothing was written.
        failure.retry_safe &= self.changes_exact && self.changes.is_empty() && !cleanup;
        failure.effects = if !self.changes_exact {
            // The cause remains in the existing details, but uncertainty wins
            // over an otherwise correctable input classification.
            let cause_code = failure.code;
            failure.code = ToolFailureCode::UncertainEffects;
            let details = failure.details.get_or_insert_with(|| serde_json::json!({}));
            details["cause_code"] = serde_json::json!(cause_code);
            details["files_now"] = self.files_now();
            failure.safe_next_actions.insert(0, INSPECT_UNREPORTED_CHANGES.into());
            ToolEffectsState::Unknown
        } else if cleanup {
            failure.safe_next_actions.insert(0, RECONCILE_RETAINED_FILES.into());
            ToolEffectsState::Reported
        } else if self.changes.is_empty() { ToolEffectsState::None } else {
            let action = match &self.retry {
                Some(_) => USE_RETAINED_SUFFIX,
                None => RECONCILE_UNFINISHED_PATCH,
            };
            failure.safe_next_actions.insert(0, action.into());
            ToolEffectsState::Reported
        };
        if !self.changes.is_empty() || cleanup {
            failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
        } else if !self.changes_exact {
            failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Unknown;
        }
        Some(failure)
    }



    pub(crate) fn with_patch_mismatch(
        mut self,
        mismatch: Option<&codex_apply_patch::PatchContextMismatch>,
    ) -> Self {
        if let Some(mismatch) = mismatch {
            self.diagnostics.push(serde_json::json!(mismatch));
        }
        self
    }

    fn diagnostic_display(&self) -> JsonValue {
        let mut counts = std::collections::BTreeMap::<&str, usize>::new();
        let mut sample = Vec::new();
        let mut sample_bytes = 0;
        let mut essential = Vec::new();
        for diagnostic in &self.diagnostics {
            match diagnostic["kind"].as_str() {
                Some(
                    kind @ ("trailing_whitespace" | "space_before_tab" | "conflict_marker"
                    | "syntax_regression" | "syntax_check_skipped" | "javascript_fragment_syntax"
                    | "reedit_preflight" | crate::tools::source_graph::UNRESOLVED_NAMES),
                ) => {
                    *counts.entry(kind).or_default() += 1;
                    if sample.len() < 8 && sample_bytes < 2048 {
                        let bytes = diagnostic.to_string().len();
                        if bytes <= 2048 - sample_bytes {
                            sample.push(diagnostic.clone());
                            sample_bytes += bytes;
                        }
                    }
                }
                // Current-source conflict evidence is not an advisory sample.
                _ => essential.push(diagnostic.clone()),
            }
        }
        let count: usize = counts.values().sum();
        serde_json::json!({
            "advisory_count": count, "counts_by_kind": counts,
            "sample_complete": sample.len() == count, "sample": sample,
            "diagnostics": essential, "recovery_json_pointer": "/diagnostics",
        })
    }

    pub(crate) fn model_text(&self) -> String {
        self.model_text_with_diagnostics(true)
    }

    fn model_text_with_diagnostics(&self, include_diagnostics: bool) -> String {
        let with_diagnostics = |message: &str| {
            if self.diagnostics.is_empty() || !include_diagnostics {
                message.to_string()
            } else {
                format!("{message} {ADVISORY_DIAGNOSTICS}{}", self.diagnostic_display())
            }
        };
        let mut text = match (self.success, self.outcome) {
            (false, _) | (true, PatchOutcome::Failed) => failed_patch_text(&self.text, self.retry.as_ref()),
            (true, PatchOutcome::Unchanged) => codex_apply_patch::UNCHANGED_SUMMARY.to_string(),
            (true, PatchOutcome::Committed) => with_diagnostics(PATCH_COMMITTED),
            (true, PatchOutcome::Unknown) => with_diagnostics(
                PATCH_EFFECTS_UNKNOWN,
            ),
        };
        if let Some(failure) = self.failure() {
            text.push_str(&format!("\n{}", failure.model_message()));
        }
        text.push_str(&format!("\nOperation: {} ({}).", self.operation_id, self.outcome.as_str()));
        text.push_str(PUBLICATION_SCOPE);
        if !self.manifest.is_empty() {
            text.push_str(&format!("\nChange manifest: {}", serde_json::json!(self.manifest)));
        }
        // Failure text already renders typed mismatch evidence; add only
        // advisories about changes that remain committed.
        if !self.success && include_diagnostics {
            let mut display = self.diagnostic_display();
            if display["advisory_count"].as_u64().is_some_and(|count| count > 0)
                && let Some(fields) = display.as_object_mut()
            {
                fields.remove("diagnostics");
                text.push_str(&format!("\n{ADVISORY_DIAGNOSTICS}{display}"));
            }
        }
        if !self.changes_exact {
            text.push_str(
                CHANGES_NOT_EXACT,
            );
        }

        if !self.changes.is_empty() {
            text.push_str(APPLIED_CHANGES_HEADING);
            let changes = self
                .changes
                .iter()
                .cloned()
                .map(|mut change| {
                    if let Some(fields) = change.as_object_mut()
                        && fields.remove("overwritten_move_content").is_some()
                    {
                        fields.insert(
                            "destination_recovery_json_pointer".into(),
                            "/changes".into(),
                        );
                    }
                    change
                })
                .collect::<Vec<_>>();
            text.push_str(&serde_json::json!(changes).to_string());
        }
        text
    }

    pub(crate) fn structured_result(&self) -> JsonValue {
        let mut result = serde_json::json!({
            "success": self.success,
            "operation_id": self.operation_id,
            "outcome": self.outcome.as_str(),
            "multi_file_atomic": false,
            "text": self.text,
            "changes": self.changes,
            "manifest": self.manifest,
            "changes_exact": self.changes_exact,
            "diagnostics": self.diagnostics,
        });
        if let Some(retry) = &self.retry {
            result["retry"] = retry.clone();
        }
        if let Some(failure) = self.failure() {
            result["tool_failure"] = serde_json::json!(failure);
        }

        result
    }
}

impl ToolOutput for ApplyPatchToolOutput {
    fn patch_measurement(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "operationId": self.operation_id,
            "outcome": self.outcome.as_str(),
            "success": self.success,
            "changesExact": self.changes_exact,
            "changes": self.changes.len(),
            "insertedLines": self.inserted_lines,
            "removedLines": self.removed_lines,
            "basis": "reported_delta_sections_not_net_diff_or_displaced_move_targets",
        }))
    }

    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        self.failure()
    }

    fn requires_canonical_artifact(&self) -> bool {
        !self.diagnostics.is_empty()
            || self
                .changes
                .iter()
                .any(|change| change.get("overwritten_move_content").is_some())
    }

    fn code_mode_failure_is_error(&self) -> bool {
        // Patch failures are structured results so JavaScript can inspect the
        // applied delta and repair a retained patch without losing its receipt.
        false
    }

    fn log_preview(&self) -> String {
        telemetry_preview(&self.text)
    }

    fn success_for_logging(&self) -> bool {
        self.success
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.structured_result()))
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        Some(ToolOutputProjectionMetadata {
            outcome: self.outcome_for_logging(),
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            // The projection's essential fields already retain the complete
            // diagnostic display. Do not repeat that JSON inside selected text.
            spillable_text: vec![self.model_text_with_diagnostics(false).into()],
            essential_inline: serde_json::json!({
                "success": self.success,
                "operation_id": self.operation_id,
                "outcome": self.outcome.as_str(),
                "multi_file_atomic": false,
                "changes_count": self.changes.len(),
                "manifest_count": self.manifest.len(),
                "manifest_recovery_json_pointer": "/manifest",
                "changes_exact": self.changes_exact,
                "retry": self.retry,
                "diagnostics": self.diagnostic_display(),
                "tool_failure": self.failure(),
            }),
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            // Canonical JSON indexes every change automatically when spilled.
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        function_tool_response(
            call_id,
            payload,
            vec![FunctionCallOutputContentItem::InputText {
                text: self.model_text(),
            }],
            Some(self.success),
        )
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.structured_result())
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.structured_result()
    }
}

/// Text-only projections carry the retry receipt inline. The structured result
/// already has it as `retry`, so embedding it in `text` too would repeat it.
pub(crate) fn failed_patch_text(text: &str, retry: Option<&JsonValue>) -> String {
    match retry {
        Some(receipt) => format!("{text}\nRetained patch retry: {receipt}"),
        None => text.to_string(),
    }
}
