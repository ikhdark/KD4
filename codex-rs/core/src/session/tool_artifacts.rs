//! Recording, auditing and reusing the origin of a protected tool artifact.

use super::*;
use codex_tool_artifacts::ArtifactAccess;
use codex_tools::CanonicalToolResult;
use crate::tools::command_output_artifact::CanonicalOutputArtifact;
use super::tool_history_evidence::RECONCILIATION_GATE_OPEN;

const HISTORY_NOT_DURABLE: &str = "completed-tool history is not durable";

/// The saved output of finished commands by call. The history records other results only.
#[derive(Default)]
struct CommandLogs(std::sync::Mutex<HashMap<String, String>>);

const MAX_COMMAND_LOGS: usize = 1024;

impl Session {
    pub(crate) fn note_command_log(&self, call_id: &str, artifact_id: String) {
        let logs = self.session_extension_data().get_or_init(CommandLogs::default);
        let mut logs = logs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if logs.len() >= MAX_COMMAND_LOGS {
            logs.clear();
        }
        logs.insert(call_id.to_owned(), artifact_id);
    }

    /// The one saved result that a call of this thread left.
    pub(crate) async fn artifact_of_call(&self, call_id: &str) -> Option<String> {
        let log = self.session_extension_data().get::<CommandLogs>().and_then(|logs| {
            logs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(call_id).cloned()
        });
        match log {
            Some(id) => Some(id),
            None => self.state.lock().await.history.tool_history_state_ref().artifact_of_call(call_id),
        }
    }
}

/// Why `Session::retain_exact_source` kept nothing. Callers own the error text.
pub(crate) enum ExactSourceError {
    /// The bytes are not durable in full.
    Incomplete(CanonicalOutputArtifact),
    /// The artifact exists, but its origin could not be recorded.
    Registration(CodexErr),
}

/// Missing owners or incomplete log metadata do not establish a conflict.
/// A match compares the recorded fields only, not historical authenticity.
pub(super) fn recorded_identity_match(
    audit: &Value,
    bytes: Option<u64>,
    sha256: Option<&str>,
) -> Option<bool> {
    if audit["access"] != ArtifactAccess::Readable.as_str() {
        return None;
    }
    let observed = &audit["identity"];
    let size = bytes.zip(observed["canonical_bytes"].as_u64());
    let digest = sha256.zip(observed["canonical_sha256"].as_str());
    if size.is_some_and(|(a, b)| a != b) || digest.is_some_and(|(a, b)| a != b) {
        return Some(false);
    }
    (size.is_some() && digest.is_some()).then_some(true)
}

impl Session {
    pub(super) async fn acquire_tool_history_io_permit(
        &self,
    ) -> CodexResult<(
        tokio::sync::SemaphorePermit<'_>,
        tokio::sync::SemaphorePermit<'_>,
    )> {
        let reconciliation_permit = self
            .tool_history_reconciliation_gate
            .acquire()
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!(
                    "completed-tool history reconciliation gate closed: {error}"
                ))
            })?;
        self.tool_history_persistence
            .drain()
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!("{HISTORY_NOT_DURABLE}: {error}"))
            })?;
        let io_permit = self.tool_history_io_gate.acquire().await.map_err(|error| {
            CodexErr::Fatal(format!("completed-tool history I/O gate closed: {error}"))
        })?;
        Ok((reconciliation_permit, io_permit))
    }

    /// A failed write stays recorded until another one succeeds. A checkpoint writes everything that
    /// is still missing, so the turn ends only when that fails as well.
    pub(crate) async fn ensure_tool_history_persistence(&self) -> CodexResult<()> {
        let Err(error) = self.tool_history_persistence.check_failure() else { return Ok(()) };
        tracing::warn!(target: "codex_core::session", %error, "a write of the completed-tool history failed; writing all of it once more");
        self.flush_tool_history_persistence().await
            .map_err(|error| CodexErr::Fatal(format!("{HISTORY_NOT_DURABLE}: {error}")))
    }

    pub(crate) async fn register_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) {
        if let Err(error) = self
            .try_register_tool_artifact_origin(artifact_id, call_id, bytes, sha256)
            .await
        {
            tracing::warn!(target: "codex_core::session", %error, "failed to register artifact provenance");
        }
    }

    /// Required recovery handles must not be published if protection or owner
    /// registration fails. Best-effort tool provenance uses the wrapper above.
    pub(crate) async fn try_register_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) -> CodexResult<()> {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("{RECONCILIATION_GATE_OPEN}");
        };
        crate::tools::command_output_artifact::protect_active_tool_history_artifact(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
            &artifact_id,
            bytes,
            &sha256,
        )
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!("failed to protect artifact provenance: {error}"))
        })?;
        self.register_protected_tool_artifact_origin(artifact_id, call_id, bytes, sha256)
            .await
    }

    /// Create and register an immutable source without rehashing newly synced bytes.
    /// The creation owner protects its newly synced bytes in the same retention
    /// transaction; only inherited/attached artifacts need a second digest check.
    pub(crate) async fn create_source_snapshot_artifact(
        self: &Arc<Self>,
        call_id: String,
        canonical: Arc<codex_tools::CanonicalToolResult>,
        backing: Option<String>,
    ) -> crate::tools::command_output_artifact::CanonicalOutputArtifact {
        // The native creation owner detaches only after bounded stage admission.
        // Its completion keeps metadata, not the full source, through registration.
        let session = Arc::clone(self);
        let bytes = canonical.exact_bytes;
        let sha256 = canonical.sha256.clone();
        crate::tools::command_output_artifact::create_source_snapshot_artifact_with_completion(
            self.codex_home().await.as_path(), &self.thread_id.to_string(), &canonical, backing,
            move |artifact| async move {
                session.register_created_source_snapshot(call_id, bytes, sha256, artifact).await
            },
        ).await
    }

    async fn register_created_source_snapshot(
        &self,
        call_id: String,
        bytes: u64,
        sha256: String,
        mut artifact: crate::tools::command_output_artifact::CanonicalOutputArtifact,
    ) -> crate::tools::command_output_artifact::CanonicalOutputArtifact {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("{RECONCILIATION_GATE_OPEN}");
        };
        if artifact.complete
            && let Some(id) = artifact.artifact_id()
        {
            let home = self.codex_home().await;
            // Reconciliation may have removed the unregistered marker while
            // staging ran. Fall back to strict protection in that uncommon case;
            // never serialize unrelated source staging behind this session gate.
            let protection = crate::tools::command_output_artifact::created_source_snapshot_is_protected(
                &home, &self.thread_id.to_string(), &id,
            ).await;
            let protected = match protection {
                Ok(true) => Ok(()),
                Ok(false) => crate::tools::command_output_artifact::protect_active_tool_history_artifact(
                    &home, &self.thread_id.to_string(), &id, bytes, &sha256,
                ).await,
                Err(error) => Err(error),
            };
            let registration = match protected {
                Ok(()) => self.register_protected_tool_artifact_origin(
                    id, call_id, bytes, sha256,
                ).await,
                Err(error) => Err(CodexErr::Fatal(error)),
            };
            if let Err(error) = registration {
                artifact.complete = false;
                artifact.error = Some(error.to_string());
            }
        }
        artifact
    }

    // Caller holds tool_history_reconciliation_gate and owns verified protection.
    async fn register_protected_tool_artifact_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    ) -> CodexResult<()> {
        let mutation = crate::tool_history::ToolHistoryMutation::RegisterArtifactOrigin {
            artifact_id,
            call_id,
            bytes,
            sha256,
        };
        let prepared = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        self.publish_required_tool_history_mutation(prepared, "internal artifact provenance")
            .await
            .map_err(|error| CodexErr::Fatal(format!("failed to enqueue internal artifact provenance: {error}")))
    }

    pub(super) async fn audit_history_artifact(
        &self,
        home: &std::path::Path,
        id: &str,
        recovery_bytes: usize,
        descendants: &mut Option<Vec<ThreadId>>,
    ) -> Value {
        let (mut audit, _) = crate::tools::command_output_artifact::audit_tool_output_reference(
            home, &self.thread_id.to_string(), id, recovery_bytes,
        ).await;
        // History can reference a descendant's handle. Reuse one bounded
        // lineage lookup per batch; recovery still verifies access itself.
        crate::tools::handlers::audit_at_readable_owner(self, home, &mut audit, id, recovery_bytes, descendants).await;
        audit
    }

    pub(crate) async fn reusable_tool_artifact(
        &self,
        call_id: &str,
        bytes: u64,
        sha256: &str,
    ) -> Option<String> {
        self.state
            .lock()
            .await
            .tool_history_state_ref()
            .reusable_artifact_for_origin(call_id, bytes, sha256)
    }

    pub(crate) async fn source_snapshot_backing(&self, bytes: u64, sha256: &str) -> Option<String> {
        self.state.lock().await.tool_history_state_ref().source_snapshot_backing(bytes, sha256)
    }

    /// Keep one exact text as a protected artifact of this thread and return its
    /// ID. An equal text under the same `origin` keeps the artifact it has.
    pub(crate) async fn retain_exact_source(
        &self,
        origin: &str,
        canonical: &CanonicalToolResult,
    ) -> Result<String, ExactSourceError> {
        if let Some(id) = self
            .reusable_protected_tool_artifact(origin, canonical.exact_bytes, &canonical.sha256)
            .await
        {
            return Ok(id);
        }
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
            canonical,
        )
        .await;
        let retained_in_full = artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty();
        let Some(id) = artifact.artifact_id().filter(|_| retained_in_full) else {
            return Err(ExactSourceError::Incomplete(artifact));
        };
        self.try_register_tool_artifact_origin(
            id.clone(),
            origin.to_string(),
            canonical.exact_bytes,
            canonical.sha256.clone(),
        )
        .await
        .map_err(ExactSourceError::Registration)?;
        Ok(id)
    }

    /// Reuse only a still-authenticated, protected artifact. A stale ledger
    /// entry must not prevent retaining the exact source again under a new ID.
    pub(crate) async fn reusable_protected_tool_artifact(
        &self,
        call_id: &str,
        bytes: u64,
        sha256: &str,
    ) -> Option<String> {
        let _permit = self.tool_history_reconciliation_gate.acquire().await.ok()?;
        let id = self.reusable_tool_artifact(call_id, bytes, sha256).await?;
        crate::tools::command_output_artifact::protect_active_tool_history_artifact(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
            &id,
            bytes,
            sha256,
        )
        .await
        .ok()?;
        Some(id)
    }
}
