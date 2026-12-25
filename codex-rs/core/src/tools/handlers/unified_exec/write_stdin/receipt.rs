//! Owns completing the receipt of a poll or input that reached its process.

use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::repair_notice::append_notice;
use crate::tools::handlers::unified_exec::search_diagnostics::attach_search_advisories;

use super::interaction_event::interaction_event;
use super::interaction_event::publish_interaction;
use super::interaction_event::unconfirmed_interaction_publication;
use super::outcome::DispatchedInteraction;

pub(super) async fn finish_receipt(
    interaction: &DispatchedInteraction<'_>,
    mut response: ExecCommandToolOutput,
) -> Box<dyn ToolOutput> {
    let DispatchedInteraction { session, turn, args, incarnation, .. } = *interaction;
    if interaction.wait_for_output {
        // A passive wait may span several manager observation windows.
        // Report the entire owner wait, never just its final window.
        response.wall_time = interaction.passive_wait_started.elapsed();
    }

    if args.terminate || interaction.input_operation {
        // Proof describes only the originating successful validation, not
        // a later control request that raced completion.
        response.validation_receipt_id = None;
        response.criterion_evidence = None;
    }
    if args.recover_streams {
        response.recover_terminal_streams();
    }

    if response.process_id.is_none()
        && let Some(cwd) = session.services.command_execution
            .process_local_cwd(args.session_id, incarnation).await
    {
        attach_search_advisories(
            &mut response,
            &cwd,
            turn,
            Some(&session.services.git_workspace),
        )
        .await;
    }

    if let Some(running) = session
        .services
        .command_execution
        .running_process(args.session_id)
        .await
        && response.session_capabilities.as_ref()
            .is_some_and(|capabilities| capabilities.incarnation == running.incarnation)
    {
        let artifact = response
            .raw_output_artifact
            .clone()
            .unwrap_or_else(|| running.artifact.clone());
        response.raw_output_artifact = Some(artifact.clone());
        session
            .services
            .command_execution
            .update_running_artifact(args.session_id, running.incarnation, artifact)
            .await;
        if response.process_id.is_none() {
            session
                .services
                .command_execution
                .finish_running_process_with_execution_id(
                    args.session_id,
                    running.execution_id,
                    &running.parent_tool_execution_id,
                    response.exit_code,
                )
                .await;
        }
    }

    if let Some(event) = interaction_event(interaction, &response.event_call_id, response.process_id)
        && !publish_interaction(session, interaction.failure_bound, event).await
    {
        append_notice(&mut response.repair_notice, "\n", unconfirmed_interaction_publication());
    }

    // Presentation is per receipt, not a change to the process or its streams.
    response.quiet_on_success = interaction.quiet_on_success;
    response
        .prepare_recovery_artifact(
            turn.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        )
        .await;
    boxed_tool_output(response)
}
