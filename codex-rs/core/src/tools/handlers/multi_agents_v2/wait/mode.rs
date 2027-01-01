//! Owns which kind of wait a call selects.

use std::time::Duration;

use super::arguments::WaitArgs;
use super::consumer::bound_attempt;
use super::dependencies::wait_for_dependencies;
use super::mailbox::wait_for_mailbox;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::wait_for_progress;
use super::result::WaitAgentResult;
use super::result::wait_cancelled;
use super::selected_targets::wait_for_selected_targets;

pub(super) async fn run_selected_mode(
    open: &mut OpenWait<'_>,
    args: &WaitArgs,
    call_id: &str,
    maintenance_interval: Duration,
    explicit_timeout: bool,
) -> Result<WaitAgentResult, EndedWait> {
    if let Some(selected) = args.selected() {
        return Ok(wait_for_selected_targets(open, selected, call_id).await?);
    }
    if open.cancellation_token.is_cancelled() {
        return Err(wait_cancelled().into());
    }
    open.stop_for_input(None).await?;
    if args.mailbox_only {
        let coordinator = open.session.services.agent_control.task_coordinator();
        let _parked = bound_attempt(open.session, open.turn)
            .map(|binding| coordinator.park_worker(binding, open.session.thread_id));
        return Err(wait_for_mailbox(open, None).await);
    }
    if args.dependencies_only {
        return wait_for_dependencies(open, args.dependency_cursor.as_deref()).await;
    }
    wait_for_progress(open, maintenance_interval, explicit_timeout).await
}
