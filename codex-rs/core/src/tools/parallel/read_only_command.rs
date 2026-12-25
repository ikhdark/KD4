//! Owns publishing that a dispatched command was proved read-only.

use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::protocol::ToolLifecycleBoundary;

use crate::tools::parallel::dispatch_task::DispatchTask;

impl DispatchTask {
    pub(super) async fn publish_read_only_command(
        &self,
        command_access: CommandWorkspaceAccess,
        call_id: &str,
    ) {
        let tracker = &self.runtime.tracker;
        let timing = &self.timing;
        // This lock only publishes the command proof. All workspace
        // baselines still read the revision under the admitted lease.
        if command_access == CommandWorkspaceAccess::ReadOnly {
            // Like the gates: an uncontended acquisition is not
            // contention, even when Tokio's coop budget defers lock().
            let immediate = tracker.try_lock();
            let waits = immediate.is_err();
            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::DiffTrackerWaitStart, waits);
            let mut guard = if let Ok(guard) = immediate {
                guard
            } else {
                crate::tools::tool_dispatch_trace::observe_resource_wait(
                    "resource:diff_tracker", tracker.lock(),
                ).await
            };
            guard.record_read_only_command_call(call_id);
            drop(guard);
            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::DiffTrackerWaitEnd, waits);
        }
    }
}
