//! Owns the waiting agent's own assignments: when they end a wait, and when an earlier read may stand.

use std::borrow::Cow;

use codex_agent_task_store::LeaseState;
use codex_agent_task_store::WakeEventId;

use crate::FunctionCallError;

use super::authority::HydratedAssignments;
use super::authority::hydrate_wait_owner_assignments;
use super::authority::wait_owner_is_settled;
use super::consumer::WaitConsumer;
use super::consumer::bound_attempt;
use super::dependencies::has_dependencies;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::Progress;

/// Whether anything but input can end this caller's wait: work it gave out, or prerequisites of its own.
pub(super) async fn has_own_work(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
) -> Result<bool, EndedWait> {
    let owners = read_owner_assignments(open, consumer, None).await?;
    if !owners.tasks.is_empty()
        || !owners.failures.is_empty()
        || !consumer.coordinator.unavailable_descendants().is_empty()
    {
        return Ok(true);
    }
    let caller = bound_attempt(open.session, open.turn);
    open.before_delivery(has_dependencies(consumer, caller), None).await
}

/// The owned assignments, once there is something in them to report, with the state revision they were read at.
pub(super) async fn reportable_owners(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    cursor: Option<WakeEventId>,
) -> Result<Option<(HydratedAssignments, Option<i64>)>, EndedWait> {
    let revision = match (consumer.store.as_ref(), consumer.root_session_id.as_deref()) {
        (Some(store), Some(root)) => open.before_delivery(store.task_state_revision_for_root(root), cursor).await?.ok(),
        _ => None,
    };
    let owners = read_owner_assignments(open, consumer, cursor).await?;
    let report = !owners.failures.is_empty()
        || !consumer.coordinator.unavailable_descendants().is_empty()
        || wait_owner_is_settled(&owners);
    Ok(report.then_some((owners, revision)))
}

/// Reuse the settled payload only behind a cross-connection fence.
/// Active/expiring leases are time-dependent and are never cached.
pub(super) async fn current_owner_assignments<'p>(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    progress: &'p Progress,
    cursor: Option<WakeEventId>,
) -> Result<Cow<'p, HydratedAssignments>, EndedWait> {
    let reusable = progress.hydrated_assignments.tasks.values().all(|task| {
        !matches!(task.workspace_status.lease_state,
            Some(LeaseState::Active | LeaseState::Expired))
    }) && match (progress.settled_revision, consumer.store.as_ref(), consumer.root_session_id.as_deref()) {
        (Some(before), Some(store), Some(root)) => open.before_delivery(store.task_state_revision_for_root(root), cursor).await?.ok() == Some(before),
        _ => false,
    };
    if reusable {
        Ok(Cow::Borrowed(&progress.hydrated_assignments))
    } else {
        read_owner_assignments(open, consumer, cursor).await.map(Cow::Owned)
    }
}

async fn read_owner_assignments(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    cursor: Option<WakeEventId>,
) -> Result<HydratedAssignments, EndedWait> {
    Ok(open.before_delivery(hydrate_wait_owner_assignments(
        consumer.coordinator,
        consumer.store.as_ref(),
        consumer.root_session_id.as_deref(),
        &consumer.agent_path,
    ), cursor)
    .await?
    .map_err(FunctionCallError::RespondToModel)?)
}
