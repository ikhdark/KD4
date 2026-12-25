//! Owns retaining omitted agent reports for exact recovery.

use std::sync::Arc;

use serde::Serialize;
use serde_json::Value as JsonValue;

pub(super) struct ReportBudget(pub(super) usize);

impl ReportBudget {
    pub(super) fn charge(&mut self, value: &impl Serialize) -> bool {
        let Some(size) = crate::tools::context::encoded_size_at_most(value, self.0) else {
            return false;
        };
        self.0 -= size;
        true
    }
}

pub(super) fn complete_snapshot_id(
    artifact: &crate::tools::command_output_artifact::CanonicalOutputArtifact,
    canonical: &codex_tools::CanonicalToolResult,
) -> Option<String> {
    artifact.artifact_id().filter(|_| {
        artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty()
    })
}

// The session owns protection and registration. Callers decide whether a
// failed retention requires an error, inline delivery or individual recovery.
pub(super) async fn retain_snapshot(
    session: &Arc<crate::session::Session>,
    call_id: String,
    canonical: &Arc<codex_tools::CanonicalToolResult>,
) -> Result<String, String> {
    let artifact = session
        .create_source_snapshot_artifact(call_id, Arc::clone(canonical), None)
        .await;
    complete_snapshot_id(&artifact, canonical)
        .ok_or_else(|| artifact.error.unwrap_or_else(|| "incomplete snapshot".into()))
}

pub(super) enum ReportSnapshot {
    Agents,
    Receipts(usize),
}

impl ReportSnapshot {
    pub(super) fn recovery(self, artifact_id: &str, bytes: u64, sha256: &str) -> JsonValue {
        let (pointer, count) = match self {
            Self::Agents => ("/agents", None),
            Self::Receipts(count) => ("/receipts", Some(count)),
        };
        let mut recovery = serde_json::json!({
            "tool": "read_tool_output",
            "arguments": {
                "artifact_id": artifact_id,
                "selectors": [{"kind": "json_pointer", "pointer": pointer}],
            },
        });
        if let Some(count) = count {
            recovery["receipt_count"] = count.into();
        }
        recovery["canonical_sha256"] = sha256.into();
        recovery["canonical_bytes"] = bytes.into();
        recovery
    }
}
