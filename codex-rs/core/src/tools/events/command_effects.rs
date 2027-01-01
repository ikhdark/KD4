//! Owns what a finished command invalidates.

use codex_command_analysis::command_mutation::CommandMutation;
use codex_command_analysis::command_mutation::command_mutation;

use super::CommandEvents;

pub(super) async fn account_command_effects(events: &CommandEvents<'_>) {
    let ctx = events.ctx;
    if let Some(environment) = events.environment {
        crate::tools::handlers::workspace::edits_during_run::ended(ctx.turn, ctx.session, ctx.call_id, environment);
    }
    let mutation = command_mutation(events.command);
    let classified_mutation = mutation == CommandMutation::KnownMutation;
    if mutation.may_have_mutated() {
        let cwd = events.cwd.to_abs_path().ok();
        crate::tools::source_changes::schedule(
            ctx.turn, events.command, cwd.as_ref().map(codex_utils_absolute_path::AbsolutePathBuf::as_path), classified_mutation,
        );
    }
    if let Some(tracker) = ctx.turn_diff_tracker {
        let (revision, may_have_mutated) = {
            let mut tracker = tracker.lock().await;
            let before = tracker.unproven_command_revision();
            tracker.record_command_execution(ctx.call_id, classified_mutation);
            (tracker.current_mutation_revision(), tracker.unproven_command_revision() != before)
        };
        if may_have_mutated {
            ctx.session.invalidate_tool_history_sources(None, Some(ctx.call_id)).await;
        }
        ctx.session.services.command_execution
            .invalidate_repository_revision(&ctx.turn.sub_id, revision).await;
    }
}
