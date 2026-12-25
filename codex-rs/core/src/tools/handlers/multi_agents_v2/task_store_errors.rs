//! Owns what a caller learns when the typed task store fails.

use serde::Serialize;

use crate::FunctionCallError;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TaskHealth {
    BindingChanged,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StorageReason {
    IncompatibleSchema,
    SchemaMigrationFailed,
    PersistedIntegrity,
    StoragePermissionDenied,
    StorageIo,
    StorageContention,
    StorageConstraintConflict,
    StorageDatabase,
}

pub(super) fn task_store_error_detail(
    tool_name: &'static str,
    error: codex_agent_task_store::StoreError,
) -> String {
    task_store_failure_detail(tool_name, &error).unwrap_or_else(|| error.to_string())
}

/// Return a redacted diagnostic for storage failures only. A rejection of
/// the call itself (scope, state or argument validation) keeps its own error.
pub(super) fn task_store_failure_detail(
    tool_name: &'static str,
    error: &codex_agent_task_store::StoreError,
) -> Option<String> {
    use codex_agent_task_store::StoreError;

    let retryable = error.is_retryable();
    let (kind, reason_code) = match error {
        StoreError::Migration(error) => {
            let reason = match error {
                sqlx::migrate::MigrateError::VersionMissing(_)
                | sqlx::migrate::MigrateError::VersionMismatch(_) => StorageReason::IncompatibleSchema,
                _ => StorageReason::SchemaMigrationFailed,
            };
            ("schema migration", reason)
        }
        StoreError::Json(_) => ("persisted record decoding", StorageReason::PersistedIntegrity),
        StoreError::CorruptData(_) => ("persisted state consistency", StorageReason::PersistedIntegrity),
        StoreError::Io(error) => {
            let reason = if error.kind() == std::io::ErrorKind::PermissionDenied {
                StorageReason::StoragePermissionDenied
            } else {
                StorageReason::StorageIo
            };
            ("storage I/O", reason)
        }
        StoreError::Sql(error) => {
            let reason = match error {
                _ if retryable => StorageReason::StorageContention,
                sqlx::Error::Database(database) => {
                    match database.code().and_then(|code| code.parse::<i32>().ok()).map(|code| code & 0xff) {
                        Some(3 | 8 | 23) => StorageReason::StoragePermissionDenied,
                        Some(10) => StorageReason::StorageIo,
                        Some(11 | 26) => StorageReason::PersistedIntegrity,
                        Some(19) => StorageReason::StorageConstraintConflict,
                        _ => StorageReason::StorageDatabase,
                    }
                }
                _ => StorageReason::StorageDatabase,
            };
            ("database", reason)
        }
        _ => return None,
    };
    // Keep storage details out of tool output, but retain the cause for diagnosis.
    let diagnostic_id = uuid::Uuid::now_v7().to_string();
    tracing::error!(target: super::LOG_TARGET, tool_name, diagnostic_id, error = %error, "typed task store operation failed");
    let recovery = serde_json::json!({
        "reason_code": reason_code, "retryable": retryable,
        "affected_scope": "requested_task_store_operation",
        "next_safe_action": if retryable { "inspect_committed_assignment_then_bounded_retry" }
            else if matches!(reason_code, StorageReason::IncompatibleSchema) { "use_compatible_runtime_preserve_database" }
            else { "retain_obligation_and_repair_affected_state_using_host_diagnostic" },
        "diagnostic_id": diagnostic_id,
    });
    if retryable {
        return Some(format!(
            "the typed task store is temporarily unavailable ({kind} failure; the cause is in the host log). This is not caused by the call's arguments. Recovery may succeed after availability changes; inspect retained assignment state before any retry, because a storage error does not prove that a mutation did not commit; recovery={recovery}"
        ));
    }
    // Say plainly that this is not the caller's mistake and will not clear on
    // a retry; a bare "unavailable" sent models into retry and re-plan rounds.
    Some(format!(
        "the typed task store is unavailable or contains invalid persisted state ({kind} failure; the cause is in the host log). This is not caused by the call's arguments, and repeating the call is not expected to succeed; recovery={recovery}"
    ))
}

/// A whole-call store failure behind the handler's context. Storage causes get
/// the same redacted recovery classification as spawn and task tools.
pub(super) fn task_store_context_error(
    tool_name: &'static str,
    context: &str,
    error: codex_agent_task_store::StoreError,
) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "{context}: {}",
        task_store_error_detail(tool_name, error)
    ))
}

pub(super) fn assignment_local_failure(error: &codex_agent_task_store::StoreError) -> bool {
    matches!(error, codex_agent_task_store::StoreError::Io(_)
        | codex_agent_task_store::StoreError::Json(_)
        | codex_agent_task_store::StoreError::CorruptData(_)
        | codex_agent_task_store::StoreError::AssignmentNotFound(_)
        | codex_agent_task_store::StoreError::AttemptNotFound(_))
}
