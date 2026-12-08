use super::*;
use crate::agent::status::is_final;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::session::InputQueueActivity;
use crate::tools::handlers::multi_agents_spec::WaitAgentTimeoutOptions;
use crate::tools::handlers::multi_agents_spec::create_wait_agent_tool_v2;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentAdmissionOrigin;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::MAX_WAKE_EVENTS_PER_READ;
use codex_agent_task_store::MAX_WAKE_EVENTS_PER_ROOT;
use codex_agent_task_store::NonproductiveRecovery;
use codex_agent_task_store::WakeEventId;
use codex_agent_task_store::WakeRead;
use codex_agent_task_store::WakeReadStatus;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MAX_WAKE_EVENT_DRAIN_PAGES: usize =
    MAX_WAKE_EVENTS_PER_ROOT.div_ceil(MAX_WAKE_EVENTS_PER_READ);

#[derive(Default)]
pub(crate) struct Handler {
    options: WaitAgentTimeoutOptions,
}

impl Handler {
    pub(crate) fn new(options: WaitAgentTimeoutOptions) -> Self {
        Self {
            options,
        }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_wait_agent_tool_v2(self.options)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // A passive wait must not exclude independent spawns or receipt reads
        // that can produce its wake. Cursor publication is already compare-and-
        // swap guarded by the store; cancellation remains owned by this handler.
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl Handler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            payload,
            call_id,
            cancellation_token,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let arguments = function_arguments(payload)?;
        let args: WaitArgs = parse_arguments(&arguments)?;
        if (args.acceptance.is_some() && (args.dependencies_only || args.mailbox_only
            || args.targets.is_some() || args.cursor.is_some() || args.completion_mode.is_some()
            || args.dependency_cursor.is_some()))
            || (args.acceptance_cursor.is_some() && args.acceptance.is_none())
        {
            return Err(FunctionCallError::structured(ToolFailure::handler_refusal(
                ToolFailureCode::InvalidInput,
                "acceptance selects a separate wait mode; only acceptance_cursor and timeout_ms may accompany it",
                "wait_agent_arguments",
            )));
        }
        if (args.dependencies_only && (args.mailbox_only || args.targets.is_some() || args.cursor.is_some() || args.completion_mode.is_some()))
            || (args.dependency_cursor.is_some() && !args.dependencies_only)
        {
            return Err(FunctionCallError::structured(ToolFailure::handler_refusal(
                ToolFailureCode::InvalidInput,
                "dependencies_only cannot combine with mailbox_only, targets, completion_mode or cursor; dependency_cursor requires dependencies_only",
                "wait_agent_arguments",
            )));
        }
        if (args.targets.is_some() && (args.mailbox_only || args.cursor.is_some()))
            || (args.completion_mode.is_some() && args.targets.is_none())
            || args.targets.as_ref().is_some_and(Vec::is_empty)
        {
            return Err(FunctionCallError::structured(ToolFailure::handler_refusal(
                ToolFailureCode::InvalidInput,
                "wait_agent: nonempty targets selects completion waiting; do not combine it with mailbox_only or cursor. completion_mode requires targets",
                "wait_agent_arguments",
            )));
        }
        if args.acceptance.as_ref().is_some_and(|targets| {
            targets.is_empty()
                || targets.iter().any(|target| {
                    target.criterion_ids.is_empty()
                        || target.criterion_ids.iter().any(|id| id.trim().is_empty())
                })
        }) {
            return Err(FunctionCallError::structured(ToolFailure::handler_refusal(
                ToolFailureCode::InvalidInput,
                "wait_agent: acceptance requires nonempty targets with nonempty criterion selections",
                "wait_agent_arguments",
            )));
        }
        let min_timeout_ms = turn.config.multi_agent_v2.min_wait_timeout_ms;
        let max_timeout_ms = turn.config.multi_agent_v2.max_wait_timeout_ms;
        let default_timeout_ms = turn.config.multi_agent_v2.default_wait_timeout_ms;
        let explicit_timeout_ms = WaitAgentTimeoutOptions {
            min_timeout_ms,
            max_timeout_ms,
            default_timeout_ms,
        }.validate_timeout_ms(args.timeout_ms)?;
        let maintenance_interval =
            Duration::from_millis(u64::try_from(default_timeout_ms.max(0)).unwrap_or(u64::MAX));

        let wait_started = Instant::now();
        let deadline = earliest_deadline(
            explicit_timeout_ms
                .map(|timeout_ms| wait_started + Duration::from_millis(timeout_ms as u64)),
            crate::unified_exec::nested_poll_bound(source.nested_deadline()),
        );
        let parsed_cursor = args.cursor.as_deref().map(WakeEventId::parse).transpose();
        let setup = async {
            let turn_state = session
                .input_queue
                .turn_state_for_sub_id(&session.active_turn, &turn.sub_id)
                .await;
            let (activity_rx, _) = session
                .input_queue
                .subscribe_agent_activity(turn_state.as_deref())
                .await;
            (turn_state, activity_rx)
        };
        let (turn_state, activity_rx) = if deadline.is_some() {
            let interrupted = |reason| {
                unopened_wait_result(
                    &turn, &args, parsed_cursor.as_ref().ok().copied().flatten(), wait_started, reason,
                ).map(boxed_tool_output)
            };
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return interrupted("cancelled"),
                _ = wait_until_deadline(deadline) => return interrupted("timed_out"),
                input = setup => input,
            }
        } else {
            setup.await
        };

        let mut input = AgentWaitInput {
            session: &session,
            turn_state: turn_state.as_deref(),
            receiver: activity_rx,
        };
        // Preserve the maintenance clock for a wait with no absolute bound.
        let wait_started = if deadline.is_none() {
            Instant::now()
        } else {
            wait_started
        };
        if deadline.is_some() && (cancellation_token.is_cancelled() || deadline_elapsed(deadline)) {
            let reason = if cancellation_token.is_cancelled() { "cancelled" } else { "timed_out" };
            return unopened_wait_result(
                &turn, &args, parsed_cursor.as_ref().ok().copied().flatten(), wait_started, reason,
            ).map(boxed_tool_output);
        }
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "agent_wait", &session.thread_id.to_string(), &turn.sub_id, &call_id,
            json!({"explicit_targets":args.targets.is_some(), "mailbox_only":args.mailbox_only,
                "dependencies_only":args.dependencies_only}));

        // Once admitted, finish this paired lifecycle publication. It cannot
        // be dropped safely between the rollout append and live delivery.
        session
            .emit_turn_item_started(
                &turn,
                &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                    id: call_id.clone(),
                    tool: CollabAgentTool::Wait,
                    status: CollabAgentToolCallStatus::InProgress,
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: Vec::new(),
                    receiver_agents: Vec::new(),
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: Default::default(),
                    historical_agent_completions: None,
                }),
            )
            .await;

        // Nudges sent while an explicit timeout keeps the wait open are reported by
        // whichever result ends it, including an input-only exit.
        let mut nudged_assignment_ids: Vec<String> = Vec::new();
        // Close the published item on ordinary validation, store and cancellation errors.
        let mut result: Result<WaitAgentResult, FunctionCallError> = async {
            if deadline.is_some() && (cancellation_token.is_cancelled() || deadline_elapsed(deadline)) {
                let reason = if cancellation_token.is_cancelled() { "cancelled" } else { "timed_out" };
                return unopened_wait_result(
                    &turn, &args, parsed_cursor.as_ref().ok().copied().flatten(), wait_started, reason,
                );
            }
            let explicit_cursor = args.cursor.is_some();
            let parsed_cursor = parsed_cursor.map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "wait_agent cursor is invalid or no longer retained: {error}"
                ))
            })?;
            if let Some(targets) = &args.targets {
                let resolve = async {
                    let mut children = Vec::new();
                    for target in targets {
                        children.push(resolve_agent_target(&session, &turn, target).await?);
                    }
                    Ok::<_, FunctionCallError>(children)
                };
                let resolved = tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => Err("cancelled"),
                    _ = wait_until_deadline(deadline) => Err("timed_out"),
                    result = resolve => {
                        if deadline_elapsed(deadline) { Err("timed_out") } else { Ok(result?) }
                    }

                };
                let completion = match resolved {
                    Ok(children) => serde_json::to_value(session.services.agent_control.wait_for_child_completions(
                        &turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root),
                        &children, args.completion_mode.unwrap_or_default(), &cancellation_token, deadline,
                    ).await.map_err(|error| task_store_context_error("wait_agent", "selected completion wait failed", error))?)
                        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?,
                    Err(reason) => return unopened_wait_result(&turn, &args, parsed_cursor, wait_started, reason),
                };
                return Ok(WaitAgentResult {
                    message: SELECTED_WAIT_MESSAGE.into(),
                    timed_out: completion["reason"] == "timed_out",
                    completion: Some(completion),
                    ..Default::default()
                });
            }
            let mut previous_delivery_at_start = None;
            let mut folded_admission_events = 0_usize;
            let mut folded_completion_events = 0_usize;
            macro_rules! input_only {
                ($outcome:expr, $cursor:expr) => {{
                    let mut result = input_only_result(&turn, $outcome, $cursor, wait_started);
                    result.previous_delivery = previous_delivery_at_start.clone();
                    return Ok(result);
                }};
            }
            macro_rules! timed_out {
                ($cursor:expr) => {{
                    let mut result = input_only_result(&turn, WaitOutcome::TimedOut, $cursor, wait_started);
                    result.previous_delivery = previous_delivery_at_start.clone();
                    if folded_admission_events > 0 {
                        result.message.push_str(&admission_fold_note(folded_admission_events));
                    }
                    if folded_completion_events > 0 {
                        result.message.push_str(&completion_fold_note(folded_completion_events));
                    }
                    return Ok(result);
                }};
            }
            macro_rules! delivery_checkpoint {
                ($cursor:expr) => {
                    if deadline.is_some() {
                        if cancellation_token.is_cancelled() {
                            return Err(wait_cancelled());
                        }
                        if deadline_elapsed(deadline) {
                            timed_out!($cursor);
                        }
                    }
                };
            }
            macro_rules! before_delivery {
                ($future:expr, $cursor:expr) => {
                    tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => return Err(wait_cancelled()),
                        outcome = input.next() => {
                            delivery_checkpoint!($cursor);
                            input_only!(outcome, $cursor);
                        },
                        _ = wait_until_deadline(deadline) => timed_out!($cursor),
                        result = $future => {
                            delivery_checkpoint!($cursor);
                            result
                        },
                    }
                };
            }
            macro_rules! pending_input {
                ($cursor:expr) => {
                    if deadline.is_some() {
                        tokio::select! {
                            biased;
                            _ = cancellation_token.cancelled() => return Err(wait_cancelled()),
                            _ = wait_until_deadline(deadline) => timed_out!($cursor),
                            outcome = input.current() => {
                                delivery_checkpoint!($cursor);
                                outcome
                            },
                        }
                    } else {
                        input.current().await
                    }
                };
            }
            if cancellation_token.is_cancelled() {
                return Err(wait_cancelled());
            }
            if let Some(outcome) = pending_input!(parsed_cursor) {
                input_only!(outcome, parsed_cursor);
            }
            if args.mailbox_only {
                // Quiet/slot waits depend on new input, not descendant task
                // settlement. Reuse the input owner without scanning or advancing
                // durable task state; cancellation and caller deadlines still apply.
                let (outcome, _) = tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("wait_agent cancelled".to_string())),
                    result = wait_for_activity(&mut input, deadline, None, None, None, parsed_cursor) => {
                        result.map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
                    }
                };
                delivery_checkpoint!(parsed_cursor);
                input_only!(outcome, parsed_cursor);
            }
            let coordinator = session.services.agent_control.task_coordinator();
            // Already-pending input does not need durable task-store state. Avoid
            // delaying immediate mailbox or steering delivery on store startup.
            if coordinator.store().is_none() {
                before_delivery!(coordinator
                    .initialize_for_workspace_coordination(
                        session.services.state_db.clone(),
                        turn.config.sqlite_home.clone(),
                        turn.config.model_provider_id.clone(),
                        session.services.agent_control.session_id().to_string(),
                        turn.config.ephemeral,
                    ), parsed_cursor)
                    .map_err(|error| {
                        task_store_context_error(
                            "wait_agent",
                            "wait_agent could not initialize durable typed-task progress",
                            error,
                        )
                    })?;
            }
            let store = coordinator.store();
            if let Some(targets) = &args.acceptance {
                let root = coordinator.root_session_id().ok_or_else(||
                    FunctionCallError::RespondToModel("acceptance wait requires durable coordination".into()))?;
                let caller = turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root).to_string();
                let prefix = format!("{caller}/");
                let bindings = coordinator.bindings_for_recovery();
                let caller_binding = coordinator.binding_for_turn(&turn).filter(|binding|
                    binding.thread_id.as_deref() == Some(session.thread_id.to_string().as_str()));
                if turn.session_source.is_non_root_agent() && caller_binding.is_none() {
                    return Err(FunctionCallError::RespondToModel("acceptance wait requires the worker's bound attempt".into()));
                }
                let dependencies = match caller_binding.as_ref() {
                    Some(binding) => before_delivery!(coordinator.get_agent_task(
                        binding.assignment_id, Some(0)), parsed_cursor)
                        .map_err(|error| task_store_context_error("wait_agent", "caller dependency lookup failed", error))?
                        .assignment.dependencies,
                    None => Vec::new(),
                };
                for target in targets {
                    if !bindings.iter().any(|binding| binding.assignment_id == target.assignment_id
                        && binding.attempt_id == target.attempt_id && binding.root_session_id == root
                        && (binding.agent_path == caller || binding.agent_path.starts_with(&prefix)
                            || dependencies.contains(&binding.assignment_id)))
                    {
                        return Err(FunctionCallError::RespondToModel(
                            "acceptance targets must name current caller, descendant or declared dependency attempts".into()));
                    }
                }
                let store = store.as_ref().ok_or_else(||
                    FunctionCallError::RespondToModel("acceptance store unavailable".into()))?;
                let mut subscription = before_delivery!(store.subscribe_acceptance(
                    root, caller_binding.map(|binding| (binding.assignment_id, binding.attempt_id)),
                    targets.clone()), parsed_cursor)
                    .map_err(|error| task_store_context_error("wait_agent", "acceptance subscription failed", error))?;
                let readiness = before_delivery!(subscription.next(args.acceptance_cursor.as_deref()), parsed_cursor)
                    .map_err(|error| task_store_context_error("wait_agent", "acceptance observation failed", error))?;
                return Ok(WaitAgentResult {
                    message: "Selected criteria observed; this neither completes the whole task nor cancels any required work. Revalidate evidence before consumption.".into(),
                    typed_deltas: vec![json!({"acceptance_readiness": readiness})],
                    ..Default::default()
                });
            }
            if args.dependencies_only {
                let binding = coordinator.binding_for_turn(&turn).filter(|binding|
                    binding.thread_id.as_deref() == Some(session.thread_id.to_string().as_str()))
                    .ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness requires the caller's bound task attempt".into()))?;
                let store = store.as_ref().ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness store unavailable".into()))?;
                let mut subscription = before_delivery!(store.subscribe_dependency_readiness(
                    binding.assignment_id, binding.attempt_id), parsed_cursor)
                    .map_err(|error| task_store_context_error("wait_agent", "dependency subscription failed", error))?;
                let readiness = before_delivery!(subscription.next(args.dependency_cursor.as_deref()), parsed_cursor)
                    .map_err(|error| task_store_context_error("wait_agent", "dependency authority observation failed", error))?;
                return Ok(WaitAgentResult {
                    message: if readiness.ready {
                        "Declared prerequisites are authoritatively accepted at this observation; revalidate authority before consuming them."
                    } else {
                        "Dependency readiness is invalid: recover the returned blockers before consuming prerequisites."
                    }.into(),
                    typed_deltas: vec![json!({"dependency_readiness": readiness})],
                    ..Default::default()
                });
            }
            let root_session_id = coordinator.root_session_id();
            let consuming_agent_path = turn
                .session_source
                .get_agent_path()
                .unwrap_or_else(AgentPath::root)
                .to_string();
            let cursor = match (explicit_cursor, store.as_ref(), root_session_id.as_deref()) {
                (false, Some(store), Some(root_session_id)) => {
                    let acquisition_error = |error| task_store_context_error(
                        "wait_agent",
                        "wait_agent could not initialize its automatic cursor",
                        error,
                    );
                    let prepared = before_delivery!(store.prepare_automatic_wake_cursor(
                        root_session_id.to_string(), consuming_agent_path.clone(),
                    ), parsed_cursor).map_err(acquisition_error)?;
                    let (cursor, previous_delivery) = prepared.commit().await.map_err(acquisition_error)?;
                    previous_delivery_at_start = previous_delivery
                        .map(|value| serde_json::from_str(&value)).transpose()
                        .map_err(|error| FunctionCallError::RespondToModel(format!("wait_agent prior delivery is invalid: {error}")))?;
                    delivery_checkpoint!(cursor);
                    cursor
                }
                _ => parsed_cursor,
            };
            // Admission is not progress. Admission-only pages advance this scan
            // cursor without ending the wait; `cursor` stays the input-only report
            // and the compare-and-swap expectation until a result is delivered.
            let mut scan_cursor = cursor;
            let mut maintenance_deadline = Some(wait_started + maintenance_interval);
            let mut drained_event_pages = 0_u32;
            let (outcome, wake_read, hydrated_assignments, settled_revision) = 'wait_owner: loop {
                if let Some(outcome) = pending_input!(cursor) {
                    input_only!(outcome, cursor);
                }
                let current = before_delivery!(read_wake_events(store.as_ref(), root_session_id.as_deref(), scan_cursor), cursor)
                        .map_err(|error| {
                            task_store_context_error(
                                "wait_agent",
                                "wait_agent could not inspect durable progress before waiting",
                                error,
                            )
                        })?;
                if current.updated_agents.is_empty() {
                        let revision = match (store.as_ref(), root_session_id.as_deref()) {
                            (Some(store), Some(root)) => before_delivery!(store.task_state_revision_for_root(root), cursor).ok(),
                            _ => None,
                        };
                        let owners = before_delivery!(hydrate_wait_owner_assignments(
                            coordinator,
                            store.as_ref(),
                            root_session_id.as_deref(),
                            &consuming_agent_path,
                        ), cursor)
                        .map_err(FunctionCallError::RespondToModel)?;
                        if !owners.failures.is_empty() || !coordinator.unavailable_descendants().is_empty() || wait_owner_is_settled(&owners) {
                            break 'wait_owner (WaitOutcome::MaintenanceActivity, current, owners, revision);
                        }
                    }
                let (mut outcome, mut wake_read) = if current.updated_agents.is_empty() {
                let wait = wait_for_activity(
                    &mut input,
                    deadline,
                    maintenance_deadline,
                    store.as_ref(),
                    root_session_id.as_deref(),
                    scan_cursor,
                );
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        turn.turn_timing_state
                            .record_internally_drained_waits(drained_event_pages);
                        return Err(FunctionCallError::RespondToModel(
                            "wait_agent cancelled".to_string(),
                        ));
                    }
                    result = wait => {
                        delivery_checkpoint!(cursor);
                        result
                    },
                }
                .map_err(|error| {
                    turn.turn_timing_state
                        .record_internally_drained_waits(drained_event_pages);
                    task_store_context_error(
                        "wait_agent",
                        "wait_agent could not read durable typed-task progress",
                        error,
                    )
                })?
                } else {
                    delivery_checkpoint!(cursor);
                    (WaitOutcome::DurableActivity, current)
                };

                if outcome == WaitOutcome::TimedOut {
                    timed_out!(cursor);
                }
                if outcome == WaitOutcome::BoundaryElapsed {
                    let now = Instant::now();
                    let maintenance_due = maintenance_deadline.is_some_and(|value| now >= value);
                    if maintenance_due {
                        let maintenance = async {
                            if turn.session_source.is_non_root_agent() {
                                false
                            } else {
                                nudge_stalled_assignments(
                                    &session,
                                    turn.as_ref(),
                                    store.as_ref(),
                                    root_session_id.as_deref(),
                                    turn_state.as_deref(),
                                    &mut nudged_assignment_ids,
                                )
                                .await
                            }
                        };
                        let fresh_nudge = tokio::select! {
                            biased;
                            _ = cancellation_token.cancelled() => {
                                turn.turn_timing_state.record_internally_drained_waits(drained_event_pages);
                                return Err(FunctionCallError::RespondToModel("wait_agent cancelled".to_string()));
                            }
                            _ = wait_until_deadline(deadline) => timed_out!(cursor),
                            completed = maintenance => completed,
                        };
                        delivery_checkpoint!(cursor);
                        let read = tokio::select! {
                            biased;
                            _ = cancellation_token.cancelled() => {
                                turn.turn_timing_state.record_internally_drained_waits(drained_event_pages);
                                return Err(wait_cancelled());
                            }
                            _ = wait_until_deadline(deadline) => timed_out!(cursor),
                            read = read_wake_events(store.as_ref(), root_session_id.as_deref(), scan_cursor) => {
                                delivery_checkpoint!(cursor);
                                read
                            },
                        };
                        maintenance_deadline = if maintenance_interval.is_zero() {
                            None
                        } else {
                            Some(now + maintenance_interval)
                        };
                        wake_read = read.map_err(|error| {
                            turn.turn_timing_state.record_internally_drained_waits(drained_event_pages);
                            task_store_context_error(
                                "wait_agent",
                                "wait_agent could not reread durable typed-task progress after maintenance",
                                error,
                            )
                        })?;
                        if !wake_read.updated_agents.is_empty() {
                            outcome = WaitOutcome::DurableActivity;
                        }
                        // A nudge is maintenance, not a deliverable update. A caller
                        // that gave timeout_ms keeps waiting until its deadline and
                        // receives the accumulated nudges with that result.
                        if outcome == WaitOutcome::BoundaryElapsed
                            && fresh_nudge
                            && explicit_timeout_ms.is_none()
                        {
                            outcome = WaitOutcome::MaintenanceActivity;
                        }
                    }
                    if outcome == WaitOutcome::BoundaryElapsed {
                        continue;
                    }
                }

                if let Some(outcome) = pending_input!(cursor) {
                    input_only!(outcome, cursor);
                }
                if matches!(outcome, WaitOutcome::Steered | WaitOutcome::MailboxActivity | WaitOutcome::DeferredCompletion) {
                    input_only!(outcome, cursor);
                }
                if !wake_read.updated_agents.is_empty() {
                    prove_durable_forward_progress(scan_cursor, &wake_read).map_err(|message| {
                        turn.turn_timing_state
                            .record_internally_drained_waits(drained_event_pages);
                        FunctionCallError::RespondToModel(message)
                    })?;
                }

                if wake_read.updated_agents.is_empty() {
                    break (outcome, wake_read, HydratedAssignments::default(), None);
                }
                let (Some(store), Some(root_session_id)) = (store.as_ref(), root_session_id.as_deref())
                else {
                    break (outcome, wake_read, HydratedAssignments::default(), None);
                };

                if cancellation_token.is_cancelled() {
                    return Err(FunctionCallError::RespondToModel(
                        "wait_agent cancelled".to_string(),
                    ));
                }
                let first_page = wake_read;
                let first_assignment_ids = wake_assignment_ids(&first_page);
                let first_hydration = before_delivery!(hydrate_assignments(coordinator, &first_assignment_ids), cursor)
                    .map_err(|error| {
                        FunctionCallError::RespondToModel(format!(
                            "wait_agent could not hydrate its first durable event page: {error}"
                        ))
                    })?;
                let mut drain = WakeEventDrain::new(scan_cursor, first_page.clone(), first_hydration)
                    .map_err(FunctionCallError::RespondToModel)?;
                let mut drain_outcome = outcome;
                let mut fail_open = false;

                while drain.should_continue() {
                    let Some(next_cursor) = drain.cursor() else {
                        fail_open = true;
                        break;
                    };
                    let next_page = match read_next_wake_page(
                        store,
                        root_session_id,
                        next_cursor,
                        &mut input,
                        &cancellation_token,
                        deadline,
                    )
                    .await
                    {
                        BacklogPageRead::Page(Ok(page)) => {
                            delivery_checkpoint!(cursor);
                            page
                        },
                        BacklogPageRead::TimedOut => timed_out!(cursor),
                        BacklogPageRead::Page(Err(error)) => {
                            delivery_checkpoint!(cursor);
                            tracing::debug!(
                                %error,
                                cursor = %next_cursor,
                                "wait_agent backlog drain failed open after a durable page read error"
                            );
                            fail_open = true;
                            break;
                        }
                        BacklogPageRead::Activity(activity) => {
                            drain_outcome = activity;
                            break;
                        }
                        BacklogPageRead::Cancelled => {
                            turn.turn_timing_state.record_internally_drained_waits(
                                u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX),
                            );
                            return Err(FunctionCallError::RespondToModel(
                                "wait_agent cancelled".to_string(),
                            ));
                        }
                    };
                    if cancellation_token.is_cancelled() {
                        turn.turn_timing_state.record_internally_drained_waits(
                            u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX),
                        );
                        return Err(FunctionCallError::RespondToModel(
                            "wait_agent cancelled".to_string(),
                        ));
                    }
                    if let Some(activity) = pending_input!(cursor)
                    {
                        drain_outcome = activity;
                        break;
                    }

                    let assignment_ids = wake_assignment_ids(&next_page);
                    let hydration = match before_delivery!(hydrate_assignments(coordinator, &assignment_ids), cursor) {
                        Ok(hydration) => hydration,
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                cursor = %next_cursor,
                                "wait_agent backlog drain failed open after assignment hydration failed"
                            );
                            fail_open = true;
                            break;
                        }
                    };
                    if cancellation_token.is_cancelled() {
                        turn.turn_timing_state.record_internally_drained_waits(
                            u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX),
                        );
                        return Err(FunctionCallError::RespondToModel(
                            "wait_agent cancelled".to_string(),
                        ));
                    }
                    if let Some(activity) = pending_input!(cursor)
                    {
                        drain_outcome = activity;
                        break;
                    }
                    match drain.push(next_page, hydration) {
                        WakePageAcceptance::Accepted => {}
                        WakePageAcceptance::AggregateBoundReached => break,
                        WakePageAcceptance::FailOpen(message) => {
                            tracing::debug!(
                                reason = message,
                                cursor = %next_cursor,
                                "wait_agent backlog drain could not prove a safe continuation"
                            );
                            fail_open = true;
                            break;
                        }
                    }
                }

                if !fail_open && drain_outcome == WaitOutcome::DurableActivity {
                    if cancellation_token.is_cancelled() {
                        turn.turn_timing_state.record_internally_drained_waits(
                            u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX),
                        );
                        return Err(FunctionCallError::RespondToModel(
                            "wait_agent cancelled".to_string(),
                        ));
                    }
                    if let Some(activity) = pending_input!(cursor)
                    {
                        drain_outcome = activity;
                    } else if drain.internally_drained_pages() > 0 {
                        let assignment_ids = drain.assignment_ids();
                        match before_delivery!(hydrate_assignments(coordinator, &assignment_ids), cursor) {
                            Ok(hydration) => {
                                if let Err(message) = drain.replace_if_same_revisions(hydration) {
                                    tracing::debug!(
                                        reason = message,
                                        "wait_agent backlog drain failed open at its final task revision fence"
                                    );
                                    fail_open = true;
                                }
                            }
                            Err(error) => {
                                tracing::debug!(
                                    %error,
                                    "wait_agent backlog drain failed open at its final task hydration fence"
                                );
                                fail_open = true;
                            }
                        }
                    }
                }

                if fail_open {
                    let hydration = before_delivery!(hydrate_assignments(coordinator, &first_assignment_ids), cursor)
                        .map_err(|error| {
                            FunctionCallError::RespondToModel(format!(
                                "wait_agent could not fail open to its first durable event page: {error}"
                            ))
                        })?;
                    drain = WakeEventDrain::new(scan_cursor, first_page, hydration)
                        .map_err(FunctionCallError::RespondToModel)?;
                }

                drain.cursor().ok_or_else(|| {
                    FunctionCallError::RespondToModel(
                        "wait_agent durable wake omitted its cursor revision".to_string(),
                    )
                })?;
                drained_event_pages = drained_event_pages.saturating_add(
                    u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX),
                );
                let (mut wake_read, hydrated_assignments) = drain.finish();
                // An ordinary wait is a notification path, not a replay. A
                // caller can have read an exact report without advancing this
                // cursor, including in a different process before reconnect.
                if !explicit_cursor
                    && drain_outcome == WaitOutcome::DurableActivity
                    && hydrated_assignments.failures.is_empty()
                {
                    let partial_ids = wake_read.updated_agents.iter()
                        .filter(|event| event.reason == codex_agent_task_store::ObservationKind::PartialResult)
                        .map(|event| event.event_id)
                        .collect::<Vec<_>>();
                    if !partial_ids.is_empty() {
                        match before_delivery!(store.consumed_partial_result_wakes(&consuming_agent_path, &partial_ids), cursor) {
                            Ok(consumed) if !consumed.is_empty() => {
                                wake_read.updated_agents.retain(|event| {
                                    if !consumed.contains(&event.event_id) {
                                        return true;
                                    }
                                    if let Some(task) = hydrated_assignments.tasks.get(&event.assignment_id) {
                                        coordinator.record_first_meaningful_progress_once(
                                            event.attempt_id, event.reason, &task.assignment.created_at,
                                            &event.created_at, &turn.session_telemetry,
                                        );
                                        if task.receipt.is_some() {
                                            coordinator.record_root_receipt_hydration_once(
                                                event.attempt_id, &turn.session_telemetry,
                                            );
                                        }
                                    }
                                    false
                                });
                                wake_read.reason = wake_read.updated_agents.last().map(|event| event.reason);
                                if wake_read.updated_agents.is_empty()
                                    && wake_read.lost_to_retention_count == 0
                                {
                                    // Keep the published cursor and recovery
                                    // receipt intact until delivering a result.
                                    scan_cursor = wake_read.latest_event_id;
                                    continue;
                                }
                            }
                            Ok(_) => {}
                            Err(error) => tracing::warn!(%error, "partial-result consumption unavailable; delivering unfiltered wakes"),
                        }
                    }
                }
                if drain_outcome == WaitOutcome::DurableActivity
                    && hydrated_assignments.failures.is_empty()
                    && is_admission_only(&wake_read)
                {
                    // Acknowledge admission in the scan and keep waiting; the
                    // count is reported with whichever result ends this wait.
                    folded_admission_events =
                        folded_admission_events.saturating_add(wake_read.updated_agents.len());
                    scan_cursor = wake_read.latest_event_id;
                    continue;
                }
                // Once the child's result mail has won a wake, these durable
                // completion events would end the next wait at once with nothing
                // new. Fold them the same way.
                if drain_outcome == WaitOutcome::DurableActivity
                    && hydrated_assignments.failures.is_empty()
                    && before_delivery!(is_delivered_completion_only(store, &wake_read, &hydrated_assignments, &consuming_agent_path), cursor)
                {
                    for event in &wake_read.updated_agents {
                        if let Some(task) = hydrated_assignments.tasks.get(&event.assignment_id) {
                            coordinator.record_first_meaningful_progress_once(
                                event.attempt_id,
                                event.reason,
                                &task.assignment.created_at,
                                &event.created_at,
                                &turn.session_telemetry,
                            );
                            if task.receipt.is_some() {
                                coordinator.record_root_receipt_hydration_once(
                                    event.attempt_id,
                                    &turn.session_telemetry,
                                );
                            }
                        }
                    }
                    folded_completion_events =
                        folded_completion_events.saturating_add(wake_read.updated_agents.len());
                    scan_cursor = wake_read.latest_event_id;
                    continue;
                }
                // The completion forwarder commits these durable events before it
                // enqueues the result mail (session/mod.rs
                // maybe_notify_parent_of_terminal_turn), so the events can win the
                // wake while the mail is still in flight. Returning now would wake
                // the caller into a request without the result and cost another
                // wait. Give in-flight mail one bounded window; if it arrives, end
                // as the mailbox wake that the fold above already expects and leave
                // these events for that fold. Otherwise return them unchanged.
                if drain_outcome == WaitOutcome::DurableActivity
                    && hydrated_assignments.failures.is_empty()
                    && before_delivery!(is_undelivered_completion_only(store, &wake_read, &hydrated_assignments, &consuming_agent_path), cursor)
                {
                    tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => {
                            turn.turn_timing_state
                                .record_internally_drained_waits(drained_event_pages);
                            return Err(FunctionCallError::RespondToModel(
                                "wait_agent cancelled".to_string(),
                            ));
                        }
                        outcome = input.next() => {
                            turn.turn_timing_state
                                .record_internally_drained_waits(drained_event_pages);
                            input_only!(outcome, cursor);
                        }
                        _ = wait_until_deadline(deadline) => timed_out!(cursor),
                        _ = tokio::time::sleep(COMPLETION_MAIL_GRACE) => {}
                    }
                }
                break (drain_outcome, wake_read, hydrated_assignments, None);
            };
            turn.turn_timing_state
                .record_internally_drained_waits(drained_event_pages);
            let mut typed_deltas = Vec::with_capacity(wake_read.updated_agents.len());
            if let Some(outcome) = pending_input!(cursor) {
                input_only!(outcome, cursor);
            }
            // Reuse the settled payload only behind a cross-connection fence.
            // Active/expiring leases are time-dependent and are never cached.
            let reusable = hydrated_assignments.tasks.values().all(|task| {
                !matches!(task.workspace_status.lease_state,
                    Some(codex_agent_task_store::LeaseState::Active | codex_agent_task_store::LeaseState::Expired))
            }) && match (settled_revision, store.as_ref(), root_session_id.as_deref()) {
                (Some(before), Some(store), Some(root)) => before_delivery!(store.task_state_revision_for_root(root), cursor).ok() == Some(before),
                _ => false,
            };
            let refreshed_owner_assignments;
            let owner_assignments = if reusable {
                &hydrated_assignments
            } else {
                refreshed_owner_assignments = before_delivery!(hydrate_wait_owner_assignments(
                    coordinator, store.as_ref(), root_session_id.as_deref(), &consuming_agent_path,
                ), cursor).map_err(FunctionCallError::RespondToModel)?;
                &refreshed_owner_assignments
            };
            let owner_states = authoritative_wait_states(owner_assignments).ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "wait_agent could not bind its authoritative wait to exact task revisions"
                        .to_string(),
                )
            })?;
            for event in &wake_read.updated_agents {
                let Some(task) = hydrated_assignments.tasks.get(&event.assignment_id) else {
                    if hydrated_assignments.failures.contains_key(&event.assignment_id) {
                        continue;
                    }
                    return Err(
                        FunctionCallError::RespondToModel(format!(
                            "wait_agent lost hydrated assignment {}",
                            event.assignment_id
                        ))
                    );
                };
                coordinator.record_first_meaningful_progress_once(
                    event.attempt_id,
                    event.reason,
                    &task.assignment.created_at,
                    &event.created_at,
                    &turn.session_telemetry,
                );
                if task.current_attempt.attempt_id != event.attempt_id {
                    typed_deltas.push(json!({
                        "event_id": event.event_id,
                        "assignment_id": event.assignment_id,
                        "attempt_id": event.attempt_id,
                        "reason": event.reason,
                        "summary": event.summary,
                        "created_at": event.created_at,
                        "historical": true,
                        "receipt": {
                            "source": "get_agent_task",
                            "assignment_id": event.assignment_id,
                            "attempt_id": event.attempt_id,
                            "availability": "not_observed"
                        },
                    }));
                    continue;
                }
                if task.receipt.is_some() {
                    coordinator
                        .record_root_receipt_hydration_once(event.attempt_id, &turn.session_telemetry);
                }
                typed_deltas.push(json!({
                    "event_id": event.event_id,
                    "assignment_id": event.assignment_id,
                    "attempt_id": event.attempt_id,
                    "reason": event.reason,
                    "summary": event.summary,
                    "created_at": event.created_at,
                    "epoch": task.workspace_status.epoch,
                    "gates": task.gates,
                    "receipt": durable_receipt_pointer(
                        event.assignment_id.to_string(),
                        task.receipt.is_some(),
                        Some(event.attempt_id),
                    ),
                    "last_progress_at": task.workspace_status.last_progress_at,
                    "lease_state": task.workspace_status.lease_state,
                    "stale_reason": task.workspace_status.stale_reason,
                    "next_required_action": task.workspace_status.next_required_action,
                    "nudge_sent_at": task.workspace_status.nudge_sent_at,
                }));
            }
            let mut failures = hydrated_assignments.failures.clone();
            failures.extend(owner_assignments.failures.clone());
            for (assignment_id, error) in failures {
                typed_deltas.push(json!({"assignment_id": assignment_id, "health": "unavailable",
                    "obligation_resolved": false, "receipt": durable_receipt_pointer(assignment_id.to_string(), false, None),
                    "error": error}));
            }
            let unresolved_descendants = coordinator.unavailable_descendants();
            for (thread_id, error) in &unresolved_descendants {
                typed_deltas.push(json!({"thread_id": thread_id, "health": "unavailable",
                    "obligation_resolved": false, "error": error}));
            }
            let mut result = WaitAgentResult::from_outcome(
                outcome,
                wake_read
                    .latest_event_id
                    .map(|event_id| event_id.to_string()),
                typed_deltas,
                wake_read.truncated_count,
                nudged_assignment_ids.clone(),
            );
            if outcome == WaitOutcome::MaintenanceActivity
                && result.nudged_assignment_ids.is_empty()
                && result.typed_deltas.is_empty()
                && wait_owner_is_settled(owner_assignments)
            {
                result.message = SETTLED_OWNER_MESSAGE.to_string();
            }
            if folded_admission_events > 0 {
                result
                    .message
                    .push_str(&admission_fold_note(folded_admission_events));
            }
            if folded_completion_events > 0 {
                result
                    .message
                    .push_str(&completion_fold_note(folded_completion_events));
            }
            result.authoritative_wait_signal = unresolved_descendants.is_empty().then(|| authoritative_wait_signal(
                root_session_id.as_deref(),
                &consuming_agent_path,
                &owner_states,
                Some(&result.message),
            )).flatten();
            if drained_event_pages > 0 {
                let resource_identity_hash = sha256_text(&format!(
                    "agent-event-wait\0{}\0{}",
                    root_session_id.as_deref().unwrap_or_default(),
                    consuming_agent_path,
                ));
                let state_revision = sha256_text(
                    &json!({
                        "cursor": &result.cursor,
                        "typed_deltas": &result.typed_deltas,
                        "truncated_count": result.truncated_count,
                        "nudged_assignment_ids": &result.nudged_assignment_ids,
                        "timed_out": result.timed_out,
                    })
                    .to_string(),
                );
                result.deterministic_continuation_receipts.push(
                    TurnTimingDeterministicContinuationReceipt {
                        class: DeterministicContinuationClass::AgentEventWait,
                        wire_identity: String::new(),
                        resource_identity_hash,
                        state_revision,
                        host_action: DeterministicContinuationHostAction::AwaitStateChange,
                        action_bounds_hash: sha256_text(
                            &json!({
                                "cursor": &result.cursor,
                                "internally_drained_event_pages": drained_event_pages,
                                "max_event_pages": MAX_WAKE_EVENT_DRAIN_PAGES,
                                "max_events": MAX_WAKE_EVENTS_PER_ROOT,
                                "termination": "backlog-exhausted-or-revision-change-or-input-or-terminal-or-error-or-aggregate-bound-or-cancellation",
                            })
                            .to_string(),
                        ),
                        suppressed_continuation_count: drained_event_pages,
                    },
                );
            }
            delivery_checkpoint!(cursor);
            if deadline.is_none() {
                record_delivered_wait(&turn, outcome, wait_started);
            }

            // Finish every fallible hydration before acknowledgment. Retain the
            // exact prepared result before atomically publishing its cursor and
            // recovery receipt. A lost/interrupted response remains addressable
            // from the next ordinary wait, including after a restart.
            if !explicit_cursor
                && let (Some(store), Some(root)) = (store.as_ref(), root_session_id.as_deref())
            {
                result.previous_delivery = before_delivery!(store.automatic_wake_delivery(root.to_string(), consuming_agent_path.clone()), cursor).map_err(|error| task_store_context_error("wait_agent", "wait_agent could not recover its prior delivery", error))?
                    .map(|value| serde_json::from_str(&value)).transpose()
                    .map_err(|error| FunctionCallError::RespondToModel(format!("wait_agent prior delivery is invalid: {error}")))?;
                if let Some(next) = result.cursor.as_deref().map(WakeEventId::parse).transpose()
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
                    && Some(next) != cursor
                {
                    // Keep the preceding artifact pointer in this retained result.
                    // It is a bounded receipt, not an embedded result, and preserves
                    // recovery across multiple interrupted responses.
                    let retained = serde_json::to_value(&result).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                    // The cursor outlives tool-response delivery and history pruning.
                    // Retain its recovery chain under that durable owner before CAS.
                    let canonical = codex_tools::CanonicalToolResult::json(retained);
                    let capture = PendingWakeArtifact::capture(&session, &turn.config.codex_home, canonical);
                    let mut retained_artifact = if deadline.is_some() {
                        before_delivery!(capture, cursor)
                    } else {
                        capture.await
                    }.map_err(|error| FunctionCallError::RespondToModel(format!(
                        "wait_agent delivery capture owner failed: {error}"
                    )))?;
                    if !retained_artifact.artifact.complete {
                        return Err(FunctionCallError::RespondToModel("wait_agent could not retain its delivery; cursor unchanged".to_string()));
                    }
                    let artifact_id = retained_artifact.artifact.artifact_id().ok_or_else(|| FunctionCallError::RespondToModel("wait_agent retained delivery has no identity".to_string()))?;
                    let receipt = json!({"cursor": result.cursor, "artifact_id": artifact_id, "thread_id": session.thread_id, "recovery_tool": "read_tool_output"});
                    let publish_error = |error| task_store_context_error(
                        "wait_agent", "wait_agent could not publish its retained delivery", error,
                    );
                    let prepare = store.prepare_automatic_wake_delivery(
                        root.to_string(), consuming_agent_path.clone(), cursor, next, receipt.to_string(),
                    );
                    let prepared = if deadline.is_some() {
                        before_delivery!(prepare, cursor)
                    } else {
                        prepare.await
                    }.map_err(publish_error)?;
                    // No await before handing off the admitted commit. The
                    // tracked owner settles custody even if the handler is
                    // aborted: committed or ambiguous results stay protected;
                    // only a confirmed CAS loser can be released.
                    let home = turn.config.codex_home.clone();
                    let thread_id = session.thread_id.to_string();
                    let published = session.terminal_tasks.spawn(async move {
                        retained_artifact.retain();
                        let published = prepared.commit().await.map_err(publish_error)?;
                        if !published
                            && let Some(id) = retained_artifact.artifact.id
                        {
                            crate::tools::command_output_artifact::release_unpublished_durable_receipt_artifact(
                                &home, &thread_id, id,
                            ).await.map_err(|error| {
                                tracing::warn!(%error, "wait_agent unpublished delivery cleanup failed");
                                FunctionCallError::RespondToModel(format!(
                                    "wait_agent unpublished delivery cleanup failed: {error}"
                                ))
                            })?;
                        }
                        Ok::<_, FunctionCallError>(published)
                    }).await.map_err(|error| FunctionCallError::RespondToModel(format!(
                        "wait_agent delivery commit owner failed: {error}"
                    )))??;
                    if !published {
                        return Err(FunctionCallError::RespondToModel("wait_agent concurrent consumer advanced the cursor; call wait_agent again to recover its retained delivery".to_string()));
                    }
                    if deadline.is_some() {
                        record_delivered_wait(&turn, outcome, wait_started);
                    }
                    // The cursor and recovery pointer committed together. Do
                    // not turn a committed result into a timeout or cancel it.
                    return Ok(result);
                }
            }
            delivery_checkpoint!(cursor);
            if deadline.is_some() {
                record_delivered_wait(&turn, outcome, wait_started);
            }
            Ok(result)
        }
        .await;

        let mut receivers = WaitReceivers::default();
        if let Ok(result) = &mut result {
            // Input-only exits, including timeout during delivery preparation,
            // may not yet carry the nudges already sent during maintenance.
            if !nudged_assignment_ids.is_empty() && result.nudged_assignment_ids.is_empty() {
                result
                    .message
                    .push_str(&nudge_sentence(&nudged_assignment_ids));
                result.nudged_assignment_ids = std::mem::take(&mut nudged_assignment_ids);
            }
            // Mail stays queued for the next request; name who it is from.
            let mut mailbox_authors = Vec::new();
            let mut receiver_enrichment_complete = true;
            if result.mailbox_wake {
                match observe_wait_receiver(
                    deadline,
                    &cancellation_token,
                    session.input_queue.pending_mailbox_authors(),
                )
                .await
                {
                    Some(authors) => {
                        for author in authors {
                            if !mailbox_authors.contains(&author) {
                                mailbox_authors.push(author);
                            }
                        }
                    }
                    None => receiver_enrichment_complete = false,
                }
            }
            if !mailbox_authors.is_empty() {
                let authors = mailbox_authors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                result.message = result
                    .message
                    .replacen(MAILBOX_WAKE_MESSAGE, &mailbox_wake_message(&authors), 1);
            }
            receivers = wait_receivers(
                &session,
                result,
                &mailbox_authors,
                deadline,
                &cancellation_token,
            )
            .await;
            receivers.enrichment_incomplete |= !receiver_enrichment_complete;
        }

        observation.finish(if result.is_ok() {"returned"} else {"failed"},
            json!({"receiver_thread_ids":receivers.thread_ids,
                "receiver_enrichment_incomplete":receivers.enrichment_incomplete,
                "join_scope":"observed_wait_result_not_all_descendants"}));
        session
            .emit_turn_item_completed(
                &turn,
                TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                    id: call_id,
                    tool: CollabAgentTool::Wait,
                    status: if result.is_ok() {
                        CollabAgentToolCallStatus::Completed
                    } else {
                        CollabAgentToolCallStatus::Failed
                    },
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: receivers.thread_ids,
                    receiver_agents: receivers.agents,
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: receivers.states,
                    historical_agent_completions: None,
                }),
            )
            .await;

        result.map(boxed_tool_output)
    }
}

// A wait may stop observing capture while artifact I/O is still in
// progress. Keep a guard in the tracked producer and its returned value so
// a deadline or forced abort cannot strand an unpublished artifact.
struct PendingWakeArtifact {
    artifact: crate::tools::command_output_artifact::CanonicalOutputArtifact,
    cleanup: Option<(tokio_util::task::TaskTracker, std::path::PathBuf, String)>,
}

impl PendingWakeArtifact {
    async fn capture(
        session: &crate::session::session::Session,
        home: &std::path::Path,
        canonical: codex_tools::CanonicalToolResult,
    ) -> Result<Self, tokio::sync::oneshot::error::RecvError> {
        let tracker = session.terminal_tasks.clone();
        let home = home.to_path_buf();
        let thread_id = session.thread_id.to_string();
        let (captured, receipt) = tokio::sync::oneshot::channel();
        session.terminal_tasks.spawn(async move {
            let artifact = crate::tools::command_output_artifact::create_durable_recovery_artifact(
                &home, &thread_id, &canonical,
            ).await;
            // If the receiver is gone, drop the guard before this producer
            // leaves the tracker so shutdown also owns the cleanup.
            let _ = captured.send(Self { artifact, cleanup: Some((tracker, home, thread_id)) });
        });
        receipt.await
    }

    fn retain(&mut self) {
        self.cleanup = None;
    }
}

impl Drop for PendingWakeArtifact {
    fn drop(&mut self) {
        if !self.artifact.complete {
            return;
        }
        if let Some((tracker, home, thread_id)) = self.cleanup.take()
            && let Some(id) = self.artifact.id
        {
            tracker.spawn(async move {
                if let Err(error) = crate::tools::command_output_artifact::release_unpublished_durable_receipt_artifact(
                    &home, &thread_id, id,
                ).await {
                    tracing::warn!(%error, "wait_agent abandoned delivery cleanup failed");
                }
            });
        }
    }
}

const SELECTED_WAIT_MESSAGE: &str =
    "Selected-child wait ended; terminal outcomes are not deliverable acceptance.";

fn wait_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("wait_agent cancelled".to_string())
}

fn unopened_wait_result(
    turn: &crate::session::turn_context::TurnContext,
    args: &WaitArgs,
    cursor: Option<WakeEventId>,
    started: Instant,
    reason: &'static str,
) -> Result<WaitAgentResult, FunctionCallError> {
    if let Some(targets) = &args.targets {
        return Ok(WaitAgentResult {
            message: SELECTED_WAIT_MESSAGE.into(),
            timed_out: reason == "timed_out",
            completion: Some(json!({
                "reason": reason,
                "mode": args.completion_mode.unwrap_or_default(),
                "outcomes": [],
                "unresolved_targets": targets,
                "acceptance": "not_evaluated",
            })),
            ..Default::default()
        });
    }
    if reason == "cancelled" {
        return Err(wait_cancelled());
    }
    Ok(input_only_result(turn, WaitOutcome::TimedOut, cursor, started))
}

fn record_delivered_wait(
    turn: &crate::session::turn_context::TurnContext,
    outcome: WaitOutcome,
    wait_started: Instant,
) {
    turn.session_telemetry.counter(
        "codex.multi_agent.root_wait",
        1,
        &[(
            "outcome",
            match outcome {
                WaitOutcome::MailboxActivity => "mailbox",
                WaitOutcome::DeferredCompletion => "deferred_completion",
                WaitOutcome::DurableActivity => "durable_progress",
                WaitOutcome::MaintenanceActivity => "maintenance_activity",
                WaitOutcome::Steered => "steered",
                WaitOutcome::BoundaryElapsed => "boundary_elapsed",
                WaitOutcome::TimedOut => "timed_out",
            },
        )],
    );
    turn.session_telemetry.histogram(
        "codex.multi_agent.root_wait_duration_ms",
        i64::try_from(wait_started.elapsed().as_millis()).unwrap_or(i64::MAX),
        &[],
    );
}

fn durable_receipt_pointer(assignment_id: String, available: bool, attempt_id: Option<AttemptId>) -> JsonValue {
    json!({
        "available": available,
        "source": "get_agent_task",
        "assignment_id": assignment_id,
        "attempt_id": attempt_id,
    })
}

fn sha256_text(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

#[derive(Clone, Default)]
struct HydratedAssignments {
    revisions: BTreeMap<AssignmentId, String>,
    tasks: BTreeMap<AssignmentId, AgentTask>,
    failures: BTreeMap<AssignmentId, String>,
}

#[derive(Debug, Eq, PartialEq)]
enum WakePageAcceptance {
    Accepted,
    AggregateBoundReached,
    FailOpen(String),
}

struct WakeEventDrain {
    combined: WakeRead,
    hydrated_assignments: HydratedAssignments,
    seen_event_ids: HashSet<WakeEventId>,
    page_count: usize,
}

impl WakeEventDrain {
    fn new(
        cursor: Option<WakeEventId>,
        mut first: WakeRead,
        hydrated_assignments: HydratedAssignments,
    ) -> Result<Self, String> {
        prove_durable_forward_progress(cursor, &first)?;
        if first.updated_agents.len() > MAX_WAKE_EVENTS_PER_ROOT {
            return Err(
                "wait_agent first durable page exceeded the retained-event bound".to_string(),
            );
        }
        let assignment_ids = wake_assignment_ids(&first);
        if !assignment_ids
            .iter()
            .all(|assignment_id| hydrated_assignments.revisions.contains_key(assignment_id))
        {
            return Err("wait_agent first durable page omitted an assignment revision".to_string());
        }
        let seen_event_ids = first
            .updated_agents
            .iter()
            .map(|event| event.event_id)
            .collect();
        first.truncated_count = first
            .lost_to_retention_count
            .saturating_add(first.remaining_count);
        Ok(Self {
            combined: first,
            hydrated_assignments,
            seen_event_ids,
            page_count: 1,
        })
    }

    fn push(
        &mut self,
        page: WakeRead,
        hydrated_assignments: HydratedAssignments,
    ) -> WakePageAcceptance {
        if self.page_count >= MAX_WAKE_EVENT_DRAIN_PAGES
            || self
                .combined
                .updated_agents
                .len()
                .saturating_add(page.updated_agents.len())
                > MAX_WAKE_EVENTS_PER_ROOT
        {
            return WakePageAcceptance::AggregateBoundReached;
        }
        let Some(cursor) = self.cursor() else {
            return WakePageAcceptance::FailOpen(
                "the accepted wake page omitted its exact cursor".to_string(),
            );
        };
        if let Err(message) = prove_durable_forward_progress(Some(cursor), &page) {
            return WakePageAcceptance::FailOpen(message);
        }
        if page.lost_to_retention_count != 0 {
            return WakePageAcceptance::FailOpen(
                "an exact retained wake cursor unexpectedly crossed the retention floor"
                    .to_string(),
            );
        }
        if page
            .updated_agents
            .iter()
            .any(|event| self.seen_event_ids.contains(&event.event_id))
        {
            return WakePageAcceptance::FailOpen(
                "durable wake pagination repeated an accepted event".to_string(),
            );
        }
        let page_assignment_ids = wake_assignment_ids(&page);
        if !page_assignment_ids
            .iter()
            .all(|assignment_id| hydrated_assignments.revisions.contains_key(assignment_id))
        {
            return WakePageAcceptance::FailOpen(
                "durable wake pagination omitted a task revision".to_string(),
            );
        }
        for (assignment_id, current) in &hydrated_assignments.revisions {
            let Some(accepted) = self.hydrated_assignments.revisions.get(assignment_id) else {
                continue;
            };
            if current != accepted {
                return WakePageAcceptance::FailOpen(format!(
                    "assignment {assignment_id} changed revision during durable wake pagination"
                ));
            }
        }

        self.seen_event_ids
            .extend(page.updated_agents.iter().map(|event| event.event_id));
        self.hydrated_assignments
            .revisions
            .extend(hydrated_assignments.revisions);
        self.hydrated_assignments
            .tasks
            .extend(hydrated_assignments.tasks);
        self.hydrated_assignments.failures.extend(hydrated_assignments.failures);
        self.combined.reason = page.reason.or(self.combined.reason);
        self.combined.updated_agents.extend(page.updated_agents);
        self.combined.latest_event_id = page.latest_event_id;
        self.combined.remaining_count = page.remaining_count;
        self.combined.truncated_count = self
            .combined
            .lost_to_retention_count
            .saturating_add(self.combined.remaining_count);
        self.combined.timed_out = false;
        self.page_count = self.page_count.saturating_add(1);
        WakePageAcceptance::Accepted
    }

    fn should_continue(&self) -> bool {
        self.hydrated_assignments.failures.is_empty() && self.combined.remaining_count > 0
            && self.page_count < MAX_WAKE_EVENT_DRAIN_PAGES
            && self.combined.updated_agents.len() < MAX_WAKE_EVENTS_PER_ROOT
            && !self
                .hydrated_assignments
                .tasks
                .values()
                .any(|task| task.current_attempt.state.is_terminal())
    }

    fn cursor(&self) -> Option<WakeEventId> {
        self.combined.latest_event_id
    }

    fn assignment_ids(&self) -> BTreeSet<AssignmentId> {
        self.hydrated_assignments
            .revisions
            .keys()
            .copied()
            .collect()
    }

    fn verify_same_revisions(
        &self,
        hydrated_assignments: &HydratedAssignments,
    ) -> Result<(), String> {
        for (assignment_id, accepted) in &self.hydrated_assignments.revisions {
            let Some(current) = hydrated_assignments.revisions.get(assignment_id) else {
                return Err("durable wake pagination lost an assignment revision".to_string());
            };
            if current != accepted {
                return Err(format!(
                    "assignment {assignment_id} changed revision during durable wake pagination"
                ));
            }
        }
        Ok(())
    }

    fn replace_if_same_revisions(
        &mut self,
        hydrated_assignments: HydratedAssignments,
    ) -> Result<(), String> {
        self.verify_same_revisions(&hydrated_assignments)?;
        self.hydrated_assignments = hydrated_assignments;
        Ok(())
    }

    fn internally_drained_pages(&self) -> usize {
        self.page_count.saturating_sub(1)
    }

    fn finish(self) -> (WakeRead, HydratedAssignments) {
        (self.combined, self.hydrated_assignments)
    }
}

fn prove_durable_forward_progress(
    cursor: Option<WakeEventId>,
    wake_read: &WakeRead,
) -> Result<(), String> {
    if wake_read.updated_agents.is_empty() {
        return Err("wait_agent durable wake contained no advancing event".to_string());
    }
    let Some(latest) = wake_read.latest_event_id else {
        return Err("wait_agent durable wake omitted its cursor revision".to_string());
    };
    if cursor == Some(latest) {
        return Err("wait_agent durable wake repeated its cursor identity".to_string());
    }
    if wake_read.updated_agents.last().map(|event| event.event_id) != Some(latest) {
        return Err("wait_agent durable wake cursor did not identify its final event".to_string());
    }
    let mut page_ids = HashSet::with_capacity(wake_read.updated_agents.len());
    for event in &wake_read.updated_agents {
        if cursor == Some(event.event_id) || !page_ids.insert(event.event_id) {
            return Err("wait_agent durable wake page repeated an event identity".to_string());
        }
    }
    if wake_read.truncated_count
        != wake_read
            .lost_to_retention_count
            .saturating_add(wake_read.remaining_count)
    {
        return Err("wait_agent durable wake omitted exact retained-event bounds".to_string());
    }
    Ok(())
}

fn wake_assignment_ids(wake_read: &WakeRead) -> BTreeSet<AssignmentId> {
    wake_read
        .updated_agents
        .iter()
        .map(|event| event.assignment_id)
        .collect()
}


async fn hydrate_assignments(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    assignment_ids: &BTreeSet<AssignmentId>,
) -> Result<HydratedAssignments, String> {
    let mut hydrated = HydratedAssignments::default();
    for assignment_id in assignment_ids {
        let task = match coordinator
            .get_agent_task(*assignment_id, Some(0))
            .await
        {
            Ok(task) => task,
            Err(error) if assignment_local_failure(&error) => {
                // Stable sentinel is not task evidence. Keep this obligation
                // visible on every owner read, including after cursor advance.
                let revision = sha256_text(&format!("unavailable:{assignment_id}"));
                hydrated.revisions.insert(*assignment_id, revision);
                hydrated.failures.insert(*assignment_id, task_store_error_detail("wait_agent", error));
                continue;
            }
            Err(error) => return Err(task_store_error_detail("wait_agent", error)),
        };
        let revision = agent_task_revision(&task)
            .map_err(|error| format!("assignment {assignment_id} revision: {error}"))?;
        hydrated.revisions.insert(*assignment_id, revision);
        hydrated.tasks.insert(*assignment_id, task);
    }
    Ok(hydrated)
}

fn agent_task_revision(task: &AgentTask) -> Result<String, serde_json::Error> {
    serde_json::to_vec(task).map(|bytes| hex::encode(Sha256::digest(bytes)))
}

async fn hydrate_wait_owner_assignments(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
) -> Result<HydratedAssignments, String> {
    let (Some(store), Some(root_session_id)) = (store, root_session_id) else {
        return Ok(HydratedAssignments::default());
    };
    let descendant_prefix = format!("{consuming_agent_path}/");
    let assignment_ids = store
        .list_agent_task_bindings(root_session_id.to_string(), None)
        .await
        .map_err(|error| {
            format!(
                "wait_agent could not list its durable task owners: {}",
                task_store_error_detail("wait_agent", error)
            )
        })?
        .into_iter()
        .filter(|binding| binding.agent_path.starts_with(&descendant_prefix))
        .map(|binding| binding.assignment_id)
        .collect::<BTreeSet<_>>();
    hydrate_assignments(coordinator, &assignment_ids).await
}

fn wait_owner_is_settled(assignments: &HydratedAssignments) -> bool {
    assignments.failures.is_empty() && !assignments.tasks.is_empty()
        && assignments.tasks.values().all(|task| {
            task.current_attempt.state.is_terminal()
                && (task.current_attempt.state != AttemptState::Completed
                    || !has_pending_required_gates(task))
        })
}

fn has_pending_required_gates(task: &AgentTask) -> bool {
    matches!(
        task.assignment.admission_origin,
        AssignmentAdmissionOrigin::Typed
    ) && task
        .workspace_status
        .pending_gates
        .iter()
        .any(|gate| !gate.is_waivable())
}

enum BacklogPageRead {
    Page(codex_agent_task_store::StoreResult<WakeRead>),
    Activity(WaitOutcome),
    Cancelled,
    TimedOut,
}

async fn read_next_wake_page(
    store: &std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>,
    root_session_id: &str,
    cursor: WakeEventId,
    input: &mut AgentWaitInput<'_>,
    cancellation_token: &CancellationToken,
    deadline: Option<Instant>,
) -> BacklogPageRead {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => BacklogPageRead::Cancelled,
        outcome = input.next() => {
            if deadline_elapsed(deadline) {
                BacklogPageRead::TimedOut
            } else {
                BacklogPageRead::Activity(outcome)
            }
        },
        _ = wait_until_deadline(deadline) => BacklogPageRead::TimedOut,
        page = store.read_wake_events(root_session_id.to_string(), Some(cursor)) => BacklogPageRead::Page(page),
    }
}

struct AgentWaitInput<'a> {
    session: &'a crate::session::session::Session,
    turn_state: Option<&'a tokio::sync::Mutex<crate::state::TurnState>>,
    receiver: tokio::sync::watch::Receiver<InputQueueActivity>,
}

impl AgentWaitInput<'_> {
    async fn current(&mut self) -> Option<WaitOutcome> {
        self.receiver.borrow_and_update();
        self.session
            .input_queue
            .pending_agent_activity(self.turn_state)
            .await
            .map(input_outcome)
    }

    async fn next(&mut self) -> WaitOutcome {
        input_outcome(
            self.session
                .input_queue
                .next_agent_activity(self.turn_state, &mut self.receiver)
                .await,
        )
    }
}

fn input_outcome(activity: InputQueueActivity) -> WaitOutcome {
    match activity {
        InputQueueActivity::Mailbox => WaitOutcome::MailboxActivity,
        InputQueueActivity::Steer => WaitOutcome::Steered,
        InputQueueActivity::InternalCompletion => WaitOutcome::DeferredCompletion,
    }
}

fn input_only_read(cursor: Option<WakeEventId>) -> WakeRead {
    WakeRead {
        status: WakeReadStatus::Unknown,
        reason: None,
        updated_agents: Vec::new(),
        latest_event_id: cursor,
        lost_to_retention_count: 0,
        remaining_count: 0,
        truncated_count: 0,
        timed_out: false,
    }
}

fn input_only_result(
    turn: &crate::session::turn_context::TurnContext,
    outcome: WaitOutcome,
    cursor: Option<WakeEventId>,
    started: Instant,
) -> WaitAgentResult {
    turn.session_telemetry.counter(
        "codex.multi_agent.root_wait",
        1,
        &[(
            "outcome",
            match outcome {
                WaitOutcome::Steered => "steered",
                WaitOutcome::MailboxActivity => "mailbox",
                WaitOutcome::TimedOut => "timed_out",
                _ => "deferred_completion",
            },
        )],
    );
    turn.session_telemetry.histogram(
        "codex.multi_agent.root_wait_duration_ms",
        i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        &[],
    );
    // No durable page has been delivered. The cursor is unchanged (or
    // uninitialized), and no authoritative completion or delivery receipt exists.
    WaitAgentResult::from_outcome(
        outcome,
        cursor.map(|value| value.to_string()),
        Vec::new(),
        0,
        Vec::new(),
    )
}


impl CoreToolRuntime for Handler {
    fn delegates_workspace_admission(&self) -> bool {
        // AgentControl and the task store own event waiting and cursor commits.
        // A checkout lease here blocks the control calls that can end the wait.
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        // Let cooperative cancellation close the published item before TurnAborted.
        true
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    acceptance: Option<Vec<codex_agent_task_store::AcceptanceTarget>>,
    acceptance_cursor: Option<String>,
    targets: Option<Vec<String>>,
    completion_mode: Option<crate::agent::control::completion::CompletionMode>,
    #[serde(default)]
    mailbox_only: bool,
    #[serde(default)]
    dependencies_only: bool,
    dependency_cursor: Option<String>,
    timeout_ms: Option<i64>,
    cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct WaitAgentResult {
    pub(crate) message: String,
    pub(crate) timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completion: Option<JsonValue>,
    pub(crate) cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_delivery: Option<JsonValue>,
    pub(crate) typed_deltas: Vec<JsonValue>,
    pub(crate) truncated_count: u64,
    pub(crate) nudged_assignment_ids: Vec<String>,
    #[serde(skip)]
    pub(crate) deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    #[serde(skip)]
    pub(crate) authoritative_wait_signal: Option<JsonValue>,
    /// Mail ended this wait; the handler names its authors before returning.
    #[serde(skip)]
    pub(crate) mailbox_wake: bool,
}

/// Every message names its outcome kind. Mail is delivered with the next
/// request, so a mailbox wake is never a statement that agent work finished.
const MAILBOX_WAKE_MESSAGE: &str =
    "Wait woke on mailbox activity: new agent messages arrive with your next request.";

const SETTLED_OWNER_MESSAGE: &str = "Wait found no pending owned agent work: every assignment this wait owns has settled, so another wait returns immediately.";

fn mailbox_wake_message(authors: &[String]) -> String {
    format!(
        "Wait woke on mailbox activity: messages from {} arrive with your next request.",
        crate::session::turn_execution::bounded_path_list(authors)
    )
}

fn nudge_sentence(nudged_assignment_ids: &[String]) -> String {
    format!(
        " Sent the one allowed no-progress nudge to assignments [{}].",
        nudged_assignment_ids.join(", ")
    )
}

fn admission_fold_note(count: usize) -> String {
    format!(
        " Skipped {count} admission-only (accepted) event(s) without waking; admission is not progress."
    )
}

fn completion_fold_note(count: usize) -> String {
    format!(
        " Skipped {count} completion event(s) whose agent results were already delivered as messages."
    )
}

/// Admission, including a legacy follow-up's new attempt, is lifecycle
/// bookkeeping rather than progress (`ObservationKind::is_meaningful_progress`).
/// A page that lost events to retention still carries a deliverable signal.
fn is_admission_only(wake_read: &WakeRead) -> bool {
    wake_read.lost_to_retention_count == 0
        && !wake_read.updated_agents.is_empty()
        && wake_read
            .updated_agents
            .iter()
            .all(|event| event.reason == codex_agent_task_store::ObservationKind::Accepted)
}

/// A page of admission and completion bookkeeping for attempts whose terminal
/// result mail already reached this consumer (the completion forwarder
/// acknowledges the retained outcome only after delivery). The mail carries
/// the outcome and receipt pointer, so these events are not new progress. A
/// current attempt with pending required gates or a next action stays visible.
async fn is_delivered_completion_only(
    store: &codex_agent_task_store::LocalAgentTaskStore,
    wake_read: &WakeRead,
    hydrated: &HydratedAssignments,
    consuming_agent_path: &str,
) -> bool {
    use codex_agent_task_store::ObservationKind;
    if wake_read.lost_to_retention_count != 0 || wake_read.updated_agents.is_empty() {
        return false;
    }
    let mut delivered = HashMap::new();
    let mut any_completion = false;
    for event in &wake_read.updated_agents {
        match event.reason {
            ObservationKind::Accepted => continue,
            ObservationKind::HostCompletion
            | ObservationKind::Completed
            | ObservationKind::ReceiptSealed => {}
            _ => return false,
        }
        let Some(task) = hydrated.tasks.get(&event.assignment_id) else {
            return false;
        };
        if task.current_attempt.attempt_id == event.attempt_id
            && (!task.current_attempt.state.is_terminal()
                || has_pending_required_gates(task)
                || task.workspace_status.next_required_action.is_some())
        {
            return false;
        }
        let recipient_matches = match delivered.get(&event.attempt_id) {
            Some(matches) => *matches,
            None => {
                let matches = match store
                    .delivered_terminal_outcome_agent_path(event.attempt_id)
                    .await
                {
                    Ok(Some(agent_path)) => agent_path
                        .rsplit_once('/')
                        .is_some_and(|(parent, _)| parent == consuming_agent_path),
                    Ok(None) | Err(_) => false,
                };
                delivered.insert(event.attempt_id, matches);
                matches
            }
        };
        if !recipient_matches {
            return false;
        }
        any_completion = true;
    }
    any_completion
}

/// Bounded window for result mail whose completion events already committed.
const COMPLETION_MAIL_GRACE: Duration = Duration::from_millis(1_000);

/// Admission and completion bookkeeping where at least one completed attempt's
/// result mail to this consumer is still in flight (its retained terminal
/// outcome is unacknowledged) and every other completion was already delivered
/// here. Anything else, including pending gates or a next action, stays visible.
async fn is_undelivered_completion_only(
    store: &codex_agent_task_store::LocalAgentTaskStore,
    wake_read: &WakeRead,
    hydrated: &HydratedAssignments,
    consuming_agent_path: &str,
) -> bool {
    use codex_agent_task_store::ObservationKind;
    if wake_read.lost_to_retention_count != 0 || wake_read.updated_agents.is_empty() {
        return false;
    }
    let is_child = |agent_path: &str| {
        agent_path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| parent == consuming_agent_path)
    };
    let mut checked = HashMap::new();
    let mut any_in_flight = false;
    for event in &wake_read.updated_agents {
        match event.reason {
            ObservationKind::Accepted => continue,
            ObservationKind::HostCompletion
            | ObservationKind::Completed
            | ObservationKind::ReceiptSealed => {}
            _ => return false,
        }
        let Some(task) = hydrated.tasks.get(&event.assignment_id) else {
            return false;
        };
        if task.current_attempt.attempt_id == event.attempt_id
            && (!task.current_attempt.state.is_terminal()
                || has_pending_required_gates(task)
                || task.workspace_status.next_required_action.is_some())
        {
            return false;
        }
        let in_flight = match checked.get(&event.attempt_id) {
            Some(state) => *state,
            None => {
                let state = match store.undelivered_terminal_outcome_agent_path(event.attempt_id).await {
                    Ok(Some(agent_path)) if is_child(&agent_path) => Some(true),
                    Ok(None) => match store.delivered_terminal_outcome_agent_path(event.attempt_id).await {
                        Ok(Some(agent_path)) if is_child(&agent_path) => Some(false),
                        _ => None,
                    },
                    _ => None,
                };
                checked.insert(event.attempt_id, state);
                state
            }
        };
        match in_flight {
            Some(true) => any_in_flight = true,
            Some(false) => {}
            None => return false,
        }
    }
    any_in_flight
}

#[derive(Default)]
struct WaitReceivers {
    thread_ids: Vec<codex_protocol::ThreadId>,
    agents: Vec<codex_protocol::protocol::CollabAgentRef>,
    states: HashMap<codex_protocol::ThreadId, AgentStatus>,
    enrichment_incomplete: bool,
}

/// Bound optional receiver annotation, not the selected result or its paired
/// terminal publication. A read that returns after the cutoff is not evidence.
async fn observe_wait_receiver<T>(
    deadline: Option<Instant>,
    cancellation_token: &CancellationToken,
    read: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => None,
        _ = wait_until_deadline(deadline) => None,
        value = read => {
            (!cancellation_token.is_cancelled() && !deadline_elapsed(deadline)).then_some(value)
        }
    }
}

/// Agents whose durable deltas, selected completion outcomes/pending obligations,
/// or mailbox messages this wait reports, with their current runtime states.
async fn wait_receivers(
    session: &crate::session::session::Session,
    result: &WaitAgentResult,
    mailbox_authors: &[AgentPath],
    deadline: Option<Instant>,
    cancellation_token: &CancellationToken,
) -> WaitReceivers {
    let mut receivers = WaitReceivers::default();
    let agent_control = &session.services.agent_control;
    let coordinator = agent_control.task_coordinator();
    let mut thread_ids = Vec::new();
    let mut seen_threads = HashSet::new();
    let mut seen_assignments = BTreeSet::new();
    let completion_outcomes = result
        .completion
        .as_ref()
        .and_then(|completion| completion.get("outcomes"))
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten();
    let completion_pending = result
        .completion
        .as_ref()
        .and_then(|completion| completion.get("pending"))
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten();
    for delta in result.typed_deltas.iter().chain(completion_outcomes).chain(completion_pending) {
        let thread_id = if let Some(thread_id) = delta.get("thread_id").and_then(JsonValue::as_str)
        {
            codex_protocol::ThreadId::from_string(thread_id).ok()
        } else if let Some(assignment_id) = delta
            .get("assignment_id")
            .and_then(JsonValue::as_str)
            .and_then(|value| AssignmentId::parse(value).ok())
        {
            if !seen_assignments.insert(assignment_id) {
                continue;
            }
            match observe_wait_receiver(
                deadline,
                cancellation_token,
                coordinator.get_agent_task_binding(assignment_id),
            )
            .await
            {
                Some(Ok(binding)) => binding
                    .and_then(|binding| binding.thread_id)
                    .and_then(|value| codex_protocol::ThreadId::from_string(&value).ok()),
                Some(Err(_)) | None => {
                    receivers.enrichment_incomplete = true;
                    None
                }
            }
        } else {
            None
        };
        if let Some(thread_id) = thread_id
            && seen_threads.insert(thread_id)
        {
            thread_ids.push(thread_id);
        }
    }
    let enrichment_closed = || cancellation_token.is_cancelled() || deadline_elapsed(deadline);
    for author in mailbox_authors {
        if enrichment_closed() {
            receivers.enrichment_incomplete = true;
            break;
        }
        let thread_id = agent_control.get_agent_id_for_path(author);
        if enrichment_closed() {
            receivers.enrichment_incomplete = true;
            break;
        }
        if let Some(thread_id) = thread_id
            && seen_threads.insert(thread_id)
        {
            thread_ids.push(thread_id);
        }
    }
    for thread_id in thread_ids {
        let metadata = if enrichment_closed() {
            None
        } else {
            let metadata = agent_control.get_agent_metadata(thread_id);
            (!enrichment_closed()).then_some(metadata)
        };
        if metadata.is_none() {
            receivers.enrichment_incomplete = true;
        }
        let metadata = metadata.flatten().unwrap_or_default();
        receivers.agents.push(codex_protocol::protocol::CollabAgentRef {
            thread_id,
            agent_nickname: metadata.agent_nickname,
            agent_role: metadata.agent_role,
        });
        match observe_wait_receiver(deadline, cancellation_token, agent_control.get_status(thread_id))
            .await
        {
            Some(status) => {
                receivers.states.insert(thread_id, status);
            }
            None => receivers.enrichment_incomplete = true,
        }
        receivers.thread_ids.push(thread_id);
    }
    receivers
}

impl WaitAgentResult {
    fn from_outcome(
        outcome: WaitOutcome,
        cursor: Option<String>,
        typed_deltas: Vec<JsonValue>,
        truncated_count: u64,
        nudged_assignment_ids: Vec<String>,
    ) -> Self {
        let mut message = match outcome {
            WaitOutcome::MailboxActivity => MAILBOX_WAKE_MESSAGE,
            WaitOutcome::DeferredCompletion => {
                "A deferred MCP result is waiting in your next response."
            }
            WaitOutcome::DurableActivity => "Durable typed-task progress is available.",
            WaitOutcome::MaintenanceActivity => "Wait maintenance produced a state change.",
            WaitOutcome::Steered => "Wait interrupted by new input.",
            WaitOutcome::BoundaryElapsed => "Wait maintenance boundary elapsed.",
            WaitOutcome::TimedOut => "Wait timed out.",
        }
        .to_string();
        if !nudged_assignment_ids.is_empty() {
            message.push_str(&nudge_sentence(&nudged_assignment_ids));
        }
        Self {
            message,
            timed_out: outcome == WaitOutcome::TimedOut,
            completion: None,
            cursor,
            previous_delivery: None,
            typed_deltas,
            truncated_count,
            nudged_assignment_ids,
            deterministic_continuation_receipts: Vec::new(),
            authoritative_wait_signal: None,
            mailbox_wake: outcome == WaitOutcome::MailboxActivity,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AuthoritativeWaitState {
    assignment_id: String,
    attempt_id: String,
    state: AttemptState,
    epoch: u64,
    next_required_action: Option<String>,
    receipt_available: bool,
    has_pending_gates: bool,
    task_revision: String,
}

fn authoritative_wait_states(
    assignments: &HydratedAssignments,
) -> Option<Vec<AuthoritativeWaitState>> {
    if !assignments.failures.is_empty() {
        // Suppress automatic terminal delivery, not healthy sibling progress.
        return Some(Vec::new());
    }
    assignments
        .tasks
        .iter()
        .map(|(assignment_id, task)| {
            Some(authoritative_wait_state(
                task,
                assignments.revisions.get(assignment_id)?.clone(),
            ))
        })
        .collect()
}

fn authoritative_wait_state(task: &AgentTask, task_revision: String) -> AuthoritativeWaitState {
    AuthoritativeWaitState {
        assignment_id: task.assignment.assignment_id.to_string(),
        attempt_id: task.current_attempt.attempt_id.to_string(),
        state: task.current_attempt.state,
        epoch: task.workspace_status.epoch,
        next_required_action: task.workspace_status.next_required_action.clone(),
        receipt_available: task.receipt.is_some(),
        has_pending_gates: has_pending_required_gates(task),
        task_revision,
    }
}

fn authoritative_wait_signal(
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
    states: &[AuthoritativeWaitState],
    surfaceable_message: Option<&str>,
) -> Option<JsonValue> {
    if states.is_empty()
        || states
            .iter()
            .any(|state| state.state == AttemptState::Completed && state.has_pending_gates)
    {
        return None;
    }
    let disposition = if states
        .iter()
        .any(|state| state.state == AttemptState::NeedsMain)
        && states.iter().all(|state| {
            matches!(
                state.state,
                AttemptState::Completed
                    | AttemptState::Violated
                    | AttemptState::Abandoned
                    | AttemptState::NeedsMain
            )
        }) {
        "blocked"
    } else if states.iter().all(|state| {
        matches!(
            state.state,
            AttemptState::Completed | AttemptState::Violated | AttemptState::Abandoned
        )
    }) {
        "terminal"
    } else {
        return None;
    };
    let mut states = states.to_vec();
    states.sort_by(|left, right| {
        left.assignment_id
            .cmp(&right.assignment_id)
            .then_with(|| left.attempt_id.cmp(&right.attempt_id))
    });
    let snapshot = authoritative_wait_snapshot(root_session_id, consuming_agent_path, &states)?;
    let receipt_identity = sha256_text(
        &serde_json::to_string(
            &states
                .iter()
                .map(|state| {
                    json!({
                        "assignment_id": state.assignment_id,
                        "attempt_id": state.attempt_id,
                        "epoch": state.epoch,
                        "receipt_available": state.receipt_available,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .ok()?,
    );
    let mut proof = json!({
        "adapter": "multi_agent_v2",
        "disposition": disposition,
        "owner": snapshot.owner,
        "state_revision": snapshot.state_revision,
        "receipt_identity": receipt_identity,
        "assignment_ids": states.iter().map(|state| &state.assignment_id).collect::<Vec<_>>(),
    });
    if disposition == "terminal"
        && let Some(message) = surfaceable_message.filter(|message| !message.trim().is_empty())
    {
        proof["surfaceable_message"] = JsonValue::String(message.to_string());
    }
    Some(json!({ "authoritative_wait_owner_v1": proof }))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthoritativeWaitSnapshot {
    pub(crate) owner: String,
    pub(crate) state_revision: String,
}

fn authoritative_wait_snapshot(
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
    states: &[AuthoritativeWaitState],
) -> Option<AuthoritativeWaitSnapshot> {
    if states.is_empty() {
        return None;
    }
    let mut states = states.to_vec();
    states.sort_by(|left, right| {
        left.assignment_id
            .cmp(&right.assignment_id)
            .then_with(|| left.attempt_id.cmp(&right.attempt_id))
    });
    let owner_revision_state = states
        .iter()
        .map(|state| {
            json!({
                "assignment_id": state.assignment_id,
                "task_revision": state.task_revision,
            })
        })
        .collect::<Vec<_>>();
    Some(AuthoritativeWaitSnapshot {
        owner: sha256_text(&format!(
            "multi-agent-v2-wait\0{}\0{}",
            root_session_id.unwrap_or_default(),
            consuming_agent_path,
        )),
        state_revision: sha256_text(&serde_json::to_string(&owner_revision_state).ok()?),
    })
}

pub(crate) async fn inspect_authoritative_wait_snapshot(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    assignment_ids: &[String],
) -> Option<AuthoritativeWaitSnapshot> {
    if assignment_ids.is_empty() {
        return None;
    }
    let coordinator = session.services.agent_control.task_coordinator();
    let root_session_id = coordinator.root_session_id()?;
    let consuming_agent_path = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root)
        .to_string();
    let guarded_assignment_ids = assignment_ids
        .iter()
        .map(|assignment_id| AssignmentId::parse(assignment_id).ok())
        .collect::<Option<BTreeSet<_>>>()?;
    let store = coordinator.store()?;
    let assignments = hydrate_wait_owner_assignments(
        coordinator,
        Some(&store),
        Some(&root_session_id),
        &consuming_agent_path,
    )
    .await
    .ok()?;
    // The saved revision describes the complete owner set, not just the last
    // delivered deltas. Never discard new recovery children before comparing it.
    if !guarded_assignment_ids
        .iter()
        .all(|id| assignments.tasks.contains_key(id))
    {
        return None;
    }
    let states = authoritative_wait_states(&assignments)?;
    authoritative_wait_snapshot(Some(&root_session_id), &consuming_agent_path, &states)
}

async fn nudge_stalled_assignments(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    nudged: &mut Vec<String>,
) -> bool {
    let (Some(store), Some(root_session_id)) = (store, root_session_id) else {
        return false;
    };
    let coordinator = session.services.agent_control.task_coordinator();
    if let Err(error) = coordinator.recover_unstarted_assignments().await {
        tracing::warn!(%error, "failed to reconcile interrupted task launches");
    }
    let author = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root);
    let Ok(bindings) = store
        .list_agent_task_bindings(root_session_id.to_string(), None)
        .await
    else {
        return false;
    };
    let no_progress_before = chrono::Utc::now()
        - chrono::Duration::seconds(codex_agent_task_store::DEFAULT_WORKSPACE_LEASE_SECONDS);
    let mut fresh_nudge = false;
    for binding in bindings {
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        if !is_strict_agent_descendant(&author, &binding.agent_path) {
            continue;
        }
        let Some(thread_id) = binding
            .thread_id
            .as_deref()
            .and_then(|value| codex_protocol::ThreadId::from_string(value).ok())
        else {
            continue;
        };
        let status = session.services.agent_control.get_status(thread_id).await;
        if !runtime_status_allows_nonproductive_recovery(&status) {
            // Status watches can see terminal before post-dispatch retains it.
            // The coordinator fences this fallback behind live/durable custody.
            if let Ok(path) = AgentPath::try_from(binding.agent_path.as_str()) {
                match coordinator
                    .seal_missing_receipt_for_attempt(&path, thread_id, &status, binding.attempt_id)
                    .await
                {
                    Ok(Some(receipt)) => coordinator.maybe_emit_terminal_metrics(
                        receipt.assignment_id, &turn.session_telemetry,
                    ).await,
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "terminal receipt recovery remains pending"),
                }
            }
            continue;
        }
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        match coordinator.recover_stalled_binding(&binding, no_progress_before).await {
            Ok(Some(NonproductiveRecovery::Recovered { productivity, receipt })) => {
                coordinator.maybe_emit_terminal_metrics(
                    receipt.assignment_id, &turn.session_telemetry,
                ).await;
                if coordinator.binding_for_assignment(receipt.assignment_id)
                    .is_some_and(|current| current.attempt_id == receipt.attempt_id)
                {
                    let _ = session.services.agent_control.interrupt_agent(thread_id).await;
                }
                if productivity.cancelled_expired_operation_count > 0 {
                    turn.session_telemetry.counter(
                        "codex.multi_agent.bounded_operation",
                        i64::from(productivity.cancelled_expired_operation_count),
                        &[("outcome", "cancelled_at_deadline")],
                    );
                }
                turn.session_telemetry.counter(
                    "codex.multi_agent.nonproductive_recovery",
                    1,
                    &[("outcome", "abandoned")],
                );
                continue;
            }
            Ok(Some(NonproductiveRecovery::Suspended(productivity))) => {
                turn.session_telemetry.counter(
                    "codex.multi_agent.bounded_operation",
                    i64::from(productivity.active_owned_operation_count),
                    &[("outcome", "suspended_recovery")],
                );
                continue;
            }
            Ok(Some(NonproductiveRecovery::NotEligible)) => {}
            // Stale binding or terminal custody: do not fall through to a nudge.
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    %error,
                    assignment_id = %binding.assignment_id,
                    "failed to evaluate nonproductive typed assignment"
                );
                continue;
            }
        }
        // Finish any accepted recovery/nudge before observing input, but do
        // not admit a new mutation after the passive wait has been steered.
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        let assignment_id = binding.assignment_id.to_string();
        let owner_session = Arc::clone(session);
        let owner_store = Arc::clone(store);
        let owner_author = author.clone();
        // The tracker, not the passive wait, owns a reservation from the first
        // SQLite write through mailbox acknowledgement or exact cleanup.
        match session.terminal_tasks.spawn(async move {
            deliver_stalled_nudge(owner_session, owner_store, binding, thread_id, owner_author, no_progress_before).await
        }).await {
            Ok(true) => {
                fresh_nudge = true;
                if !nudged.contains(&assignment_id) {
                    nudged.push(assignment_id);
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, %assignment_id, "stalled-task nudge owner failed; admission is unconfirmed"),
        }
    }
    fresh_nudge
}

async fn deliver_stalled_nudge(
    session: Arc<crate::session::session::Session>,
    store: Arc<codex_agent_task_store::LocalAgentTaskStore>,
    binding: codex_agent_task_store::AgentTaskBinding,
    thread_id: codex_protocol::ThreadId,
    author: AgentPath,
    no_progress_before: chrono::DateTime<chrono::Utc>,
) -> bool {
    use codex_protocol::error::CodexErr;

    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let Ok(receiver) = control.ensure_agent_known(thread_id) else {
        return false;
    };
    let Some(receiver_path) = receiver.agent_path.filter(|path| {
        path.as_str() == binding.agent_path && is_strict_agent_descendant(&author, path.as_str())
    }) else {
        return false;
    };
    let reserved_at = chrono::Utc::now();
    let release = || async {
        for delay_ms in [0_u64, 100, 500, 2_000] {
            if delay_ms != 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if let Err(error) = store.release_stalled_nudge_owned(
                binding.assignment_id, binding.attempt_id, reserved_at,
            ).await {
                tracing::warn!(%error, assignment_id = %binding.assignment_id,
                    attempt_id = %binding.attempt_id, "failed to release an undelivered stalled-task nudge");
            } else {
                return;
            }
        }
    };
    match store.reserve_stalled_nudge_owned(
        binding.assignment_id, binding.attempt_id, no_progress_before, reserved_at,
    ).await {
        Ok(true) => {}
        Ok(false) => return false,
        Err(error) => {
            tracing::warn!(%error, attempt_id = %binding.attempt_id, "stalled nudge reservation is unconfirmed");
            release().await;
            return false;
        }
    }
    match coordinator.stalled_nudge_binding_is_current(&binding, reserved_at).await {
        Ok(true) => {}
        result => {
            if let Err(error) = result {
                tracing::warn!(%error, attempt_id = %binding.attempt_id, "failed to recheck stalled nudge binding");
            }
            release().await;
            return false;
        }
    }
    let communication = stalled_assignment_nudge(author, receiver_path);
    let context = AgentCommunicationContext::new(AgentCommunicationKind::Message, session.thread_id);
    match control.send_inter_agent_communication(thread_id, communication, context).await {
        Ok(_) => true,
        Err(CodexErr::InvalidRequest(_) | CodexErr::ThreadNotFound(_)
            | CodexErr::AgentLimitReached { .. } | CodexErr::ResumeParentNotLoaded(_)) => {
            // Known refusal: nothing reached the receiver's mailbox.
            release().await;
            false
        }
        Err(error) => {
            // Lost acknowledgement or a storage error can follow a durable
            // write. Keep the reservation, but do not count this as delivered.
            tracing::warn!(%error, attempt_id = %binding.attempt_id, "stalled nudge mailbox admission is unknown");
            false
        }
    }
}

fn stalled_assignment_nudge(author: AgentPath, recipient: AgentPath) -> InterAgentCommunication {
    communication_from_plaintext_message(
        author,
        recipient,
        "Coordination nudge: no durable progress has been observed. Continue the assigned work if possible; if blocked, finish with one final report naming the blocker. Do not send progress messages or restart a stale validation loop."
            .to_string(),
    )
}

fn runtime_status_allows_nonproductive_recovery(status: &AgentStatus) -> bool {
    matches!(status, AgentStatus::NotFound) || !is_final(status)
}

fn is_strict_agent_descendant(caller: &AgentPath, candidate: &str) -> bool {
    let mut prefix = caller.to_string();
    prefix.push('/');
    candidate.starts_with(&prefix)
}

impl ToolOutput for WaitAgentResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, "wait_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.authoritative_wait_signal.clone()
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata =
            crate::tools::handlers::multi_agents_common::tool_output_projection_metadata(
                self, true,
            )?;
        if let Some(receipt) = &self.previous_delivery {
            metadata.essential_inline["previous_delivery"] = receipt.clone();
        }
        Some(metadata)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, /*success*/ None, "wait_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, "wait_agent")
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.deterministic_continuation_receipts.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitOutcome {
    MailboxActivity,
    /// A deferred MCP result is queued for the next request.
    DeferredCompletion,
    DurableActivity,
    MaintenanceActivity,
    Steered,
    BoundaryElapsed,
    TimedOut,
}

fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

async fn wait_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) if Instant::now() < deadline => tokio::time::sleep_until(deadline).await,
        Some(_) => {}
        None => std::future::pending().await,
    }
}

fn earliest_deadline(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(std::cmp::min(first, second)),
        (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
        (None, None) => None,
    }
}

async fn read_wake_events(
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<WakeRead> {
    match (store, root_session_id) {
        (Some(store), Some(root_session_id)) => {
            store
                .read_wake_events(root_session_id.to_string(), cursor)
                .await
        }
        _ => Ok(WakeRead {
            status: WakeReadStatus::NoStream,
            reason: None,
            updated_agents: Vec::new(),
            latest_event_id: cursor,
            lost_to_retention_count: 0,
            remaining_count: 0,
            truncated_count: 0,
            timed_out: false,
        }),
    }
}

async fn wait_wake_events(
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<WakeRead> {
    match (store, root_session_id) {
        (Some(store), Some(root_session_id)) => {
            store
                .wait_for_wake_events(root_session_id.to_string(), cursor)
                .await
        }
        _ => std::future::pending().await,
    }
}

// The explicit input, deadline, durable-store, and cursor owners document
// every wake source participating in this private wait state machine.
async fn wait_for_activity(
    input: &mut AgentWaitInput<'_>,
    deadline: Option<Instant>,
    maintenance_deadline: Option<Instant>,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<(WaitOutcome, WakeRead)> {
    let timed_out = || Ok((WaitOutcome::TimedOut, input_only_read(cursor)));
    let activity = if deadline.is_some() {
        tokio::select! {
            biased;
            _ = wait_until_deadline(deadline) => return timed_out(),
            activity = input.current() => activity,
        }
    } else {
        input.current().await
    };
    if let Some(outcome) = activity {
        return Ok((outcome, input_only_read(cursor)));
    }
    if !deadline_elapsed(maintenance_deadline) {
        tokio::select! {
            biased;
            outcome = input.next() => return Ok((outcome, input_only_read(cursor))),
            _ = wait_until_deadline(deadline) => return timed_out(),
            durable = wait_wake_events(store, root_session_id, cursor) => {
                return Ok((WaitOutcome::DurableActivity, durable?));
            },
            _ = wait_until_deadline(maintenance_deadline) => {},
        }
    }
    // Maintenance may sample the stream. The caller's absolute deadline may
    // not: a final read or hydration could block beyond it.
    tokio::select! {
        biased;
        outcome = input.next() => Ok((outcome, input_only_read(cursor))),
        _ = wait_until_deadline(deadline) => timed_out(),
        current = read_wake_events(store, root_session_id, cursor) => {
            let current = current?;
            Ok(if current.updated_agents.is_empty() {
                (WaitOutcome::BoundaryElapsed, current)
            } else {
                (WaitOutcome::DurableActivity, current)
            })
        },
    }
}
