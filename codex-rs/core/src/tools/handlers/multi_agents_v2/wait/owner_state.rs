//! Owns the waiting agent's own assignments: when they end a wait, and when an earlier read may stand.

use std::borrow::Cow;

use codex_agent_task_store::LeaseState;
use codex_agent_task_store::WakeEventId;

use crate::FunctionCallError;

use super::authority::HydratedAssignments;
use super::authority::hydrate_wait_owner_assignments;
use super::authority::wait_owner_is_settled;
use super::consumer::WaitConsumer;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::Progress;

pub(super) enum OwnerState {
    Report(HydratedAssignments, Option<i64>),
    Pending(HydratedAssignments),
}

/// Keep the authoritative owners for readiness selection while progress is pending.
pub(super) async fn owner_state(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    cursor: Option<WakeEventId>,
) -> Result<OwnerState, EndedWait> {
    let revision = match (consumer.store.as_ref(), consumer.root_session_id.as_deref()) {
        (Some(store), Some(root)) => open.before_delivery(store.task_state_revision_for_root(root), cursor).await?.ok(),
        _ => None,
    };
    let owners = read_owner_assignments(open, consumer, cursor).await?;
    let report = !owners.failures.is_empty()
        || !consumer.coordinator.unavailable_descendants().is_empty()
        || wait_owner_is_settled(&owners);
    Ok(if report {
        OwnerState::Report(owners, revision)
    } else {
        OwnerState::Pending(owners)
    })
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
