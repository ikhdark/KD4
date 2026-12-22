//! Implements the MultiAgentV2 collaboration tool surface.

use crate::FunctionCallError;
use crate::agent::AgentStatus;
use self::target::resolve_agent_target;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::multi_agents_common::*;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::AgentPath;
use codex_protocol::items::CollabAgentTool;
use codex_protocol::items::CollabAgentToolCallItem;
use codex_protocol::items::CollabAgentToolCallStatus;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_tools::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;

pub(crate) use interrupt_agent::Handler as InterruptAgentHandler;
pub(crate) use list_agents::Handler as ListAgentsHandler;
pub(crate) use message_tool::FollowupTaskHandler;
pub(crate) use message_tool::SendMessageHandler;
pub(crate) use message_tool::ancestor_refusal;
pub(crate) use resource_lock::Handler as AgentLockHandler;
pub(crate) use spawn::Handler as SpawnAgentHandler;
pub(crate) use task::AbandonAgentTaskHandler;
pub(crate) use task::AmendAgentTaskHandler;
pub(crate) use task::GetAgentPartialResultHandler;
pub(crate) use task::GetAgentTaskHandler;
pub(crate) use task::GroupAgentFindingsHandler;
pub(crate) use task::PublishAgentPartialResultHandler;
pub(crate) use task::SetAgentGateHandler;
pub(crate) use task::SubmitAgentReceiptHandler;
pub(crate) use task::WaiveAgentGateHandler;
pub(crate) use wait::Handler as WaitAgentHandler;

// Pass-through JSON only. Wait leaves response success unspecified; metadata
// and canonical recovery can differ by producer even with the same wire shape.
macro_rules! json_output_methods {
    ($tool_name:expr, $response_success:expr) => {
        fn log_preview(&self) -> String {
            tool_output_json_text(self, $tool_name)
        }

        fn success_for_logging(&self) -> bool {
            true
        }

        fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
            tool_output_response_item(call_id, payload, self, $response_success, $tool_name)
        }

        fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
            tool_output_code_mode_result(self, $tool_name)
        }
    };
}

macro_rules! impl_json_output {
    ($output:ty, $tool_name:expr) => {
        impl ToolOutput for $output {
            json_output_methods!($tool_name, Some(true));

            fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
                tool_output_projection_metadata(self, self.success_for_logging())
            }
        }
    };
}

mod display;
mod interrupt_agent;
mod edit_intents;
pub(crate) use edit_intents::Handler as DeclareEditIntentsHandler;
mod list_agents;
mod message_tool;
mod resource_lock;
mod schema;
mod spawn;
mod task;
mod target;
pub(crate) mod wait;

struct ReportBudget(usize);

impl ReportBudget {
    fn charge(&mut self, value: &impl Serialize) -> bool {
        let Some(size) = crate::tools::context::encoded_size_at_most(value, self.0) else {
            return false;
        };
        self.0 -= size;
        true
    }
}

fn complete_snapshot_id(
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
async fn retain_snapshot(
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

enum ReportSnapshot {
    Agents,
    Receipts(usize),
}

impl ReportSnapshot {
    fn recovery(self, artifact_id: &str, bytes: u64, sha256: &str) -> JsonValue {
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

/// Only for correctable input errors known to precede the requested operation.
/// Preserve the handler's own reason instead of a schema re-explanation.
fn pre_effect_refusal(kind: &str, message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::handler_refusal(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        message,
        kind,
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskHealth {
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

fn task_store_error_detail(
    tool_name: &'static str,
    error: codex_agent_task_store::StoreError,
) -> String {
    task_store_failure_detail(tool_name, &error).unwrap_or_else(|| error.to_string())
}

/// Return a redacted diagnostic for storage failures only. A rejection of
/// the call itself (scope, state or argument validation) keeps its own error.
fn task_store_failure_detail(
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
    tracing::error!(tool_name, diagnostic_id, error = %error, "typed task store operation failed");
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
fn task_store_context_error(
    tool_name: &'static str,
    context: &str,
    error: codex_agent_task_store::StoreError,
) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "{context}: {}",
        task_store_error_detail(tool_name, error)
    ))
}

fn assignment_local_failure(error: &codex_agent_task_store::StoreError) -> bool {
    matches!(error, codex_agent_task_store::StoreError::Io(_)
        | codex_agent_task_store::StoreError::Json(_)
        | codex_agent_task_store::StoreError::CorruptData(_)
        | codex_agent_task_store::StoreError::AssignmentNotFound(_)
        | codex_agent_task_store::StoreError::AttemptNotFound(_))
}

pub(crate) async fn emit_sub_agent_activity(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    item: SubAgentActivityItem,
) {
    session
        .emit_turn_item_completed(turn, TurnItem::SubAgentActivity(item))
        .await;
}

pub(super) fn communication_from_tool_message(
    author: AgentPath,
    recipient: AgentPath,
    message: String,
) -> InterAgentCommunication {
    InterAgentCommunication::new_encrypted(
        author,
        recipient,
        Vec::new(),
        message,
        /*trigger_turn*/ true,
    )
}

pub(super) fn communication_from_plaintext_message(
    author: AgentPath,
    recipient: AgentPath,
    message: String,
) -> InterAgentCommunication {
    InterAgentCommunication::new(
        author,
        recipient,
        Vec::new(),
        message,
        /*trigger_turn*/ true,
    )
}

