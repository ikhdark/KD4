mod review;

use super::*;
use codex_analytics::TurnCodexErrorFact;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::ModelVerificationEvent;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::TurnModerationMetadataEvent;

pub(super) struct PreparedEventDispatch {
    terminal_source: Option<EventMsg>,
}

impl PreparedEventDispatch {
    fn new(source: &EventMsg) -> Self {
        let terminal_source =
            matches!(source, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
                .then(|| source.clone());
        Self {
            terminal_source,
        }
    }
}

impl Session {
    /// Record a terminal CodexErr before the app-server completion notification is reduced.
    pub(crate) fn track_turn_codex_error(&self, turn_context: &TurnContext, error: &CodexErr) {
        self.services
            .analytics_events_client
            .track_turn_codex_error(TurnCodexErrorFact::from_codex_err(
                self.thread_id.to_string(),
                turn_context.sub_id.clone(),
                error,
            ));
    }

    /// Persist the event to rollout and send it to clients.
    pub(crate) fn send_event<'a>(
        &'a self,
        turn_context: &'a TurnContext,
        msg: EventMsg,
    ) -> impl std::future::Future<Output = ()> + 'a {
        // Event persistence has a large state machine. Return heap storage so
        // every caller does not reserve construction and await copies for each
        // event in its polling frame. All work remains on the caller's task.
        Box::pin(async move {
            let post_dispatch = self
                .send_event_before_post_dispatch(turn_context, msg, true, None)
                .await;
            self.finish_prepared_event_dispatch(turn_context, post_dispatch)
                .await;
        })
    }

    /// Publish the original terminal outcome once, retaining its actual live-delivery receipt.
    /// Parent notification is a separate finalizer phase so recovery can finish it independently.
    pub(crate) async fn publish_terminal_event(
        &self,
        turn_context: &TurnContext,
        msg: EventMsg,
        published: &mut Option<EventMsg>,
        dispatch_source: &mut Option<EventMsg>,
        recovering_publication: bool,
    ) -> EventMsg {
        self.publish_terminal_event_with_barrier(
            turn_context,
            msg,
            published,
            dispatch_source,
            recovering_publication,
            async || self.flush_rollout_durable().await,
        )
        .await
    }

    #[expect(
        clippy::expect_used,
        reason = "Terminal dispatch retains its original source"
    )]
    pub(crate) async fn publish_terminal_event_with_barrier(
        &self,
        turn_context: &TurnContext,
        msg: EventMsg,
        published: &mut Option<EventMsg>,
        dispatch_source: &mut Option<EventMsg>,
        recovering_publication: bool,
        durable_barrier: impl AsyncFnOnce() -> std::io::Result<()>,
    ) -> EventMsg {
        if let Some(event) = published.as_ref() {
            return event.clone();
        }
        if let Some(event) = dispatch_source.as_ref() {
            // An earlier offer reached the channel boundary. Its stable
            // history decision and diagnostic amendments must not be redone.
            let event = event.clone();
            self.send_event_before_post_dispatch(turn_context, event.clone(), false, Some(published))
                .await;
            return event;
        }
        debug_assert!(matches!(
            &msg,
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)
        ));
        // An append can have succeeded before a panic prevented live delivery. Reuse that
        // accepted outcome and do not append a contradictory recovery terminal after it.
        let (mut msg, persist, mut persistence_error) = if recovering_publication {
            let live_thread = self.live_thread();
            match tokio::time::timeout(
                Duration::from_secs(5),
                live_thread.terminal_event(&turn_context.sub_id, false),
            )
            .await
            {
                Ok(Ok(Some(event))) => (event, false, None),
                Ok(Ok(None)) => (msg, true, None),
                Ok(Err(error)) => {
                    warn!(target: "codex_core::session",
                        "terminal persistence is ambiguous; suppressing another append: {error:#}"
                    );
                    (
                        msg,
                        false,
                        Some(format!("terminal append could not be confirmed ({error})")),
                    )
                }
                Err(_) => (
                    msg,
                    false,
                    Some(
                        "terminal append recovery timed out; no duplicate was appended".to_string(),
                    ),
                ),
            }
        } else {
            (msg, true, None)
        };
        // Native accepted-tool events were captured at their owners, on the
        // process clock. Close/export that inventory before the same ordered
        // terminal append; never synthesize unsupported AS capabilities.
        if persist {
            let timing = match &mut msg {
                EventMsg::TurnComplete(event) => event.timing.as_mut().map(|timing| {
                    let outcome = if event.error.is_some() { "failed" } else { "completed" };
                    (timing, outcome)
                }),
                EventMsg::TurnAborted(event) => event.timing.as_mut().map(|timing| (timing, "cancelled")),
                _ => None,
            };
            if let Some((timing, outcome)) = timing {
                let summary = review::snapshot(timing, outcome, &turn_context.sub_id);
                let evidence = timing.measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion":1}));
                if evidence.is_object() {
                    evidence["turnReview"] = summary;
                    evidence["causalIdentity"] = serde_json::json!({"session":self.thread_id.to_string(), "turn":turn_context.sub_id});
                    if let Some(trace) = turn_context.turn_timing_state.close_native_app_server_trace(
                        &self.thread_id.to_string(), &turn_context.sub_id, outcome) {
                        evidence["appServerTrace"] = trace;
                    }
                }
            }
        }
        use codex_protocol::timing::observations::{self, CoreTerminalOutcome, TerminalPhase, TerminalSpan};

        // Runner cohort metadata is qualified by the operational terminal, not
        // by plan completion or a fabricated success at snapshot time.
        match &mut msg {
            EventMsg::TurnComplete(event) => {
                turn_context.turn_timing_state.observe_core_terminal(
                    &turn_context.sub_id,
                    if event.error.is_some() {
                        CoreTerminalOutcome::Failed
                    } else {
                        CoreTerminalOutcome::Success
                    },
                    persist,
                );
                if let Some(execution) = event.timing.as_mut()
                    .and_then(|timing| timing.performance_observations.as_mut())
                    .and_then(|packet| packet.get_mut("execution"))
                    .filter(|execution| execution.is_object()) {
                    execution["outcome"] = serde_json::json!(if event.error.is_some() { "failed" } else { "success" });
                }
            }
            EventMsg::TurnAborted(event) => {
                turn_context.turn_timing_state.observe_core_terminal(
                    &turn_context.sub_id,
                    CoreTerminalOutcome::Cancelled(event.reason.clone()),
                    persist,
                );
                if let Some(execution) = event.timing.as_mut()
                    .and_then(|timing| timing.performance_observations.as_mut())
                    .and_then(|packet| packet.get_mut("execution"))
                    .filter(|execution| execution.is_object()) {
                    execution["outcome"] = serde_json::json!("cancelled");
                }
            }
            _ => {}
        }
        // Stage the canonical terminal before the stable-storage barrier. Live
        // consumers may stop as soon as they see this event, so its persistence
        // outcome must already be known (or explicitly uncertain) at delivery.
        let live_thread = self.live_thread();
        if live_thread.should_persist_event(&msg) {
            // A blocked recorder must not strand interruption or successor
            // admission. Timeout means unknown, not a successful durable write;
            // a queued recorder operation may still finish after this waiter.
            let thread_id = observations::terminal_enabled().then(|| self.thread_id.to_string());
            let start_phase = |phase| {
                let thread_id = thread_id.as_deref()?;
                TerminalSpan::start(phase, thread_id, &turn_context.sub_id)
            };
            match tokio::time::timeout(Duration::from_secs(5), async {
                if persist {
                    let append = start_phase(TerminalPhase::RolloutAppend);
                    let result = self
                        .persist_rollout_items_ordered(&[RolloutItem::EventMsg(msg.clone())])
                        .await;
                    if let Some(append) = append {
                        append.finish(result.is_ok());
                    }
                    result?;
                }
                let barrier = start_phase(TerminalPhase::RolloutBarrier);
                let result = durable_barrier().await;
                if let Some(barrier) = barrier {
                    barrier.finish(result.is_ok());
                }
                result
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    persistence_error.get_or_insert_with(|| format!("terminal record ({error})"));
                }
                Err(_) => {
                    persistence_error.get_or_insert_with(|| {
                        "terminal durability was not acknowledged within 5 seconds".to_string()
                    });
                }
            }
        }
        if let Some(error) = persistence_error {
            let warning = crate::tasks::unsaved_turn_record_warning(&turn_context.sub_id, &error);
            warn!(target: "codex_core::session", turn_id = %turn_context.sub_id, "{warning}");
            let timing = match &mut msg {
                EventMsg::TurnComplete(event) => &mut event.timing,
                EventMsg::TurnAborted(event) => &mut event.timing,
                _ => unreachable!("terminal publication only accepts terminal events"),
            };
            let assessment = timing
                .get_or_insert_with(Default::default)
                .completion_assessment
                .get_or_insert_with(Default::default);
            let already_reported = assessment
                .verification_gaps
                .iter()
                .any(|gap| gap.contains("not durably saved"));
            if !assessment.verification_gaps.contains(&warning) {
                assessment.verification_gaps.push(warning.clone());
            }
            // Legacy clients still receive their diagnostic before terminal;
            // required terminal metadata survives optional-notification loss.
            if !already_reported {
                // Do not re-enter the failed/stalled recorder just to report
                // its failure. The required terminal carries the same caveat.
                self.deliver_event_raw_with_receipt(
                    Event {
                        id: turn_context.sub_id.clone(),
                        msg: EventMsg::Warning(WarningEvent { message: warning }),
                    },
                    None,
                )
                .await;
            }
        }
        // Channel acceptance is a separate receipt. Even if the channel
        // refuses the event, post-dispatch owns this exact, annotated payload.
        *dispatch_source = Some(msg.clone());
        let post_dispatch = self
            .send_event_before_post_dispatch(turn_context, msg, false, Some(published))
            .await;
        post_dispatch
            .terminal_source
            .expect("terminal publication retains its original outcome")
    }

    pub(crate) async fn finish_terminal_event_dispatch(
        &self,
        turn_context: &TurnContext,
        event: &EventMsg,
    ) -> bool {
        self.finish_prepared_event_dispatch(
            turn_context,
            PreparedEventDispatch::new(event),
        )
        .await
    }

    pub(super) async fn send_event_before_post_dispatch(
        &self,
        turn_context: &TurnContext,
        msg: EventMsg,
        persist: bool,
        publication_receipt: Option<&mut Option<EventMsg>>,
    ) -> PreparedEventDispatch {
        let visible_candidate = match &msg {
            EventMsg::AgentMessageContentDelta(event) => !event.delta.is_empty(),
            EventMsg::ReasoningContentDelta(event) => !event.delta.is_empty(),
            EventMsg::ReasoningRawContentDelta(event) => self.show_raw_agent_reasoning() && !event.delta.is_empty(),
            EventMsg::ItemStarted(event) => match &event.item {
                codex_protocol::items::TurnItem::AgentMessage(message) => message.content.iter().any(|part| match part {
                    codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
                }),
                codex_protocol::items::TurnItem::Reasoning(reasoning) => reasoning.summary_text.iter().any(|text| !text.is_empty()),
                _ => false,
            },
            EventMsg::ItemCompleted(event) => match &event.item {
                codex_protocol::items::TurnItem::AgentMessage(message) => message.content.iter().any(|part| match part {
                    codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
                }),
                codex_protocol::items::TurnItem::Reasoning(reasoning) => reasoning.summary_text.iter().any(|text| !text.is_empty()),
                _ => false,
            },
            _ => false,
        };
        let post_dispatch = PreparedEventDispatch::new(&msg);
        self.stage_terminal_dispatch_status(turn_context, &msg, post_dispatch.terminal_source.is_some())
            .await;
        let event = Event {
            id: turn_context.sub_id.clone(),
            msg,
        };
        if visible_candidate {
            let mut local_receipt = None;
            let receipt = publication_receipt.unwrap_or(&mut local_receipt);
            self.send_event_raw_with_receipt(event, persist, Some(&mut *receipt), Some(turn_context)).await;
            if let Some(published) = receipt.as_ref() {
                turn_context.record_first_visible_publication();
                turn_context.turn_timing_state.record_assistant_text_publication(published);
            }
        } else {
            self.send_event_raw_with_receipt(event, persist, publication_receipt, Some(turn_context)).await;
        }
        post_dispatch
    }

    pub(super) async fn stage_terminal_dispatch_status(
        &self,
        turn_context: &TurnContext,
        msg: &EventMsg,
        is_terminal: bool,
    ) {
        if (is_terminal
                || matches!(msg, EventMsg::Error(error) if error.affects_turn_status()))
            && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
        {
            // Status becomes observable during live delivery, before the
            // post-dispatch owner can write the pending terminal row.
            self.services.agent_control.task_coordinator()
                .begin_terminal_dispatch(binding, &turn_context.sub_id);
        }
        if let EventMsg::Error(error) = msg
            && error.affects_turn_status()
        {
            turn_context
                .terminal_error
                .lock()
                .await
                .replace(error.clone());
        }
    }

    pub(super) async fn finish_prepared_event_dispatch(
        &self,
        turn_context: &TurnContext,
        post_dispatch: PreparedEventDispatch,
    ) -> bool {
        match post_dispatch.terminal_source.as_ref() {
            Some(terminal_source) => {
                self.maybe_notify_parent_of_terminal_turn(turn_context, terminal_source).await
            }
            None => true,
        }
    }

    /// The finalizer already carries the same warning as a terminal gap.
    /// Retain normal append-before-live ordering when the recorder is ready,
    /// but do not wait indefinitely to report that a record was not saved.
    pub(crate) async fn send_terminal_record_warning(&self, turn_id: &str, message: String) {
        self.send_terminal_diagnostic(turn_id, EventMsg::Warning(WarningEvent { message }))
            .await;
    }

    pub(crate) async fn send_terminal_worker_error(
        &self,
        turn_context: &TurnContext,
        error: ErrorEvent,
    ) -> bool {
        let msg = EventMsg::Error(error);
        self.stage_terminal_dispatch_status(turn_context, &msg, false).await;
        self.send_terminal_diagnostic(&turn_context.sub_id, msg).await
    }

    /// Report whether ordered append was confirmed or not required, not durability.
    async fn send_terminal_diagnostic(&self, turn_id: &str, msg: EventMsg) -> bool {
        let mut append_confirmed = true;
        if self.live_thread().should_persist_event(&msg) {
            match tokio::time::timeout(
                Duration::from_secs(5),
                self.append_dispatch_diagnostic(turn_id, &msg, None, Some(turn_id)),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    append_confirmed = false;
                    warn!(target: "codex_core::session", %turn_id, %error, "failed to append terminal diagnostic");
                }
                Err(_) => {
                    append_confirmed = false;
                    warn!(target: "codex_core::session", %turn_id, "terminal diagnostic append was not confirmed");
                }
            }
            // A timed-out observation does not revoke an admitted append. There
            // is no retry or late live delivery from the recorder path.
        }
        self.deliver_event_raw(Event { id: turn_id.to_owned(), msg }).await;
        append_confirmed
    }

    pub(super) async fn send_response_diagnostic(
        &self,
        turn_context: &TurnContext,
        msg: EventMsg,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) {
        if let Err(error) = self
            .append_dispatch_diagnostic(
                &turn_context.sub_id,
                &msg,
                attempt.map(|identity| identity.physical_attempt_id.as_str()),
                Some(&turn_context.sub_id),
            )
            .await
        {
            error!(target: "codex_core::session", "failed to queue response diagnostic: {error:#}");
        }
        let post_dispatch = self
            .send_event_before_post_dispatch(turn_context, msg, false, None)
            .await;
        self.finish_prepared_event_dispatch(turn_context, post_dispatch)
            .await;
    }

    pub(super) async fn maybe_warn_on_server_model_mismatch(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        server_model: String,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) -> bool {
        let requested_model = &turn_context.model_info.slug;
        if server_model.eq_ignore_ascii_case(requested_model) {
            info!(target: "codex_core::session", "server reported model {server_model} (matches requested model)");
            return false;
        }

        // A model name alone does not establish a reroute or its cause: the
        // provider may be reporting a canonical name for the requested alias.
        warn!(target: "codex_core::session", "server reported model {server_model} while requested model was {requested_model}");
        self.send_response_diagnostic(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!(
                    "The server reported model {server_model} for a request for {requested_model}."
                ),
            }),
            attempt,
        )
        .await;
        true
    }

    pub(crate) async fn emit_model_verification(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        verifications: Vec<ModelVerification>,
        attempt: Option<&crate::client_common::ResponseAttemptIdentity>,
    ) {
        self.send_response_diagnostic(
            turn_context,
            EventMsg::ModelVerification(ModelVerificationEvent { verifications }),
            attempt,
        )
        .await;
    }

    pub(crate) async fn emit_turn_moderation_metadata(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        metadata: TurnModerationMetadataEvent,
    ) {
        self.send_event(turn_context, EventMsg::TurnModerationMetadata(metadata))
            .await;
    }

    pub(crate) async fn notify_stream_error(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
        codex_error: CodexErr,
    ) {
        // This event announces an active retry, not a terminal failure. Keep
        // model-switch advice for the final error after recovery is exhausted.
        let additional_details = if matches!(&codex_error, CodexErr::ServerOverloaded { .. }) {
            "Selected model is temporarily at capacity. Retrying automatically; your turn is still active."
                .to_string()
        } else {
            // Provider/transport Display values can contain URLs, echoed headers
            // or credentials. Retry diagnostics retain only the typed cause.
            format!("Retry trigger: {:?}. Provider details redacted.", crate::responses_retry::retry_trigger(&codex_error))
        };
        let codex_error_info = CodexErrorInfo::ResponseStreamDisconnected {
            http_status_code: codex_error.http_status_code_value(),
        };
        let event = EventMsg::StreamError(StreamErrorEvent {
            message: message.into(),
            codex_error_info: Some(codex_error_info),
            additional_details: Some(additional_details),
        });
        self.send_event(turn_context, event).await;
    }

    fn show_raw_agent_reasoning(&self) -> bool {
        self.services.show_raw_agent_reasoning
    }
}
