//! Owns making the canonical output durable before it is reduced.

use std::sync::Arc;

use codex_tools::CanonicalToolResult;
use serde_json::Value;

use crate::tools::command_output_artifact::attach_canonical_output_artifact;
use super::ProjectionMaterialization;
use super::admission::admission_only_artifact_is_profitable;

#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_canonical(
    essential_inline: &Value,
    origin_call_id: &String,
    codex_home: &std::path::PathBuf,
    thread_id: &String,
    canonical: &CanonicalToolResult,
    canonical_artifact_required: bool,
    recovery_owner: Option<Arc<crate::session::Session>>,
    materialization: ProjectionMaterialization,
) -> Option<(codex_tool_artifacts::CanonicalOutputArtifact, String, bool)> {
    let lazy_inline_admission = materialization == ProjectionMaterialization::AdmissionOnly
        && !canonical_artifact_required
        && !admission_only_artifact_is_profitable(canonical);
    let persisted_artifact =
        if (materialization == ProjectionMaterialization::InlineCarrier && recovery_owner.is_none())
            || lazy_inline_admission {
            None
        } else {
            let existing_artifact_id = essential_inline
                .get("raw_output_artifact_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut artifact_created = recovery_owner.is_some() || existing_artifact_id.is_none();
            let artifact = if let Some(owner) = recovery_owner {
                owner.create_source_snapshot_artifact(origin_call_id.clone(), Arc::new(canonical.clone()), None).await
            } else if let Some(artifact_id) = existing_artifact_id {
                let attached = attach_canonical_output_artifact(codex_home, thread_id, &artifact_id, canonical)
                    .await;
            if attached.complete && attached.retained_bytes == canonical.exact_bytes {
                attached
            } else {
                // A cumulative stream and this poll's packet are different
                // coordinate spaces. Never weaken exact-byte attachment.
                artifact_created = true;
                crate::tools::command_output_artifact::create_tool_history_output_artifact(
                    codex_home,
                    thread_id,
                    canonical,
                )
                .await
            }
        } else {
            crate::tools::command_output_artifact::create_tool_history_output_artifact(
                codex_home,
                thread_id,
                canonical,
            )
            .await
        };
        let artifact_id = artifact.artifact_id();
        if let Some(artifact_id) = artifact_id
            && artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty()
            && (artifact_created
                || crate::tools::command_output_artifact::protect_active_tool_history_artifact(
                    codex_home,
                    thread_id,
                    &artifact_id,
                    canonical.exact_bytes,
                    &canonical.sha256,
                )
                .await
                .is_ok())
        {
            Some((artifact, artifact_id, artifact_created))
        } else {
            None
        }
    };
    persisted_artifact
}
