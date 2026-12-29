//! Owns publishing what a dispatched call was proved to be able to change.

use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::protocol::ToolLifecycleBoundary;

use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::router::ToolCall;

impl DispatchTask {
    /// Runs once the input is final: a hook can no longer rewrite it.
    pub(super) async fn publish_access(&self, command_access: CommandWorkspaceAccess, call: &ToolCall) {
        self.dispatch_state.record_access(if self.router.only_observes(call) {
            CommandWorkspaceAccess::ReadOnly
        } else {
            command_access
        });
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
            guard.record_read_only_command_call(&call.call_id);
            drop(guard);
            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::DiffTrackerWaitEnd, waits);
        }
    }
}
