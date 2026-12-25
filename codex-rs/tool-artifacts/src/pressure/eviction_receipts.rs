//! Owns the bounded receipts of recent evictions.

use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;

use super::super::lock_retention_registry;
use super::super::normalized_retention_path;

const MAX_EVICTION_RECEIPTS: usize = 128;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvictionScope {
    Thread,
    Global,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvictionOutcome {
    Removed,
    PartialOrFailed,
}

impl EvictionOutcome {
    fn impact(self) -> &'static str {
        match self {
            Self::Removed => "retained_handle_unavailable",
            Self::PartialOrFailed => "retained_handle_may_be_incomplete",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct EvictionReason {
    pub(crate) scope: EvictionScope,
    pub(crate) artifact_count_limit: bool,
    pub(crate) logical_storage_byte_limit: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct EvictionReceipt {
    pub(super) path: PathBuf,
    pub(super) value: Value,
}

const REQUIRED_WORK_UNKNOWN: &str = "unknown; consult the owning history and original selectors";
const AFTER_EVICTION: &str =
    "Use already delivered output or inspect affected state; do not replay producer effects.";

/// Called only after writer/protection admission, and never for a missing file.
/// Receipt publication is advisory; it changes neither deletion nor recovery.
pub(crate) fn record_eviction(path: &Path, reason: EvictionReason, before: Value, outcome: EvictionOutcome) {
    let path = normalized_retention_path(path);
    let id = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let value = serde_json::json!({
        "artifact_id":id,
        "reason":reason,
        "outcome":outcome,
        "observed_at_unix_ms":std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).ok().map(|time| time.as_millis() as u64),
        "storage_before":before,
        // Last-link removal is not proof of physical release: other open
        // handles, allocation snapshots and filesystem metadata are separate.
        "physical_bytes_released":null,
        "affected_recovery_obligations":[{
            "artifact_id":id,
            "tool":"read_tool_output",
            "impact":outcome.impact(),
            "protected_history":false,
            "required_work":REQUIRED_WORK_UNKNOWN,
        }],
        "next_action":AFTER_EVICTION,
    });
    tracing::info!(target: "codex_retention_pressure",
        thread_id = %path.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy(),
        eviction = %value, "artifact retention eviction");
    let mut registry = lock_retention_registry();
    while registry.evictions.len() >= MAX_EVICTION_RECEIPTS {
        registry.evictions.pop_front();
    }
    registry
        .evictions
        .push_back(EvictionReceipt { path, value });
}
