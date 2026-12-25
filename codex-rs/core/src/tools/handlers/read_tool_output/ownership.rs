use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::command_output_artifact::ReadToolOutputError;
use crate::tools::command_output_artifact::find_other_thread_artifact_owner;
use crate::tools::context::ToolInvocation;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_BYTES;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_TOOL_NAME;
use codex_tool_artifacts::ArtifactAccess;
use codex_tool_artifacts::ArtifactAccessReason;
use codex_tool_artifacts::DESCENDANT_RECHECKED;
use codex_tool_artifacts::DO_NOT_REPLAY;
use codex_tool_artifacts::OWNERSHIP_CAVEAT;
use codex_tool_artifacts::PRIOR_OUTPUT;
use codex_tools::JsonToolOutput;
use serde_json::Value;

fn caller_owned_handle_instruction() -> String {
    format!(
        concat!(
            "The handle was found in the calling thread. ",
            "Audit or read it directly through read_tool_output without source_thread_id. {DO_NOT_REPLAY}",
        ),
        DO_NOT_REPLAY = DO_NOT_REPLAY,
    )
}

fn descendant_owned_handle_instruction() -> String {
    format!(
        concat!(
            "Audit or read it through read_tool_output with source_thread_id set to the owning descendant; ",
            "{DESCENDANT_RECHECKED} {DO_NOT_REPLAY}",
        ),
        DESCENDANT_RECHECKED = DESCENDANT_RECHECKED,
        DO_NOT_REPLAY = DO_NOT_REPLAY,
    )
}

fn descendant_owned_handle_message(
    artifact_id: impl std::fmt::Display,
    owner_thread_id: impl std::fmt::Display,
) -> String {
    format!(
        concat!(
            "artifact handle {artifact_id} was found in another thread ({owner_thread_id}, a descendant agent of this thread), not this one; {OWNERSHIP_CAVEAT}",
            "Cross-thread access requires verified descendant ownership. ",
            "To read it, call read_tool_output with source_thread_id \"{owner_thread_id}\" and artifact_id \"{artifact_id}\"; ",
            "{DESCENDANT_RECHECKED} ",
            "{PRIOR_OUTPUT} {DO_NOT_REPLAY}",
        ),
        artifact_id = artifact_id,
        owner_thread_id = owner_thread_id,
        OWNERSHIP_CAVEAT = OWNERSHIP_CAVEAT,
        PRIOR_OUTPUT = PRIOR_OUTPUT,
        DESCENDANT_RECHECKED = DESCENDANT_RECHECKED,
        DO_NOT_REPLAY = DO_NOT_REPLAY,
    )
}

/// Audit through the same owners as recovery. This is a point-in-time access
/// observation, not content delivery, semantic evidence or a retention lease.
pub(super) async fn audit_evidence_handle(
    invocation: &ToolInvocation,
    artifact_id: &str,
    source_thread_id: codex_protocol::ThreadId,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    let home = invocation.step_context.turn.config.codex_home.as_path();
    let thread_id = source_thread_id.to_string();
    let (mut audit, command_log) =
        crate::tools::command_output_artifact::audit_tool_output_reference(
            home, &thread_id, artifact_id, READ_TOOL_OUTPUT_MAX_BYTES,
        ).await;
    let owner_routed =
        route_audit_to_readable_owner(&invocation.session, &mut audit, artifact_id, &mut None)
            .await;
    let readable = audit["access"] == ArtifactAccess::Readable.as_str();
    let directory = home.join(if command_log { "command-output" } else { "tool-output" }).join(&thread_id);
    audit["retention"]["pressure"] = crate::tools::command_output_artifact::pressure::audit(
        directory, artifact_id.to_string(),
    ).await;
    if source_thread_id == invocation.session.thread_id {
        let history = invocation.session.clone_history().await;
        audit["retention"]["recovery_obligation"] = history.tool_history_state_ref()
            .retention_recovery_obligation(artifact_id);
    } else if !owner_routed && audit["recovery"]["arguments"].is_object() {
        // An owner route already names the thread to read; do not repoint it.
        audit["recovery"]["arguments"]["source_thread_id"] = serde_json::json!(source_thread_id);
    }
    let output = JsonToolOutput::with_success(audit, Some(readable)).with_code_mode_failure_as_data();
    crate::tools::context::ensure_exact_model_delivery(&output, invocation)?;
    Ok(boxed_tool_output(output))
}

/// Shared by handle audits and compaction pins. The storage owner sees neither
/// the calling thread nor spawn lineage, so a `different_owner` audit advises
/// against a handle the caller can read: its own (audited through a foreign
/// `source_thread_id`) or a known live descendant's. Name that route instead.
/// Every other outcome, including an unknown relation, is left untouched.
/// `descendants` reuses one bounded relation lookup across a caller's audits.
pub(crate) async fn route_audit_to_readable_owner(
    session: &Session,
    audit: &mut Value,
    artifact_id: &str,
    descendants: &mut Option<Vec<codex_protocol::ThreadId>>,
) -> bool {
    if audit["reason"] != ArtifactAccessReason::DifferentOwner.as_str() {
        return false;
    }
    let Some(owner_thread_id) = audit["owner_thread_id"].as_str().map(str::to_string) else {
        return false;
    };
    let (arguments, instruction, message) = match owner_relation(session, &owner_thread_id, descendants).await {
        OwnerRelation::Unknown => return false,
        OwnerRelation::Caller => (
            serde_json::json!({"artifact_id": artifact_id, "audit_only": true}),
            caller_owned_handle_instruction(),
            caller_owned_handle_message(&owner_thread_id),
        ),
        OwnerRelation::Descendant => (
            serde_json::json!({"artifact_id": artifact_id, "source_thread_id": owner_thread_id, "audit_only": true}),
            descendant_owned_handle_instruction(),
            ReadToolOutputError::OwnedByOtherThread {
                owner_thread_id: owner_thread_id.clone(),
                known_descendant: true,
            }.for_model(),
        ),
    };
    audit["recovery"] = serde_json::json!({
        "tool": READ_TOOL_OUTPUT_TOOL_NAME,
        "owner_thread_id": owner_thread_id,
        "arguments": arguments,
        "instruction": instruction,
    });
    audit["message"] = message.into();
    true
}

// Ownership diagnosis must not turn a failed lookup into a long wait.
const ARTIFACT_OWNER_RELATION_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// A handle missing from this thread may still be retained by the thread that
/// produced it, such as a subagent. Name that owner instead of reporting
/// expiry; recovery itself stays confined to the calling thread.
/// Under a foreign `source_thread_id` only an owner the caller can read is
/// named: the caller itself or a known live descendant. Otherwise the storage
/// owner's expiry answer stands.
pub(super) async fn missing_artifact_error(
    invocation: &ToolInvocation,
    artifact_id: &str,
    source_thread_id: codex_protocol::ThreadId,
) -> String {
    let session = &invocation.session;
    let Some(owner_thread_id) = find_other_thread_artifact_owner(
        invocation.step_context.turn.config.codex_home.as_path(),
        &source_thread_id.to_string(),
        artifact_id,
    )
    .await
    else {
        return ReadToolOutputError::Expired.for_model();
    };
    let known_descendant = match owner_relation(session, &owner_thread_id, &mut None).await {
        OwnerRelation::Caller => return caller_owned_handle_message(&owner_thread_id),
        OwnerRelation::Descendant => true,
        OwnerRelation::Unknown if source_thread_id != session.thread_id => {
            return ReadToolOutputError::Expired.for_model();
        }
        OwnerRelation::Unknown => false,
    };
    ReadToolOutputError::OwnedByOtherThread {
        owner_thread_id,
        known_descendant,
    }
    .for_model()
}

// A handle the caller owns, addressed through a foreign `source_thread_id`.
fn caller_owned_handle_message(owner_thread_id: &str) -> String {
    format!(
        concat!(
            "artifact handle was found in the calling thread ({owner_thread_id}), not the named source thread; {OWNERSHIP_CAVEAT}",
            "To recover it, call read_tool_output again with the same arguments but without source_thread_id. ",
            "{PRIOR_OUTPUT} {DO_NOT_REPLAY}",
        ),
        owner_thread_id = owner_thread_id,
        OWNERSHIP_CAVEAT = OWNERSHIP_CAVEAT,
        PRIOR_OUTPUT = PRIOR_OUTPUT,
        DO_NOT_REPLAY = DO_NOT_REPLAY,
    )
}

/// `compare_artifacts` and `line_map` read only the calling thread's namespace,
/// so the storage owner reports a known live descendant's handle as expired
/// and invites a producer replay. Audit the handles in the tool's load order;
/// the first one the calling thread cannot read is the one that failed. Name
/// the `read_tool_output` route when its owner is a known live descendant.
/// Every other outcome, including a non-descendant owner or an unknown
/// relation, keeps the storage owner's answer.
pub(in super::super) async fn thread_confined_artifact_error(
    invocation: &ToolInvocation,
    artifact_ids: [&str; 2],
    error: ReadToolOutputError,
) -> String {
    if error != ReadToolOutputError::Expired {
        return error.for_model();
    }
    let home = invocation.step_context.turn.config.codex_home.as_path();
    let thread_id = invocation.session.thread_id.to_string();
    for artifact_id in artifact_ids {
        let (mut audit, _) = crate::tools::command_output_artifact::audit_tool_output_reference(
            home,
            &thread_id,
            artifact_id,
            READ_TOOL_OUTPUT_MAX_BYTES,
        )
        .await;
        if audit["access"] == ArtifactAccess::Readable.as_str() {
            continue;
        }
        if route_audit_to_readable_owner(&invocation.session, &mut audit, artifact_id, &mut None)
            .await
            && let Some(owner_thread_id) =
                audit["recovery"]["arguments"]["source_thread_id"].as_str()
        {
            return descendant_owned_handle_message(artifact_id, owner_thread_id);
        }
        break;
    }
    error.for_model()
}

enum OwnerRelation {
    Caller,
    Descendant,
    Unknown,
}

/// Only a positive relation can suggest a recovery route. Reuse a caller's
/// bounded lookup across audits, never as authorization for the read itself.
async fn owner_relation(
    session: &Session,
    owner_thread_id: &str,
    descendants: &mut Option<Vec<codex_protocol::ThreadId>>,
) -> OwnerRelation {
    let Ok(owner) = codex_protocol::ThreadId::from_string(owner_thread_id) else {
        return OwnerRelation::Unknown;
    };
    if owner == session.thread_id {
        return OwnerRelation::Caller;
    }
    if descendants.is_none() {
        *descendants = Some(known_live_descendants(session).await);
    }
    if descendants.as_ref().is_some_and(|known| known.contains(&owner)) {
        OwnerRelation::Descendant
    } else {
        OwnerRelation::Unknown
    }
}

/// The same relation as a set, without the calling thread that the live
/// subtree lists first. Empty when the graph is unavailable or slow.
async fn known_live_descendants(session: &Session) -> Vec<codex_protocol::ThreadId> {
    tokio::time::timeout(
        ARTIFACT_OWNER_RELATION_TIMEOUT,
        session
            .services
            .agent_control
            .list_live_agent_subtree_thread_ids(session.thread_id),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
    .into_iter()
    .filter(|known| *known != session.thread_id)
    .collect()
}

pub(super) async fn authorize_owner(
    invocation: &ToolInvocation,
    source_thread_id: codex_protocol::ThreadId,
) -> Result<bool, FunctionCallError> {
    let foreign_source = source_thread_id != invocation.session.thread_id;
    if foreign_source {
        // Possession of a child-private ID is not authority. Verify persisted
        // spawn lineage, without waking or asking the producer to run again.
        let subtree = invocation.session.services.agent_control
            .list_live_agent_subtree_thread_ids(invocation.session.thread_id).await
            .map_err(|error| FunctionCallError::RespondToModel(format!("cannot authorize artifact owner: {error}")))?;
        if !subtree.contains(&source_thread_id) {
            return Err(FunctionCallError::RespondToModel("source_thread_id must name this thread or its verified descendant; peer/ancestor/unrelated artifacts remain private".into()));
        }
    }
    Ok(foreign_source)
}
