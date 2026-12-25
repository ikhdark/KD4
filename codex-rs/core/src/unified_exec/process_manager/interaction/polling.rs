//! Preparing the handles or the not-admitted receipt for one interaction.

use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::process::OutputHandles;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::ProcessStore;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process_manager::completion::process_response;
use crate::unified_exec::process_manager::interaction::WriteStdinRequest;
use std::sync::Arc;
use super::PreparedProcessHandles;
use tokio_util::sync::CancellationToken;
use tokio::time::Duration;
use tokio::time::Instant;

const EOF_AFTER_EXIT: &str = "EOF was not sent because the process already exited.";
const EXITED_WITH_OUTPUT_PENDING: &str = "Process exited; output or completion may remain pending.";
const RUNNING_AT_OBSERVATION: &str = "Process was still running at observation.";
const CLOSE_NOT_DISPATCHED: &str = "EOF was not sent; the close was not dispatched.";
const INPUT_NOT_DISPATCHED: &str = "Input was not delivered; the interaction was not dispatched.";

impl UnifiedExecProcessManager {
    pub(super) fn finished_stdin_response(
        store: &ProcessStore,
        request: &WriteStdinRequest<'_>,
    ) -> Option<Result<ExecCommandToolOutput, UnifiedExecError>> {
        let mut response = store.finished_response(request)?;
        if request.close_stdin && let Ok(output) = &mut response {
            output.error = Some(EOF_AFTER_EXIT.into());
        }
        Some(response)
    }

    /// Recovery-only receipt: the backend was not invoked and no output was
    /// consumed. Passive polls may yield successfully; mutations did not run.
    pub(super) fn unadmitted_interaction_result(
        handles: &PreparedProcessHandles,
        request: &WriteStdinRequest<'_>,
        wait_time: Duration,
    ) -> ExecCommandToolOutput {
        let process_exited = handles.process.has_exited();
        let exit_code = handles.process.exit_code();
        let state = if process_exited {
            EXITED_WITH_OUTPUT_PENDING
        } else {
            RUNNING_AT_OBSERVATION
        };
        let error = if request.close_stdin {
            Some(CLOSE_NOT_DISPATCHED.to_string())
        } else if !request.input.is_empty() {
            Some(INPUT_NOT_DISPATCHED.to_string())
        } else {
            None
        };
        const RECOVERY: &str = "Poll the retained session; do not restart the command.";
        let notice = if error.is_some() {
            format!(
                "Interaction admission ended after {:.3}s (deadline or cancellation). {state} {RECOVERY}",
                wait_time.as_secs_f64()
            )
        } else if request.turn_handoff.is_some_and(CancellationToken::is_cancelled) {
            format!(
                "Turn ended while queued. {state} No output was collected. {RECOVERY}"
            )
        } else {
            format!(
                "Interaction deadline expired after {:.3}s queued. {state} No input was requested. {RECOVERY}",
                wait_time.as_secs_f64()
            )
        };
        ExecCommandToolOutput {
            error,
            process_id: Some(handles.process_id),
            session_capabilities: Some(handles.process.session_capabilities(handles.tty)),
            original_token_count: Some(0),
            hook_command: Some(handles.hook_command.clone()),
            tool_cwd: handles.hook_cwd.clone(),
            raw_output_artifact: handles.process.try_raw_output_artifact(),
            repair_notice: Some(notice),
            ..process_response(
                &handles.process,
                handles.call_id.clone(),
                wait_time,
                request.truncation_policy,
                request.max_output_tokens,
                exit_code,
                process_exited,
                handles.search_exit_one_is_no_match,
            )
        }
    }

    pub(super) async fn prepare_process_handles(
        &self,
        process_id: u32,
        expected_process: &Arc<UnifiedExecProcess>,
    ) -> Result<PreparedProcessHandles, UnifiedExecError> {
        let mut store = self.process_store.lock().await;
        let entry = store
            .processes
            .get_mut(&process_id)
            .ok_or(UnifiedExecError::UnknownProcessId { process_id })?;
        if !Arc::ptr_eq(&entry.process, expected_process) {
            return Err(UnifiedExecError::UnknownProcessId { process_id });
        }
        entry.last_used = Instant::now();
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            ..
        } = entry.process.output_handles();
        let session = entry.session.upgrade();
        let pause_state = session.as_ref().map(|session| session.subscribe_elicitation_pause_state());
        let terminal_tasks = session.as_ref().map(|session| session.terminal_tasks.clone());

        Ok(PreparedProcessHandles {
            process: Arc::clone(&entry.process),
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            pause_state,
            call_id: entry.call_id.clone(),
            search_scope: entry.search_scope.clone(),
            hook_command: entry.hook_command.clone(),
            hook_cwd: entry.hook_cwd.clone(),
            process_id: entry.process_id,
            search_exit_one_is_no_match: entry.search_exit_one_is_no_match,
            tty: entry.tty,
            validation_launch: entry.validation_launch,
            terminal_tasks,
        })
    }

}
