//! Owns when a reserved validation attempt counts as started.

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::sandboxing::ToolCtx;
use super::reservation_owner;

const VALIDATION_MAY_HAVE_STARTED: &str =
    "Validation already crossed the possible-start boundary for this call. The checkpoint does not prove a process was launched. Use the attached read_file lookup for the recorded owner and receipt. Resume only an owner-issued live handle. If there is no handle or terminal receipt, leave the check unresolved. Do not relaunch.";

// A preliminary lookup only. Recheck the state under the checkpoint guard before launch.
fn policy_attempt_owner(ctx: &ToolCtx) -> Option<String> {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    let budget = &ctx.turn.full_suite_budget;
    (budget.reserved_for(&owner) || budget.started_for(&owner)).then_some(owner)
}

pub(crate) async fn acquire_execution_resources(
    ctx: &ToolCtx,
    command: &[String],
    cwd: Option<&std::path::Path>,
    prepared_launch: Option<(&[String], &std::collections::HashMap<String, String>)>,
) -> Result<Option<crate::validation_resources::ValidationResourceLease>, String> {
    if policy_attempt_owner(ctx).is_none() {
        return Ok(None);
    }
    let Some(cwd) = cwd else { return Ok(None); };
    crate::validation_resources::acquire_python_test_resource(command, cwd, prepared_launch).await
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ValidationAdmissionError {
    #[error("validation root turn is no longer active")]
    InactiveRoot,
    #[error("validation belongs to a different root turn")]
    DifferentRoot,
    #[error("{0}")]
    Other(String),
}

impl From<String> for ValidationAdmissionError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Checkpoint consumption before launch. Only proven nonexecution permits retry.
pub(crate) async fn begin_policy_attempt(ctx: &ToolCtx) -> Result<(), ValidationAdmissionError> {
    let Some(owner) = policy_attempt_owner(ctx) else { return Ok(()); };
    let budget = &ctx.turn.full_suite_budget;
    let checkpoint = budget.owned_checkpoint_guard().await;
    if budget.started_for(&owner) {
        let lookup = crate::session::resume_inventory::inspection(serde_json::json!({
            "call_id": ctx.call_id,
        }));
        return Err(ValidationAdmissionError::Other(
            format!("{VALIDATION_MAY_HAVE_STARTED}\n{lookup}"),
        ));
    }
    if !budget.reserved_for(&owner) {
        return Ok(());
    }
    budget.start(&owner)?;
    let session = std::sync::Arc::clone(&ctx.session);
    let turn = std::sync::Arc::clone(&ctx.turn);
    let call_id = ctx.call_id.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (launch_tx, launch_rx) = tokio::sync::oneshot::channel();
    // Once started, the checkpoint owner must outlive a cancelled observer.
    // Finish any accepted writes before publishing the compensating checkpoint.
    drop(ctx.session.terminal_tasks.spawn(async move {
        let _checkpoint = checkpoint;
        match persist_policy_checkpoint(&session, &turn).await {
            Ok(()) => {
                if ready_tx.send(Ok(())).is_ok() && launch_rx.await.is_ok() {
                    return;
                }
                settle_policy_attempt_not_spawned(&session, &turn, &owner, &call_id).await;
            }
            Err(error) => {
                settle_policy_attempt_not_spawned(&session, &turn, &owner, &call_id).await;
                let _ = ready_tx.send(Err(error));
            }
        }
    }));
    let owner_stopped = || "validation admission checkpoint owner stopped before launch".to_string();
    ready_rx.await.map_err(|_| owner_stopped())??;
    // No suspension between accepting launch custody and returning to the
    // runtime. After this handoff only the launcher can prove nonexecution.
    launch_tx.send(()).map_err(|_| owner_stopped())?;
    Ok(())
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "The checkpoint guard serializes the budget transition with its durable publication"
)]
pub(crate) async fn policy_attempt_not_started(ctx: &ToolCtx) {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    if !ctx.turn.full_suite_budget.started_for(&owner) {
        return;
    }
    let _checkpoint = ctx.turn.full_suite_budget.checkpoint_guard().await;
    settle_policy_attempt_not_spawned(&ctx.session, &ctx.turn, &owner, &ctx.call_id).await;
}

/// The caller holds the shared checkpoint guard and has proved nonexecution.
async fn settle_policy_attempt_not_spawned(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    owner: &str,
    call_id: &str,
) {
    turn.full_suite_budget.acknowledge_not_spawned(owner);
    persist_policy_settlement(
        session, turn, call_id, "failed to persist the validation attempt as not spawned",
    ).await;
}

/// Only the original command's terminal owner may publish retry eligibility.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Serializes confirmed interruption with validation launch checkpoints"
)]
pub(crate) async fn policy_attempt_interrupted(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    call_id: &str,
) {
    let _checkpoint = turn.full_suite_budget.checkpoint_guard().await;
    let owner = reservation_owner(session, turn, call_id);
    if turn.full_suite_budget.confirm_compilation_interruption(&owner) {
        persist_policy_settlement(
            session, turn, call_id, "failed to persist confirmed validation interruption",
        ).await;
    }
}

/// Unlike launch admission, settlement must correct the local copy even if the root is unavailable.
async fn persist_policy_settlement(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    call_id: &str,
    failure: &'static str,
) {
    let root_result = session.services.agent_control.persist_root_validation_checkpoint(turn).await
        .map_err(|error| error.to_string());
    let local_result = persist_local_policy_checkpoint(session, turn).await;
    for error in [root_result, local_result].into_iter().filter_map(Result::err) {
        tracing::warn!(target: super::LOG_TARGET, %error, %call_id, "{failure}");
    }
}

async fn persist_policy_checkpoint(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
) -> Result<(), ValidationAdmissionError> {
    session.services.agent_control.persist_root_validation_checkpoint(turn).await?;
    persist_local_policy_checkpoint(session, turn).await.map_err(Into::into)
}

async fn persist_local_policy_checkpoint(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
) -> Result<(), String> {
    let item = turn.to_turn_context_item_async().await;
    // This checkpoint gates an external effect and is read again on resume.
    // Readable bytes alone are not enough to publish its admission.
    session.persist_rollout_items_then_sync(&[
        codex_protocol::protocol::RolloutItem::TurnContext(item),
    ]).await.map_err(|error| format!("validation admission checkpoint failed before launch: {error}"))
}
