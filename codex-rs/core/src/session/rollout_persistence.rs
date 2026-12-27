use super::*;

pub(super) mod checkpoint_coverage;
mod resumed_prompt;

pub(super) const PERSISTENCE_UNCONFIRMED: &str = "session persistence unconfirmed";
const REPLAY_CAPTURE_TASK_FAILED: &str = "context replay capture task failed";

impl Session {
    /// Flush rollout writes and return the final durability-barrier result.
    #[instrument(target = "codex_core::session", name = "session.flush_rollout", level = "trace", skip_all)]
    pub(crate) async fn flush_rollout(&self) -> std::io::Result<()> {
        self.flush_rollout_with_durability(/*durable*/ false).await
    }

    pub(crate) fn shutdown_observation(&self) -> Option<ShutdownObservation> {
        self.shutdown_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn retirement_result(&self) -> Option<Result<(), String>> {
        self.persistence_retirement_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn check_retirement_durability(&self) -> Result<(), String> {
        let outcome = self.rollout_durability_error.try_lock()
            .map_err(|_| "session durable barrier remains pending".to_string())?;
        match outcome.as_ref() {
            Some(error) => Err(format!("{PERSISTENCE_UNCONFIRMED}: {error}")),
            None => Ok(()),
        }
    }

    /// [`Self::flush_rollout`] plus a stable-storage barrier for the rollout itself, so a
    /// terminal turn record survives an operating-system crash. Used once per turn.
    #[instrument(target = "codex_core::session", name = "session.flush_rollout_durable", level = "trace", skip_all)]
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The held receipt is the pending-barrier witness that shutdown try-locks and keeps newer failures from being erased"
    )]
    pub(super) async fn flush_rollout_durable(&self) -> std::io::Result<Option<String>> {
        // Serialize the barrier and its receipt together. An older successful
        // waiter must never erase a newer failure after releasing the store lock.
        // Order: receipt -> existing artifact/store locks; shutdown only try-locks.
        let mut outcome = self.rollout_durability_error.lock().await;
        let result = async {
            self.prepare_rollout_flush().await?;
            let settlement = self.live_thread().flush_durable_with_metadata_result().await
                .map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>(settlement.err().map(|error| error.to_string()))
        }.await;
        *outcome = match &result {
            Ok(Some(error)) => Some(format!("rollout metadata settlement failed: {error}")),
            Ok(None) => None,
            Err(error) => Some(error.to_string()),
        };
        result
    }

    pub(super) async fn persist_startup_diagnostics(&self) -> std::io::Result<()> {
        let _writer = self.startup_diagnostics_writer.acquire().await.map_err(std::io::Error::other)?;
        let progress_slot = || self.persisted_startup_diagnostics.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let progress = *progress_slot();
        let observations = self.startup_timing.diagnostics_since(progress.0);
        let runtime_journal = (!progress.1)
            .then(codex_protocol::timing::observations::journal_identity)
            .flatten()
            .map(|identity| serde_json::json!({
                "format": "runtime-observations-jsonl",
                "pid": identity.pid,
                "clock_id": identity.clock_id,
                "lookup_root": if identity.home_relative { "runtime/observations" } else { "external" },
                "scope": self.thread_id,
            }));
        if observations.is_empty() && runtime_journal.is_none() {
            return Ok(());
        }
        let count = observations.len();
        let journal_linked = runtime_journal.is_some();
        let observations = observations.into_iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(std::io::Error::other)?;
        self.persist_rollout_items_ordered(&[RolloutItem::SessionDiagnostics(
            codex_protocol::protocol::SessionDiagnosticsItem {
                schema_version: 1,
                thread_id: self.thread_id,
                startup_id: self.startup_diagnostics_id,
                first_observation_index: progress.0,
                observations,
                runtime_journal,
            },
        )]).await?;
        let mut progress = progress_slot();
        progress.0 += count;
        progress.1 |= journal_linked;
        Ok(())
    }

    pub(super) async fn flush_rollout_with_durability(&self, durable: bool) -> std::io::Result<()> {
        self.prepare_rollout_flush().await?;
        let live_thread = self.live_thread();
        if durable {
            live_thread.flush_durable().await
        } else {
            live_thread.flush().await
        }
        .map_err(std::io::Error::other)
    }

    async fn prepare_rollout_flush(&self) -> std::io::Result<()> {
        self.persist_startup_diagnostics().await?;
        crate::tools::command_output_artifact::sync_tool_output_artifacts(
            self.codex_home().await.as_path(),
            &self.thread_id.to_string(),
        ).await
    }


    /// Keep accepted tool commits ahead of turn terminalization even if their
    /// caller disappears before cooperative cancellation finishes.
    pub(crate) fn retain_tool_dispatch_commit(self: &Arc<Self>) -> DurableHistoryCommitInFlight {
        DurableHistoryCommitInFlight::begin(self)
    }

    pub(crate) async fn wait_for_ordered_history_commits(&self) {
        loop {
            let changed = self.durable_history_commits_changed.notified();
            if self
                .durable_history_commits_in_flight
                .load(Ordering::Acquire)
                == 0
            {
                break;
            }
            changed.await;
        }
    }

    /// Wait for every cancellation-shielded history append accepted before terminalization, then
    /// flush that complete prefix and attest its queued tool results.
    pub(crate) async fn flush_rollout_after_ordered_commits(
        &self,
        turn_context: &TurnContext,
    ) -> std::io::Result<()> {
        self.wait_for_ordered_history_commits().await;
        let executions = turn_context
            .turn_timing_state
            .queued_tool_result_executions();
        if let Err(error) = self.flush_rollout().await {
            turn_context
                .turn_timing_state
                .record_tool_result_persistence_barrier_failed();
            return Err(error);
        }
        turn_context
            .turn_timing_state
            .record_tool_result_executions_persisted(&executions);
        Ok(())
    }

    pub(crate) async fn try_ensure_rollout_materialized(&self) -> std::io::Result<()> {
        self.live_thread().persist().await.map_err(std::io::Error::other)?;
        Ok(())
    }

    pub(crate) async fn ensure_rollout_materialized(&self) {
        if let Err(e) = self.try_ensure_rollout_materialized().await {
            warn!(target: "codex_core::session", "failed to materialize thread persistence: {e}");
        }
    }

    #[tracing::instrument(target = "codex_core::session", level = "trace", skip_all, fields(item_count = items.len()))]
    pub(crate) async fn persist_rollout_items(&self, items: &[RolloutItem]) {
        let live_thread = self.live_thread();
        // Batch ordinary turn records behind the terminal durability barrier. This preserves
        // stream order while preventing each event from forcing disk work onto the next
        // request-preparation path.
        let result = live_thread.append_items_ordered(items).await;
        if let Err(e) = result {
            error!(target: "codex_core::session", "failed to record rollout items: {e:#}");
        }
    }

    /// Append one machine-readable diagnostic row. Readers key on `kind`.
    pub(crate) async fn record_diagnostic(&self, kind: &'static str, data: serde_json::Value) {
        self.persist_rollout_items(&[self.diagnostic_item(kind, data)]).await;
    }

    pub(crate) fn diagnostic_item(&self, kind: &'static str, data: serde_json::Value) -> RolloutItem {
        RolloutItem::SessionDiagnostics(
            codex_protocol::protocol::SessionDiagnosticsItem {
                schema_version: 1,
                thread_id: self.thread_id,
                startup_id: Uuid::new_v4(),
                first_observation_index: 0,
                observations: vec![serde_json::json!({"kind": kind, "data": data})],
                runtime_journal: None,
            },
        )
    }

    /// Names the harness-authored steering just recorded in this turn: the row
    /// follows the `record` it names (`developer_message`, `error` or `warning`).
    pub(crate) async fn note_steering(
        &self,
        turn_context: &TurnContext,
        record: &'static str,
        kind: &'static str,
    ) {
        turn_context.turn_timing_state.record_steering_notice(kind);
        self.record_diagnostic("steering", serde_json::json!({
            "turn_id": turn_context.sub_id, "record": record, "steering_kind": kind,
        })).await;
    }

    /// Append rollout items and wait for the configured persistence barrier. Unlike the
    /// best-effort event path, a failed writer must fail closed.
    pub(crate) async fn persist_rollout_items_durable(
        &self,
        items: &[RolloutItem],
    ) -> std::io::Result<()> {
        self.persist_rollout_items_with_metadata_result(items).await?
    }

    /// Separate the rollout write outcome from the subsequent metadata settlement.
    pub(super) async fn persist_rollout_items_with_metadata_result(
        &self,
        items: &[RolloutItem],
    ) -> std::io::Result<std::io::Result<()>> {
        self.persist_rollout_items_ordered(items).await?;
        // Settings persistence may hold the session-state lock. Flush this
        // event's writer directly; the terminal barrier syncs tool artifacts.
        self.live_thread()
            .flush_with_metadata_result()
            .await
            .map(|metadata_result| metadata_result.map_err(std::io::Error::other))
            .map_err(std::io::Error::other)
    }

    /// Append items before acknowledging stable-storage publication to the caller.
    /// Unlike the settings path this waits for the writer's durable barrier.
    pub(crate) async fn persist_rollout_items_then_sync(
        &self,
        items: &[RolloutItem],
    ) -> std::io::Result<()> {
        self.persist_rollout_items_ordered(items).await?;
        self.live_thread()
            .flush_durable()
            .await
            .map_err(std::io::Error::other)?;
        Ok(())
    }

    pub(super) async fn record_completed_reasoning_generation(
        &self,
        generation: &crate::tool_history::ModelGenerationId,
        sent: crate::context_manager::SamplingHistoryExtent,
    ) {
        let Ok(_permit) = self.durable_history_commit_gate.acquire().await else {
            return;
        };
        let record = self.state.lock().await.history.completed_reasoning_generation(generation, sent);
        if let Some(record) = record {
            if let Err(error) = self
                .persist_rollout_items_ordered(&[RolloutItem::ReasoningGeneration(record.clone())])
                .await
            {
                warn!(target: "codex_core::session", %error, "could not retain completed reasoning generation");
                return;
            }
            self.state.lock().await.history.note_reasoning_generation(record);
        }
    }

    /// Append rollout items through the authoritative writer without forcing an fsync-style
    /// barrier. The terminal finalizer owns the single durability barrier for the turn.
    pub(crate) async fn persist_rollout_items_ordered(
        &self,
        items: &[RolloutItem],
    ) -> std::io::Result<()> {
        let live_thread = self.live_thread();
        live_thread
            .append_items_ordered(items)
            .await
            .map_err(std::io::Error::other)?;
        Ok(())
    }

    /// Install before preconnect. The client holds only a weak session until
    /// it hands off a capture; a dispatched capture outlives its receipt waiter.
    pub(super) fn install_retained_request_capture(self: &Arc<Self>) {
        let capture_session = Arc::downgrade(self);
        self.services.model_client.set_retained_request_capture(Arc::new(move |capture| {
            use codex_model_client::client::RetainedRequestEvidence;

            let session = capture_session.upgrade();
            if matches!(&capture, RetainedRequestEvidence::Full(capture) if capture.dispatch_overlapped)
                && let Some(session) = session.as_ref()
            {
                // Register synchronously before the model client can dispatch or drop
                // its receipt. Only the publication gate authorizes the prepared
                // body; shutdown waits for these owners before retiring the writer.
                if let RetainedRequestEvidence::Full(body) = &capture
                    && let Some((slot, _)) = &body.dispatch_witness
                    && let Some(snapshot) = &body.replay_snapshot
                    && let Some(election) = checkpoint_coverage::election(session, &snapshot.canonical_history)
                {
                    let _ = slot.set(election);
                }
                let owner = Arc::clone(session);
                let task = session.request_capture_tasks.spawn(async move {
                    owner.retain_context_replay_capture(capture).await
                });
                return Box::pin(async move {
                    task.await.map_err(|error| {
                        CodexErr::Fatal(format!("{REPLAY_CAPTURE_TASK_FAILED}: {error}"))
                    })?
                });
            }
            Box::pin(async move {
                let session = session.ok_or(CodexErr::TurnAborted)?;
                session.retain_context_replay_capture(capture).await
            })
        }));
    }

    pub(super) async fn retain_context_replay_capture(
        self: &Arc<Self>,
        evidence: codex_model_client::client::RetainedRequestEvidence,
    ) -> CodexResult<()> {
        // A session cannot consume a response past a failed capture/flush. A capture of
        // an immutable prepared snapshot overlaps dispatch; the model client
        // joins it before the attempt's first response event and turns its
        // failure into this non-retryable error. A live-history capture still
        // completes before dispatch so its snapshot basis cannot move.
        use codex_model_client::client::RetainedRequestEvidence;
        let mut capture = match evidence {
            RetainedRequestEvidence::PreSendMarker { identity, model } => {
                // This record must commit before transport and before the full body is appended.
                let marker = RolloutItem::ContextReplay {
                    version: 1,
                    turn_id: identity.turn_id,
                    sampling_request_id: identity.attempt.sampling_request_id,
                    physical_attempt_id: identity.attempt.physical_attempt_id,
                    capture: serde_json::json!({
                        "schema_version":1,
                        "thread_id":self.thread_id.to_string(),
                        "transport":"responses_websocket",
                        "selected_representation":identity.selected_representation,
                        "has_sampling_boundary":identity.has_sampling_boundary,
                        "marker":"pre_send_marker_v1",
                        "model":model,
                        "stage":"pre_send_marker_v1; durable before transport; the full capture follows concurrently and its failure stays fatal"
                    }).into(),
                };
                return self.persist_rollout_items_then_sync(&[marker]).await
                    .map_err(|error| CodexErr::Fatal(format!("context replay pre-send marker failed: {error}")));
            }
            RetainedRequestEvidence::Full(capture) => *capture,
        };
        let publication_gate = capture.publication_gate.take();
        let witness = capture.dispatch_witness.take();
        let checkpoint = checkpoint_coverage::pending(self);
        let prepared = capture.replay_snapshot.is_some();
        let stage = if capture.dispatch_overlapped {
            "retained_concurrently_with_transport; joined before the attempt's first response event; dispatch/acceptance require attempt timing"
        } else {
            "retained_before_transport; dispatch/acceptance require attempt timing"
        };
        let snapshot = match capture.replay_snapshot.take() {
            Some(snapshot) => snapshot,
            None => self.clone_history().await.sampling_replay_snapshot(),
        };
        let thread_id = self.thread_id.to_string();
        let observe_checkpoint = witness.is_some();
        let mut item = tokio::task::spawn_blocking(move || -> Result<RolloutItem, serde_json::Error> {
            let logical = serde_json::to_string(&capture.logical_request)?;
            let checkpoint = if observe_checkpoint && prepared && capture.identity.has_sampling_boundary {
                let input = &capture.logical_request.input;
                checkpoint_coverage::measure(&snapshot.canonical_history, &snapshot.tool_history_state,
                    checkpoint.as_deref(), input.iter().cloned().collect(),
                    input.history_sources().enumerate().map(|(i, source)| (input.history_wire_index(i), source)))
            } else {
                None
            };
            drop(capture.logical_request);
            let transport = serde_json::to_string(&capture.transport_request)?;
            let digest = |text: &str| hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes()));
            let decisions = snapshot.tool_history_state.capture_pressure_retirement_alternatives(
                &snapshot.canonical_history, [3, 1],
            );
            let logical_sha = digest(&logical);
            let wire_sha = digest(&transport);
            let mut retained = serde_json::json!({
                    "schema_version":1,
                    "thread_id":thread_id,
                    "transport":"responses_websocket",
                    "selected_representation":capture.identity.selected_representation,
                    "has_sampling_boundary":capture.identity.has_sampling_boundary,
                    "snapshot_basis":if prepared { "immutable_prompt_preparation" } else { "live_session_at_auxiliary_dispatch" },
                    "logical_request_sha256":logical_sha,
                    "transport_request_sha256":wire_sha,
                    "stage":stage
            });
            if let Some(coverage) = checkpoint {
                retained["checkpoint_coverage_v1"] = coverage;
            }
            // Move the complete fields into the envelope rather than
            // reserializing an already built Value through json!.
            retained["native_snapshot"] = serde_json::to_value(snapshot)?;
            retained["retirement_decisions"] = serde_json::Value::Object(decisions);
            retained["logical_request_json"] = serde_json::Value::String(logical);
            retained["transport_request_json"] = serde_json::Value::String(transport);
            Ok(RolloutItem::ContextReplay {
                version: 1,
                turn_id: capture.identity.turn_id,
                sampling_request_id: capture.identity.attempt.sampling_request_id,
                physical_attempt_id: capture.identity.attempt.physical_attempt_id,
                capture: retained.into(),
            })
        }).await.map_err(|error| CodexErr::Fatal(format!("{REPLAY_CAPTURE_TASK_FAILED}: {error}")))?
            .map_err(|error| CodexErr::Fatal(format!("context replay capture serialization failed: {error}")))?;
        // Preparation can overlap the marker, but the body must not reach the
        // journal until the marker is durable. A dropped sender denies publication.
        if let Some(publication_gate) = publication_gate {
            publication_gate.await.map_err(|_| {
                CodexErr::Fatal("context replay capture publication was not authorized".into())
            })?;
        }
        if let Some((_, finished)) = witness
            && let RolloutItem::ContextReplay { capture, .. } = &mut item
            && let Some(coverage) = Arc::make_mut(capture).get_mut("checkpoint_coverage_v1")
        {
            // Never hold up dispatch for this observation. A prepared-only
            // attempt does not consume the checkpoint, even when retried.
            if let Ok((bytes, first)) = finished.await {
                let digest = crate::tool_history::sha256(&bytes);
                let data = Arc::make_mut(capture);
                let matches = data["transport_request_sha256"] == digest
                    && data["transport_request_json"].as_str().is_some_and(|text| text.as_bytes() == bytes.as_ref());
                let coverage = &mut data["checkpoint_coverage_v1"];
                coverage["dispatch"] = serde_json::json!({
                    "wire_sha256":digest, "wire_bytes":bytes.len(), "matches_capture":matches,
                    "first_evidenced_send":first,
                });
            } else {
                coverage["dispatch"] = serde_json::Value::Null;
            }
        }
        self.persist_rollout_items_ordered(std::slice::from_ref(&item)).await
            .map_err(|error| CodexErr::Fatal(format!("context replay capture persistence failed: {error}")))?;
        if let RolloutItem::ContextReplay { physical_attempt_id, capture, .. } = &item
            && capture["has_sampling_boundary"] == true
        {
            self.record_resumed_prompt(physical_attempt_id, capture);
        }
        self.flush_rollout().await
            .map_err(|error| CodexErr::Fatal(format!("context replay capture flush failed: {error}")))
    }
}
