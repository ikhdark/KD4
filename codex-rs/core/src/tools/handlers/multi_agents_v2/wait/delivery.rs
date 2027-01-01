//! Owns publishing a wait result with its cursor as one recoverable delivery.

use codex_agent_task_store::WakeEventId;
use serde_json::json;

use crate::FunctionCallError;

use super::super::task_store_errors::task_store_context_error;
use super::WAIT_TRACE_TARGET;
use super::consumer::WaitConsumer;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::WaitAgentResult;
use super::result::decode_previous_delivery;

/// Finish every fallible hydration before acknowledgment. Retain the
/// exact prepared result before atomically publishing its cursor and
/// recovery receipt. A lost/interrupted response remains addressable
/// from the next ordinary wait, including after a restart.
///
/// Returns whether a delivery was committed; an unchanged cursor needs none.
pub(super) async fn publish_delivery(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    cursor: Option<WakeEventId>,
    result: &mut WaitAgentResult,
) -> Result<bool, EndedWait> {
    let (Some(store), Some(root)) = (consumer.store.as_ref(), consumer.root_session_id.as_deref()) else {
        return Ok(false);
    };
    let session = open.session;
    let turn = open.turn;
    let previous_delivery = open.before_delivery(
        store.automatic_wake_delivery(root.to_string(), consumer.agent_path.clone()),
        cursor
    ).await?.map_err(|error| task_store_context_error(
        "wait_agent", "agent_team/wait could not recover its prior delivery", error,
    ))?;
    result.previous_delivery = decode_previous_delivery(previous_delivery)?;
    let Some(next) = result.cursor.as_deref().map(WakeEventId::parse).transpose()
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
        .filter(|next| Some(*next) != cursor)
    else {
        return Ok(false);
    };
    // Keep the preceding artifact pointer in this retained result.
    // It is a bounded receipt, not an embedded result, and preserves
    // recovery across multiple interrupted responses.
    let retained = serde_json::to_value(&*result).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    // The cursor outlives tool-response delivery and history pruning.
    // Retain its recovery chain under that durable owner before CAS.
    let canonical = codex_tools::CanonicalToolResult::json(retained);
    let capture = PendingWakeArtifact::capture(session, &turn.config.codex_home, canonical);
    let mut retained_artifact = if open.deadline.is_some() {
        open.before_delivery(capture, cursor).await?
    } else {
        capture.await
    }.map_err(|error| FunctionCallError::RespondToModel(format!(
        "agent_team/wait delivery capture owner failed: {error}"
    )))?;
    if !retained_artifact.artifact.complete {
        return Err(FunctionCallError::RespondToModel("agent_team/wait could not retain its delivery; cursor unchanged".to_string()).into());
    }
    let artifact_id = retained_artifact.artifact.artifact_id().ok_or_else(|| FunctionCallError::RespondToModel("agent_team/wait retained delivery has no identity".to_string()))?;
    let recovery = codex_tool_artifacts::pointer_recovery_recipe(&artifact_id, "");
    let receipt = json!({
        "artifact_id": artifact_id,
        "thread_id": session.thread_id,
        "recovery": recovery,
    });
    let publish_error = |error| task_store_context_error(
        "wait_agent", "agent_team/wait could not publish its retained delivery", error,
    );
    let prepare = store.prepare_automatic_wake_delivery(
        root.to_string(), consumer.agent_path.clone(), cursor, next, receipt.to_string(),
    );
    let prepared = if open.deadline.is_some() {
        open.before_delivery(prepare, cursor).await?
    } else {
        prepare.await
    }.map_err(publish_error)?;
    // No await before handing off the admitted commit. The
    // tracked owner settles custody even if the handler is
    // aborted: committed or ambiguous results stay protected;
    // only a confirmed CAS loser can be released.
    let home = turn.config.codex_home.clone();
    let thread_id = session.thread_id.to_string();
    let published = session.terminal_tasks.spawn(async move {
        retained_artifact.retain();
        let published = prepared.commit().await.map_err(publish_error)?;
        if !published
            && let Some(id) = retained_artifact.artifact.id
        {
            crate::tools::command_output_artifact::release_unpublished_durable_receipt_artifact(
                &home, &thread_id, id,
            ).await.map_err(|error| {
                tracing::warn!(target: WAIT_TRACE_TARGET, %error, "agent_team/wait unpublished delivery cleanup failed");
                FunctionCallError::RespondToModel(format!(
                    "agent_team/wait unpublished delivery cleanup failed: {error}"
                ))
            })?;
        }
        Ok::<_, FunctionCallError>(published)
    }).await.map_err(|error| FunctionCallError::RespondToModel(format!(
        "agent_team/wait delivery commit owner failed: {error}"
    )))??;
    if !published {
        // Another wait of this agent delivered first and its cursor counts. This result is complete
        // in itself; the pointer leads to what the other wait retained.
        let winner = open.before_delivery(
            store.automatic_wake_delivery(root.to_string(), consumer.agent_path.clone()), cursor,
        ).await?.map_err(publish_error)?;
        result.previous_delivery = decode_previous_delivery(winner)?;
        return Ok(false);
    }
    Ok(true)
}

// A wait may stop observing capture while artifact I/O is still in
// progress. Keep a guard in the tracked producer and its returned value so
// a deadline or forced abort cannot strand an unpublished artifact.
pub(super) struct PendingWakeArtifact {
    pub(super) artifact: crate::tools::command_output_artifact::CanonicalOutputArtifact,
    cleanup: Option<(tokio_util::task::TaskTracker, std::path::PathBuf, String)>,
}

impl PendingWakeArtifact {
    pub(super) async fn capture(
        session: &crate::session::session::Session,
        home: &std::path::Path,
        canonical: codex_tools::CanonicalToolResult,
    ) -> Result<Self, tokio::sync::oneshot::error::RecvError> {
        let tracker = session.terminal_tasks.clone();
        let home = home.to_path_buf();
        let thread_id = session.thread_id.to_string();
        let (captured, receipt) = tokio::sync::oneshot::channel();
        session.terminal_tasks.spawn(async move {
            let artifact = crate::tools::command_output_artifact::create_durable_recovery_artifact(
                &home, &thread_id, &canonical,
            ).await;
            // If the receiver is gone, drop the guard before this producer
            // leaves the tracker so shutdown also owns the cleanup.
            let _ = captured.send(Self { artifact, cleanup: Some((tracker, home, thread_id)) });
        });
        receipt.await
    }

    pub(super) fn retain(&mut self) {
        self.cleanup = None;
    }
}

impl Drop for PendingWakeArtifact {
    fn drop(&mut self) {
        if !self.artifact.complete {
            return;
        }
        if let Some((tracker, home, thread_id)) = self.cleanup.take()
            && let Some(id) = self.artifact.id
        {
            tracker.spawn(async move {
                if let Err(error) = crate::tools::command_output_artifact::release_unpublished_durable_receipt_artifact(
                    &home, &thread_id, id,
                ).await {
                    tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "agent_team/wait abandoned delivery cleanup failed");
                }
            });
        }
    }
}
