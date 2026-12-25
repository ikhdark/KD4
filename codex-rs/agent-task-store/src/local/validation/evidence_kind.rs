//! Owns the decision of which evidence kind a stored validation call proves.

use codex_protocol::validation::ValidationTerminalStatus;
use codex_protocol::validation::validate_direct_validation_values;

use super::super::*;

// Keep the historical row shape separate from live ValidationResult decoding:
// call identity is matched to the owning row, not re-admitted as a new wire ID.
#[allow(dead_code)]
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredValidationResult {
    argv: Vec<String>,
    covered_paths: Vec<String>,
    call_id: String,
    #[serde(default)]
    process_id: Option<String>,
    status: ValidationTerminalStatus,
    duration_ms: u64,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    failure_excerpt: Option<String>,
    #[serde(default)]
    raw_artifact_ref: Option<String>,
    #[serde(default)]
    raw_artifact_sha256: Option<String>,
}

pub(crate) fn verified_evidence_kind(
    call: &ValidationCall,
) -> Option<crate::CriterionEvidenceKind> {
    if !call.status.is_success() || call.evidence.end_epoch != Some(call.evidence.start_epoch) {
        return None;
    }
    if let Some(inspection) = call.evidence.validation_result.as_ref().and_then(|value| {
        serde_json::from_value::<crate::SourceInspectionResult>(value.clone()).ok()
    }) {
        return (inspection.version == 1
            && inspection.kind == crate::CriterionEvidenceKind::SourceInspection.as_str()
            && inspection.call_id == call.call_id
            && crate::inspection_path(&call.command_summary) == Some(inspection.path.as_str())
            && inspection.source_sha256.len() == 64
            && inspection
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()))
        .then_some(crate::CriterionEvidenceKind::SourceInspection);
    }
    if let Some(result) = native_command_result(call) {
        return result.is_success(&call.call_id)
            .then_some(crate::CriterionEvidenceKind::ValidationExecution);
    }
    let result = call
        .evidence
        .validation_result
        .as_ref()
        .and_then(|result| serde_json::from_value::<StoredValidationResult>(result.clone()).ok())?;
    (result.call_id == call.call_id
        && result.status.is_success()
        && validate_direct_validation_values(&result.argv, &result.covered_paths).is_ok())
    .then_some(crate::CriterionEvidenceKind::ValidationExecution)
}

pub(in crate::local) fn native_command_result(call: &ValidationCall) -> Option<crate::NativeCommandResult> {
    serde_json::from_value(call.evidence.validation_result.as_ref()?.clone()).ok()
}
