//! Owns what a finished command invalidates.

use codex_command_analysis::command_mutation::CommandMutation;
use codex_command_analysis::command_mutation::command_mutation;
use codex_protocol::protocol::EventMsg;

use crate::tools::events::ToolEventCtx;
use crate::tools::events::command::ExecCommandInput;

const COMMAND_EFFECTS_NOT_CERTIFIED: &str =
    "the command may have changed operational state, but it supplied no authoritative before/after endpoints. References and dependent state are not certified.";

pub(super) async fn account_command_effects(
    ctx: ToolEventCtx<'_>,
    exec_input: &ExecCommandInput<'_>,
    execution_possible: bool,
) {
    if execution_possible {
        if let Some(environment) = ctx.patch_environment {
            crate::tools::handlers::workspace::compilation::schedule(ctx.turn, ctx.session, ctx.call_id, environment);
        }
        let mutation = command_mutation(exec_input.command, None);
        let classified_mutation = matches!(mutation, CommandMutation::KnownMutation { .. });
        if mutation.may_have_mutated() {
            let cwd = exec_input.cwd.to_abs_path().ok();
            crate::tools::source_changes::schedule(
                ctx.turn, exec_input.command, cwd.as_ref().map(|path| path.as_path()), classified_mutation,
            );
        }
        if classified_mutation {
            // Shell effects are not a verified path/identity delta. Do not
            // guess destinations from argv or attribute existing drift to
            // this process. Keep stdout, exit codes and ownership unchanged.
            ctx.session.send_event(
                ctx.turn,
                EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                    message: format!(
                        "Dependency reconciliation for command {}: {COMMAND_EFFECTS_NOT_CERTIFIED}",
                        ctx.call_id,
                    ),
                }),
            ).await;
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
}
