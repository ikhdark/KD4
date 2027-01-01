//! Running one exec call from source to packaged output. execute itself is one ordered sequence that should stay whole.

mod nested_catalog;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::WaitOutcome;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::sync::Arc;
use std::sync::LazyLock;

use super::ExecContext;
use super::PUBLIC_TOOL_NAME;
use super::is_exec_tool_name;
use crate::tools::code_mode::cell_lease::CellDispatchLease;
use super::runtime_response::emit_failed_code_mode_cell_item;
use super::runtime_response::handle_runtime_response;
use super::service::cancelled_before_cell_start;
use crate::tools::code_mode::wait_evidence::attach_drained_wait_evidence;
use crate::tools::code_mode::decision_wait::hold_until_state_change;
use crate::tools::code_mode::cell_termination::terminate_interrupted_cell;
use nested_catalog::NestedCatalogRender;
use nested_catalog::TimeoutCatalog;

pub struct CodeModeExecuteHandler {
    read_only_assignment: bool,
    spec: ToolSpec,
    /// Rendering every nested declaration is most of a router build, and only cells read
    /// it. It runs beside dispatch, so a first request never waits for it.
    enabled_tools: Arc<LazyLock<Arc<[codex_code_mode::ToolDefinition]>, NestedCatalogRender>>,
    timeout_catalog: std::sync::Mutex<Option<TimeoutCatalog>>,
}

impl CodeModeExecuteHandler {
    async fn execute(
        &self,
        session: std::sync::Arc<crate::session::session::Session>,
        step_context: std::sync::Arc<crate::session::step_context::StepContext>,
        tracker: crate::tools::context::SharedTurnDiffTracker,
        call_id: String,
        code: String,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Result<FunctionToolOutput, FunctionCallError> {
        // The active dispatch owns a native ID even when a later sampling
        // generation reuses the model's wire call ID.
        let parent_execution = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .map(|timing| timing.execution_id().clone());
        let args = codex_code_mode::parse_exec_source(&code)
            .map_err(|message| crate::tools::handlers::argument_refusal(message, "exec_source"))?;
        if let Some(notice) = crate::tool_history::retired_script_notice(args.code) {
            return Err(crate::tools::handlers::argument_refusal(notice, "exec_source"));
        }
        // Reserve the normal pre-dispatch proof for a possible checked answer.
        // A source occurrence is never permission to deliver any text.
        let checked_candidate = args.allow_checked_answer && args.code.contains("final_answer");
        let reserve_delivery = args.deliver || checked_candidate;
        // Apply the public ceiling before crossing either session transport.
        // The remote wire uses i32, while the pragma accepts safe integers.
        let context_token_limit = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(cancelled_before_cell_start()),
            limit = step_context.model_output_token_limit(
                &session,
                codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL,
            ) => limit,
        };
        let max_output_tokens = args
            .max_output_tokens
            .map(|limit| limit.min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL));
        let turn = Arc::clone(&step_context.turn);
        let enabled_tools = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(cancelled_before_cell_start()),
            tools = self.catalog_with_timeouts(&step_context) => tools,
        };
        let exec = ExecContext { session, turn };
        let started_at = std::time::Instant::now();
        let started_cell = exec
            .session
            .services
            .code_mode_service
            .execute_for_step(
                codex_code_mode::ExecuteRequest {
                    state_path: None,
                    worker_scratch: exec.turn.extension_data
                        .get::<crate::agent::task_coordinator::WorkerScratch>()
                        .map(|scratch| scratch.0.clone()),
                    tool_call_id: call_id.clone(),
                    enabled_tools,
                    source: args.code.to_owned(),
                    // Hand observation to the steerable owner immediately. Output
                    // from an awaited script is buffered until its next decision
                    // boundary, rather than turning a timer into a model call.
                    yield_time_ms: Some(0),
                    max_output_tokens,
                    default_tool_timeout_ms: Some(codex_code_mode::DEFAULT_TOOL_TIMEOUT_MS),
                },
                args.persist && !self.read_only_assignment,
                &step_context,
                &exec.session,
                &cancellation_token,
            )
            .await?;
        let cell_id = started_cell.cell_id.clone();
        if let Some(execution) = parent_execution {
            exec.turn.turn_timing_state.record_nested_cell_parent(cell_id.as_str(), execution);
        }
        exec.session
            .services
            .code_mode_service
            .bind_cell_environments(&cell_id, &step_context);
        exec.session
            .services
            .code_mode_service
            .record_cell_parent_call_id(&cell_id, &call_id, (!args.deliver).then_some(args.code));
        exec.session
            .services
            .code_mode_service
            .bind_cell_delivery_turn(&cell_id, &exec.turn);
        exec.session
            .services
            .code_mode_service
            .record_output_budget(
                &cell_id,
                Some(max_output_tokens
                    .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)),
                max_output_tokens.is_some(),
            );
        // Establish cleanup ownership before opening dispatch.
        let dispatch_lease = CellDispatchLease::new(Arc::clone(&exec.session), cell_id.clone());
        // Register one owned publication before opening dispatch. Downstream
        // presentation pressure must not gate the cell's nested tool work.
        // The session tracker drains it even if this caller is cancelled.
        let started_publication = exec.session.terminal_tasks.spawn({
            let exec = ExecContext { session: Arc::clone(&exec.session), turn: Arc::clone(&exec.turn) };
            let call_id = call_id.clone();
            let cell_id = cell_id.clone();
            async move {
                emit_failed_code_mode_cell_item(
                    &exec, &call_id,
                    &codex_code_mode::RuntimeResponse::Yielded { cell_id, content_items: Vec::new() },
                    false,
                    started_at,
                ).await;
            }
        });
        let code_mode_service = &exec.session.services.code_mode_service;
        // A later turn can observe this cell, but it never owns the parent wait.
        code_mode_service
            .dispatch_broker
            .bind_cell_parent_timing(&cell_id, &exec.turn.turn_timing_state);
        if !reserve_delivery && !cancellation_token.is_cancelled() {
            code_mode_service.mark_cell_ready_for_dispatch(&cell_id);
        }
        // Early returns before observing the cell release both the dispatch
        // gate and outer-call ownership. Live or uncertain observations instead
        // transfer that lease to a later wait.
        let (turn_state, activity_rx, pending_activity) = exec.subscribe_cell_activity().await;
        if reserve_delivery {
            // Record the delivery intent before the first nested call, even if
            // subscription had to wait.
            if pending_activity.is_none() {
                code_mode_service.record_delivery_intent(
                    &cell_id, &exec.turn, activity_rx.clone(), tracker, checked_candidate,
                );
            }
            if !cancellation_token.is_cancelled() {
                code_mode_service.mark_cell_ready_for_dispatch(&cell_id);
            }
        }
        // Consume the immediate initial observation before making the held
        // wait steerable. This clears the runtime's initial observer, so
        // steering cannot leave a stale observer that rejects a later wait.
        let initial = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                terminate_interrupted_cell(&exec, &cell_id).await
            }
            response = started_cell.initial_response() => {
                response.map(codex_code_mode::WaitOutcome::LiveCell)
            }
        };
        // Only exec drains an automatic initial yield. Its buffered output
        // precedes the held observation, including steering and failure.
        let (observation, mut initial_output, drained_observations) = match initial {
            Ok(
                WaitOutcome::LiveCell(RuntimeResponse::Yielded { content_items, .. })
                | WaitOutcome::MissingCell(RuntimeResponse::Yielded { content_items, .. }),
            ) => {
                let observation = hold_until_state_change(
                    &exec,
                    &cell_id,
                    turn_state.as_deref(),
                    activity_rx,
                    &cancellation_token,
                    "exec cancelled",
                )
                .await;
                (observation, content_items, 1)
            }
            other => (other, Vec::new(), 0),
        };
        let (outcome, observation_failed) = dispatch_lease.observe(observation);
        if observation_failed {
            exec.report_observation_failure(&call_id, &outcome);
        }
        let mut response = RuntimeResponse::from(outcome);
        if !initial_output.is_empty() {
            let tail = response.content_items_mut();
            initial_output.append(tail);
            *tail = initial_output;
        }
        // Approval stays with the nested operation awaiting it. Packaging this
        // captured observation must not depend on other dialogs in the session.
        // Sequence presentation in its owned task, not ahead of retention or
        // packaging. Even a still-blocked started event must not gate those.
        let completed_publication = exec.session.terminal_tasks.spawn({
            let exec = ExecContext { session: Arc::clone(&exec.session), turn: Arc::clone(&exec.turn) };
            let item = super::runtime_response::failed_code_mode_cell_item(
                &call_id, &response, observation_failed, started_at.elapsed(),
            );
            let lease = dispatch_lease.clone();
            async move {
                started_publication.await?;
                if let Some(item) = item {
                    super::runtime_response::publish_code_mode_cell_item(&exec, item).await;
                }
                drop(lease);
                Ok::<(), tokio::task::JoinError>(())
            }
        });
        let retention_started = std::time::Instant::now();
        let retention_settled = exec
            .session
            .services
            .code_mode_service
            .observe_packet_retention(
                &cell_id,
                matches!(
                    &response,
                    codex_code_mode::RuntimeResponse::Terminated { .. }
                ) || observation_failed,
                &cancellation_token,
            )
            .await;
        let retention_elapsed = retention_started.elapsed();
        let packaging_started = std::time::Instant::now();
        let (mut output, delivered_call_ids, delivery) =
            handle_runtime_response(
                &exec, response, observation_failed, max_output_tokens, context_token_limit,
                started_at, ("exec", args.max_output_tokens),
            )
                .await
                .map_err(FunctionCallError::RespondToModel)?;
        if !retention_settled {
            super::runtime_response::attach_pending_retention(&mut output, &cell_id, &call_id);
        }
        // Packaging and retention may overlap presentation, but accepted
        // finalization still joins every required lifecycle publication.
        let packaging_elapsed = packaging_started.elapsed();
        let publication_join_started = std::time::Instant::now();
        completed_publication.await.map_err(|error| {
            FunctionCallError::RespondToModel(format!("code-mode completed publication failed: {error}"))
        })?.map_err(|error| {
            FunctionCallError::RespondToModel(format!("code-mode started publication failed: {error}"))
        })?;
        super::delivery::attach_delivery(&exec, &call_id, &cell_id, &mut output, delivery).await;
        tracing::info!(event.name = "codex.code_mode.result_delivery",
            turn_id = %exec.turn.sub_id, runtime_cell_id = %cell_id,
            parent_tool_call_id = %call_id, retention_settled,
            retention_ms = %retention_elapsed.as_millis(),
            packaging_ms = %packaging_elapsed.as_millis(),
            publication_join_ms = %publication_join_started.elapsed().as_millis(),
            "code mode response packaged and lifecycle publication joined");
        exec.turn
            .turn_timing_state
            .record_code_mode_projection_delivery(&call_id, &delivered_call_ids);
        Ok(attach_drained_wait_evidence(
            &exec,
            output,
            &cell_id,
            drained_observations,
        ))
    }
}

impl ToolExecutor<ToolInvocation> for CodeModeExecuteHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(PUBLIC_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CodeModeExecuteHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            tracker,
            call_id,
            tool_name,
            payload,
            cancellation_token,
            ..
        } = invocation;
        match payload {
            ToolPayload::Custom { input } if is_exec_tool_name(&tool_name) => self
                .execute(session, step_context, tracker, call_id, input, cancellation_token)
                .await
                .map(boxed_tool_output),
            _ => Err(FunctionCallError::RespondToModel(format!(
                "{PUBLIC_TOOL_NAME} expects raw JavaScript source text"
            ))),
        }
    }
}

impl CoreToolRuntime for CodeModeExecuteHandler {
    fn delegates_workspace_admission(&self) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // Cancellation must keep polling the handler through bounded cell
        // termination so the V8/runtime owner cannot be orphaned.
        true
    }

    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        // Nested tools own their actual execution timing. Treating the entire
        // JavaScript cell as a handler interval double-counts orchestration and
        // waits as tool runtime.
        ToolExecutionTiming::NestedRuntime
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Custom { .. })
    }
}
