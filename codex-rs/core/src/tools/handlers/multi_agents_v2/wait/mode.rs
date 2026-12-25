//! Owns which kind of wait a call selects.

use std::time::Duration;

use codex_agent_task_store::WakeEventId;

use super::acceptance::wait_for_acceptance;
use super::arguments::WaitArgs;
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
    parsed_cursor: Option<WakeEventId>,
    call_id: &str,
    maintenance_interval: Duration,
    explicit_timeout: bool,
) -> Result<WaitAgentResult, EndedWait> {
    if let Some(targets) = &args.targets {
        return Ok(wait_for_selected_targets(open, args, targets, parsed_cursor, call_id).await?);
    }
    if open.cancellation_token.is_cancelled() {
        return Err(wait_cancelled().into());
    }
    open.stop_for_input(parsed_cursor).await?;
    if args.mailbox_only {
        return wait_for_mailbox(open, parsed_cursor).await;
    }
    if let Some(targets) = &args.acceptance {
        return wait_for_acceptance(open, targets, args.acceptance_cursor.as_deref(), parsed_cursor).await;
    }
    if args.dependencies_only {
        return wait_for_dependencies(open, args.dependency_cursor.as_deref(), parsed_cursor).await;
    }
    wait_for_progress(
        open,
        args.cursor.is_some(),
        parsed_cursor,
        maintenance_interval,
        explicit_timeout,
    )
    .await
}
