use super::*;
use crate::agent::control::AgentExecutionGuard;
use crate::session::SteerInputError;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Submission;
use codex_protocol::user_input::UserInput;
use indexmap::IndexMap;
use std::collections::HashMap;

impl CodexThread {
    /// Identity of the currently installed worker, not a lagging event projection.
    pub async fn active_turn_id(&self) -> Option<String> {
        self.codex.session.active_turn.lock().await.as_ref()
            .and_then(|turn| turn.task.as_ref())
            .map(|task| task.turn_context.sub_id.clone())
    }

    /// Stop may still revoke a terminalizing turn's agents after the worker
    /// has detached. This identity must not admit steering or compaction.
    pub async fn interrupt_target_id(&self) -> Option<String> {
        let active = self.codex.session.active_turn.lock().await;
        let turn = active.as_ref()?;
        turn.terminal.as_ref().map(|terminal| terminal.turn_id().to_owned())
            .or_else(|| turn.task.as_ref().map(|task| task.turn_context.sub_id.clone()))
    }

    /// Queue work on the exact model turn. Never submit a replacement task
    /// when the target has finished, changed, or started shutting down.
    pub async fn request_turn_compaction(&self, expected_turn_id: &str) -> CodexResult<()> {
        let active = self.codex.session.active_turn.lock().await;
        let accepted = active.as_ref().is_some_and(|turn| {
            turn.task.as_ref().is_some_and(|task| {
                task.turn_context.sub_id == expected_turn_id
                    && !task.cancellation_token.is_cancelled()
                    && !task.worker_done.load(std::sync::atomic::Ordering::Acquire)
                    && !turn.terminal.as_ref().is_some_and(|t| t.interrupt_pending())
                    && task.turn_context.extension_data
                        .get::<crate::compact::inline::InlineCompaction>()
                        .is_some_and(|queue| queue.request())
            })
        });
        if !accepted {
            return Err(CodexErr::InvalidRequest(
                "This turn is no longer available for inline compaction.".into(),
            ));
        }
        Ok(())
    }

    /// Wait for and identify an already-finalizing turn without replacing it.
    /// A worker that is still running remains a start/steer precondition.
    /// Timing out or dropping this observer leaves the owner and its fences intact.
    pub async fn wait_for_turn_finalization(
        &self,
        wait_timeout: std::time::Duration,
    ) -> Result<Option<String>, TurnFinalizationTimeout> {
        let terminal = {
            let active = self.codex.session.active_turn.lock().await;
            active
                .as_ref()
                .filter(|turn| turn.task.is_none())
                .and_then(|turn| turn.terminal.clone())
        };
        if let Some(terminal) = terminal {
            if tokio::time::timeout(wait_timeout, terminal.wait_completed())
                .await
                .is_err()
            {
                return Err(TurnFinalizationTimeout {
                    turn_id: terminal.turn_id().to_owned(),
                });
            }
            return Ok(Some(terminal.turn_id().to_owned()));
        }
        Ok(None)
    }

    pub async fn submit(&self, op: Op) -> CodexResult<String> {
        self.submit_with_trace(op, /*trace*/ None).await
    }

    pub async fn submit_with_trace(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
    ) -> CodexResult<String> {
        let execution_guard = self.reserve_execution_guard(&op).await?;
        self.submit_op_with_execution_guard(
            op,
            trace,
            /*client_user_message_id*/ None,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    pub async fn submit_user_input_with_client_user_message_id(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
    ) -> CodexResult<String> {
        debug_assert!(matches!(op, Op::UserInput { .. }));
        let execution_guard = self.reserve_execution_guard(&op).await?;
        self.submit_op_with_execution_guard(
            op,
            trace,
            client_user_message_id,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    /// Reserves the public turn ID with the same canonical generator used by
    /// normal core submissions.
    pub fn reserve_turn_id(&self) -> String {
        self.codex.reserve_turn_id()
    }

    pub async fn find_start_input_receipt(&self, client_id: &str, fingerprint: &str) -> CodexResult<Option<String>> {
        self.codex.session.find_start_receipt(client_id, fingerprint).await
    }

    pub async fn reserve_start_input_receipt(&self, client_id: &str, fingerprint: &str, turn_id: &str) -> CodexResult<String> {
        self.codex.session.reserve_start_receipt(client_id, fingerprint, turn_id).await
    }

    /// Record an additional client identity for a turn the caller has reconciled.
    pub async fn bind_start_input_replay_alias(
        &self,
        client_id: &str,
        fingerprint: &str,
        turn_id: &str,
    ) -> CodexResult<()> {
        let owner = self.codex.session.reserve_start_receipt_with_mode(client_id, fingerprint, turn_id, /*replay_only*/ true).await?;
        if owner != turn_id {
            return Err(CodexErr::InvalidRequest("client submission already belongs to another turn".into()));
        }
        Ok(())
    }

    pub async fn turn_terminal_event(&self, turn_id: &str) -> CodexResult<Option<codex_protocol::protocol::EventMsg>> {
        self.codex.session.live_thread()
            .terminal_event(turn_id, false)
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))
    }

    pub async fn cancel_start_input_receipts(&self, turn_id: &str) -> CodexResult<()> {
        self.codex.session.cancel_turn_receipts(turn_id).await
    }

    pub async fn submit_user_input_with_reserved_turn_id(
        &self,
        turn_id: String,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
    ) -> CodexResult<()> {
        self.submit_user_input_with_reserved_turn_id_and_cancellation(
            turn_id, op, trace, client_user_message_id,
            tokio_util::sync::CancellationToken::new(),
        ).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The residency pin excludes idle eviction until start admission completes"
    )]
    pub async fn submit_user_input_with_reserved_turn_id_and_cancellation(
        &self,
        turn_id: String,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> CodexResult<()> {
        // Calls without a client identity have no durable start key. They
        // must retain their original rejection even without a state database.
        let has_client_identity = client_user_message_id.is_some();
        debug_assert!(matches!(op, Op::UserInput { .. }));
        let preparation = async {
            let guard = self.reserve_execution_guard(&op).await?;
            let pin = self.residency_gate.read().await;
            Ok((guard, pin))
        };
        let (guard, _residency_pin) = match tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(CodexErr::TurnAborted),
            result = preparation => result,
        } {
            Ok(prepared) => prepared,
            Err(error) => {
                if has_client_identity {
                    self.codex.session.reject_unaccepted_start_receipt(&turn_id).await?;
                }
                return Err(error);
            }
        };
        let reserved_turn_id = turn_id.clone();
        let result = self.codex
            .submit_with_start_admission(
                Submission {
                    id: turn_id,
                    op,
                    trace,
                    client_user_message_id,
                },
                guard,
                cancellation,
            )
            .await;
        if has_client_identity
            && matches!(&result, Err(CodexErr::TurnAborted | CodexErr::InvalidRequest(_)))
        {
            self.codex.session.reject_unaccepted_start_receipt(&reserved_turn_id).await?;
        }
        result
    }

    /// Revoke queued compactions without waiting for older ordered operations.
    /// Return any dispatch that already claimed the task-start gate so the
    /// caller can fence installation and stop that exact turn.
    pub fn cancel_pending_manual_compacts(&self, turn_id: Option<&str>) -> (bool, Option<String>) {
        self.codex.cancel_pending_manual_compacts(turn_id)
    }

    /// An acknowledged startup stop must not be overtaken by an older installer.
    /// A timeout reports pending cancellation rather than claiming completion.
    pub async fn wait_for_startup_cancellation(&self) -> CodexResult<()> {
        let _permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.codex.session.task_start_gate.acquire(),
        ).await.map_err(|_| CodexErr::InvalidRequest(
            "startup cancellation requested; preparation is still pending".to_string(),
        ))?.map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(())
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        client_user_message_id: Option<String>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        self.codex
            .steer_input(
                input,
                additional_context,
                expected_turn_id,
                client_user_message_id,
                responsesapi_client_metadata,
            )
            .await
    }

    /// Injects model-visible items into the currently active turn.
    ///
    /// This is the thread-level bridge to `Session::inject_if_running` for
    /// callers that only hold a `CodexThread`.
    /// It returns the unchanged items when this thread has no active turn.
    pub async fn inject_if_running(
        &self,
        items: Vec<ResponseItem>,
    ) -> Result<(), InjectResponseItemsError> {
        self.codex.session.inject_if_running(items).await
    }

    /// Starts an automatic regular turn with model-visible items only when idle
    /// work is allowed for this thread.
    ///
    /// This is the required entry point for extensions that want to launch
    /// model-visible work from `ThreadLifecycleContributor::on_thread_idle`.
    /// Admission requires that no user/client-triggered turn is queued, no
    /// task is currently active. Active Review tasks are rejected by the
    /// active-task check because Review turns
    /// are not steerable.
    ///
    /// On rejection, the returned error includes a stable reason and carries
    /// the original `items` unchanged so the caller can decide whether to drop
    /// them, retry later, or log why no automatic turn was started.
    pub async fn try_start_turn_if_idle(
        &self,
        items: Vec<ResponseItem>,
    ) -> Result<(), TryStartTurnIfIdleError> {
        self.codex.session.try_start_turn_if_idle(items).await
    }

    /// Use sparingly: this is intended to be removed soon.
    pub async fn submit_with_id(&self, sub: Submission) -> CodexResult<()> {
        let execution_guard = self.reserve_execution_guard(&sub.op).await?;
        self.submit_submission_with_execution_guard(
            sub, execution_guard, /*validation_origin*/ None, /*task_message*/ None,
        )
        .await
    }

    /// Request cancellation of only the identified turn, leaving any newer turn untouched.
    pub async fn interrupt_turn_if_active(&self, turn_id: &str) -> CodexResult<bool> {
        // Terminalization is owned by the session tracker, not by this RPC.
        // Accepting the RPC must not cancel admitted writes or admit a successor.
        self.codex
            .session
            .abort_turn_if_active(
                turn_id,
                codex_protocol::protocol::TurnAbortReason::Interrupted,
            )
            .await
    }

    /// Stops agents that a turn which ended on an error left running. With a
    /// turn id it applies only to that turn. Returns whether such a turn was
    /// remembered for this thread.
    pub async fn interrupt_agents_left_running_by_failed_turn(
        &self,
        turn_id: Option<&str>,
    ) -> bool {
        self.codex
            .session
            .interrupt_agents_left_running_by_failed_turn(turn_id)
            .await
    }

    pub(crate) async fn submit_with_preacquired_execution_guard(
        &self,
        op: Op,
        execution_guard: Option<AgentExecutionGuard>,
    ) -> CodexResult<String> {
        self.submit_op_with_execution_guard(
            op,
            /*trace*/ None,
            /*client_user_message_id*/ None,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    pub(crate) async fn submit_mailbox_communication(
        &self,
        communication: InterAgentCommunication,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<String> {
        self.submit_op_with_execution_guard(
            Op::InterAgentCommunication { communication },
            /*trace*/ None,
            /*client_user_message_id*/ None,
            execution_guard,
            validation_origin,
            task_message,
        )
        .await
    }

    async fn reserve_execution_guard(&self, op: &Op) -> CodexResult<Option<AgentExecutionGuard>> {
        self.codex
            .session
            .services
            .agent_control
            .reserve_execution_capacity_for_op(self.session_configured.thread_id, op)
            .await
    }

    async fn submit_op_with_execution_guard(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<String> {
        let id = self.codex.reserve_turn_id();
        self.submit_submission_with_execution_guard(
            Submission {
                id: id.clone(),
                op,
                client_user_message_id,
                trace,
            },
            execution_guard,
            validation_origin,
            task_message,
        )
        .await?;
        Ok(id)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The residency pin must exclude idle eviction until the receiver owns the input"
    )]
    async fn submit_submission_with_execution_guard(
        &self,
        sub: Submission,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<()> {
        if matches!(&sub.op, Op::Shutdown) {
            self.out_of_band_elicitations.close();
        }
        // Keep idle selection out until the receiver owns the pending input.
        // Capacity is reserved by the caller before taking this pin.
        let _residency_pin = self.residency_gate.read().await;
        self.codex
            .submit_with_execution_guard(sub, execution_guard, validation_origin, task_message)
            .await
    }

    /// Record raw Responses API items without starting a new turn.
    pub async fn inject_response_items(&self, items: Vec<ResponseItem>) -> CodexResult<()> {
        if items.is_empty() {
            return Err(CodexErr::InvalidRequest(
                "items must not be empty".to_string(),
            ));
        }

        // These are newly supplied user inputs, not restored optional history.
        // Prepare the complete batch before any context/history or queue mutation
        // so a required image cannot be silently omitted by history projection.
        // A cold decode runs on the bounded blocking stage, not on this task.
        let items = crate::image_preparation::prepare_required_user_message_images_async(items)
            .await
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
        self.codex.session.input_queue.check_response_item_batch(&items)
            .map_err(|limit| CodexErr::InvalidRequest(format!(
                "pending input limit exceeded ({max_items} items or {max_bytes} bytes); retry with smaller input",
                max_items = limit.max_items,
                max_bytes = limit.max_bytes,
            )))?;
        let turn_context = self.codex.session.new_default_turn().await?;
        if self.codex.session.reference_context_item().await.is_none() {
            // This history-only API runs without run_turn, so it owns its initial step.
            let step_context = self
                .codex
                .session
                .capture_step_context(Arc::clone(&turn_context))
                .await?;
            self.codex
                .session
                .record_initial_context_unless_owned(step_context.as_ref())
                .await?;
        }
        self.codex
            .session
            .inject_no_new_turn(items, Some(turn_context.as_ref()))
            .await?;
        self.codex.session.flush_rollout().await?;
        Ok(())
    }
}
