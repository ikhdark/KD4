use super::*;

impl Session {
    /// The caller holds the reconciliation permit. Queue refusal must leave
    /// live history untouched, and cancellation cannot split the two writes.
    pub(super) async fn publish_required_tool_history_mutation(
        &self,
        (command, retained_bytes): (session::ToolHistoryPersistenceCommand, usize),
        description: &'static str,
    ) -> Result<(), session::ToolHistoryPersistenceEnqueueError> {
        let mutation = command.as_mutation().clone();
        let mut writer = self.tool_history_persistence.writer().await;
        let mut state = self.state.lock().await;
        writer.enqueue_prepared_mutation(command, retained_bytes, description)?;
        state.apply_tool_history_mutation(&mutation);
        Ok(())
    }

    pub(crate) async fn bind_source_inspection_origin(
        &self,
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
        source: crate::tool_history::SourceInspectionOrigin,
    ) -> CodexResult<()> {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mutation = crate::tool_history::ToolHistoryMutation::BindSourceInspectionOrigin {
            artifact_id,
            call_id,
            bytes,
            sha256,
            source,
        };
        let prepared = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        self.publish_required_tool_history_mutation(prepared, "source inspection origin")
            .await
            .map_err(|error| CodexErr::Fatal(format!("failed to enqueue source inspection origin: {error}")))
    }

    pub(crate) async fn completed_source_inspection(
        &self,
        artifact_id: &str,
        bytes: u64,
        sha256: &str,
        attempt_id: codex_agent_task_store::AttemptId,
    ) -> Option<(String, crate::tool_history::SourceInspectionOrigin)> {
        self.state
            .lock()
            .await
            .tool_history_state_ref()
            .completed_source_inspection(artifact_id, bytes, sha256, attempt_id)
    }

    pub(crate) async fn child_report_retrieval(&self) -> Vec<serde_json::Value> {
        self.state.lock().await.tool_history_state_ref().child_report_retrieval()
    }

    pub(crate) async fn operation_attempt_advisory(
        &self,
        attempt: &crate::tools::operation_history::OperationAttempt,
    ) -> crate::tools::operation_history::OperationAttemptAdvisory {
        self.state.lock().await.tool_history_state_ref().operation_attempt_advisory(attempt)
    }

    pub(crate) async fn record_operation_attempt(
        &self,
        attempt: crate::tools::operation_history::OperationAttempt,
    ) -> serde_json::Value {
        let owner_effects = attempt.owner_effects();
        let owner_continuation_count = attempt.owner_continuation_count();
        let codex_home = self.codex_home().await;
        let owner = self._storage_ownership.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref().map(|owner| Arc::clone(owner) as Arc<dyn Send + Sync>);
        let attempt = crate::tool_history::archive_operation_attempt(
            codex_home.as_path(), &self.thread_id.to_string(), attempt, owner,
        ).await;
        let mut mutation = crate::tool_history::ToolHistoryMutation::RecordOperationAttempt {
            attempt: Box::new(attempt),
        };
        let (command, retained_bytes) = session::ToolHistoryPersistenceCommand::charge_mutation(mutation.clone());
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mut writer = self.tool_history_persistence.writer().await;
        let mut state = self.state.lock().await;
        let crate::tool_history::ToolHistoryMutation::RecordOperationAttempt { attempt } = &mutation else {
            unreachable!("prepared an operation attempt");
        };
        let mut advisory = state.tool_history_state_ref().operation_attempt_advisory(attempt).delivery;
        // Preserve admission ordering, but a journal refusal must not erase
        // an owner's settlement or continuation from this live session.
        let enqueue = writer.enqueue_prepared_mutation(command, retained_bytes, "operation retry memory");
        if enqueue.is_err() {
            let crate::tool_history::ToolHistoryMutation::RecordOperationAttempt { attempt } = &mut mutation else {
                unreachable!("prepared an operation attempt");
            };
            attempt.mark_persistence_unavailable();
        }
        let live_recorded = state.apply_tool_history_mutation(&mutation);
        advisory["persistence"] = serde_json::json!(if enqueue.is_ok() { "queued" } else { "unavailable" });
        if let Err(error) = enqueue {
            advisory["restart_protection"] = serde_json::json!("not_confirmed");
            let crate::tool_history::ToolHistoryMutation::RecordOperationAttempt { attempt } = &mutation else {
                unreachable!("prepared an operation attempt");
            };
            tracing::warn!(target: "codex_core::session", {
                event.name = "operation_attempt_persistence_failed",
                operation = %attempt.operation,
                call_id = %attempt.call_id,
                ?owner_effects,
                live_recorded,
                owner_continuation_count,
                restart_protection = "not_confirmed",
                %error,
            }, "operation retry memory could not be queued",
            );
        }
        advisory
    }

    pub(crate) async fn invalidate_tool_history_sources(
        &self,
        affected_paths: Option<std::collections::BTreeSet<PathBuf>>,
        call_id: Option<&str>,
    ) {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mutation = crate::tool_history::ToolHistoryMutation::InvalidateSourceDependencies {
            affected_paths,
            current_workspace_identity: None,
            excluded_call_ids: call_id.into_iter().map(str::to_owned).collect(),
        };
        let (command, retained_bytes) = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        let mutation = command.as_mutation();
        let mut writer = self.tool_history_persistence.writer().await;
        let mut state = self.state.lock().await;
        if state.apply_tool_history_mutation(mutation)
            && let Err(err) = writer.enqueue_prepared_mutation(command, retained_bytes, "workspace source invalidation")
        {
            tracing::warn!(target: "codex_core::session", "failed to enqueue workspace source invalidation: {err}");
        }
    }

    pub(crate) async fn register_tool_history_candidate(
        &self,
        candidate: crate::tool_history::ToolHistoryCandidate,
    ) {
        let mutation = crate::tool_history::ToolHistoryMutation::RegisterCandidate {
            candidate: Box::new(candidate),
        };
        let (command, retained_bytes) = match tokio::task::spawn_blocking(move || {
            session::ToolHistoryPersistenceCommand::charge_mutation(mutation)
        }).await {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(target: "codex_core::session", %error, "could not prepare tool-history evidence for admission");
                return;
            }
        };
        let Ok(_reconciliation_permit) = self.tool_history_reconciliation_gate.acquire().await
        else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mut persistence_writer = self.tool_history_persistence.writer().await;
        let mutation = command.as_mutation();
        let mut state = self.state.lock().await;
        state.apply_tool_history_mutation(mutation);
        if let Err(err) =
            persistence_writer.enqueue_prepared_mutation(command, retained_bytes, "completed-tool history metadata")
        {
            tracing::warn!(target: "codex_core::session",
                "failed to enqueue completed-tool history metadata; in-memory state is not durable: {err}"
            );
        }
    }

    pub(crate) async fn record_tool_history_recovery(
        &self,
        artifact_id: String,
        recovery_call_id: String,
        selectors: Vec<serde_json::Value>,
    ) {
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mutation = crate::tool_history::ToolHistoryMutation::RecordArtifactRecovery {
            artifact_id: artifact_id.clone(),
            recovery_call_id,
            selectors,
        };
        let (command, retained_bytes) = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        let mutation = command.as_mutation();
        let mut writer = self.tool_history_persistence.writer().await;
        let mut state = self.state.lock().await;
        if !state.apply_tool_history_mutation(mutation) {
            return;
        }
        if let Err(err) = writer.enqueue_prepared_mutation(command, retained_bytes, "artifact reuse priority") {
            tracing::warn!(target: "codex_core::session", "failed to enqueue artifact reuse priority: {err}");
        }
    }

    pub(crate) async fn prepare_workspace_evidence_item(
        &self,
        item: &ResponseItem,
        policy: codex_utils_output_truncation::TruncationPolicy,
    ) -> ResponseItem {
        self.state.lock().await.history.process_item(item, policy)
    }

    pub(crate) async fn register_workspace_evidence<WorkspaceGateGuard: Send>(
        &self,
        observation: crate::tool_history::WorkspaceEvidenceObservation,
        workspace_gate_guard: WorkspaceGateGuard,
    ) {
        self.register_workspace_evidence_batch(vec![observation]).await;
        drop(workspace_gate_guard);
    }

    pub(crate) async fn register_workspace_evidence_batch(
        &self,
        observations: Vec<crate::tool_history::WorkspaceEvidenceObservation>,
    ) {
        if observations.is_empty() { return; }
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        for observation in observations {
            let mutation = crate::tool_history::ToolHistoryMutation::RegisterWorkspaceEvidence { observation };
            let (command, retained_bytes) = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
            let mutation = command.as_mutation();
            let mut writer = self.tool_history_persistence.writer().await;
            let mut state = self.state.lock().await;
            state.apply_tool_history_mutation(mutation);
            if let Err(err) = writer.enqueue_prepared_mutation(command, retained_bytes, "native source acquisition metadata") {
                tracing::warn!(target: "codex_core::session", "failed to enqueue native source acquisition metadata: {err}");
            }
        }
    }

    pub(crate) async fn register_code_mode_nested_evidence(
        &self,
        parent_call_id: String,
        call_id: String,
        output: String,
    ) {
        let mutation = crate::tool_history::ToolHistoryMutation::RegisterCodeModeNestedEvidence {
            parent_call_id,
            call_id,
            output,
        };
        let (command, retained_bytes) = match tokio::task::spawn_blocking(move || {
            session::ToolHistoryPersistenceCommand::charge_mutation(mutation)
        }).await {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(target: "codex_core::session", %error, "could not prepare tool-history evidence for admission");
                return;
            }
        };
        let Ok(_permit) = self.tool_history_reconciliation_gate.acquire().await else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mut persistence_writer = self.tool_history_persistence.writer().await;
        let mutation = command.as_mutation();
        let mut state = self.state.lock().await;
        if !state.apply_tool_history_mutation(mutation) {
            return;
        }
        if let Err(err) = persistence_writer.enqueue_prepared_mutation(command, retained_bytes, "nested workspace evidence")
        {
            tracing::warn!(target: "codex_core::session", "failed to enqueue nested workspace evidence: {err}");
        }
    }

    pub(crate) async fn register_non_workspace_code_mode_call(&self, call_id: String) {
        let Ok(_reconciliation_permit) = self.tool_history_reconciliation_gate.acquire().await
        else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let mutation =
            crate::tool_history::ToolHistoryMutation::RegisterNonWorkspaceCodeModeCall { call_id };
        let (command, retained_bytes) = session::ToolHistoryPersistenceCommand::charge_mutation(mutation);
        let mutation = command.as_mutation();
        let mut persistence_writer = self.tool_history_persistence.writer().await;
        let mut state = self.state.lock().await;
        state.apply_tool_history_mutation(mutation);
        if let Err(err) = persistence_writer
            .enqueue_prepared_mutation(command, retained_bytes, "code-mode workspace classification metadata")
        {
            tracing::warn!(target: "codex_core::session",
                "failed to enqueue code-mode workspace classification metadata; in-memory state is not durable: {err}"
            );
        }
    }

    pub(crate) async fn flush_tool_history_persistence(&self) -> CodexResult<()> {
        self.tool_history_persistence
            .checkpoint()
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!("completed-tool history checkpoint failed: {error}"))
            })
    }

    pub(crate) async fn mark_tool_history_consumed(
        &self,
        turn_context: &TurnContext,
        input: &[ResponseItem],
        provider_history: &[ResponseItem],
        generation: crate::tool_history::ModelGenerationId,
    ) {
        if !turn_context.config.completed_tool_history_projection {
            return;
        }
        let Ok(reconciliation_permit) = Arc::clone(&self.tool_history_reconciliation_gate)
            .acquire_owned().await
        else {
            unreachable!("session-owned tool-history reconciliation semaphore is never closed");
        };
        let Some(session) = self.self_weak.upgrade() else { return };
        let (call_ids, retired_failure_pins) = {
            let mut state = self.state.lock().await;
            state.mark_tool_history_consumed_with_delta(input, provider_history, generation.clone())
        };
        if call_ids.is_empty() && retired_failure_pins.is_empty() {
            return;
        }
        let mutation = crate::tool_history::ToolHistoryMutation::MarkConsumed {
            call_ids,
            generation,
            exposed_representations: std::collections::BTreeMap::new(),
            retired_failure_pins,
        };
        // A live delta now exists. Its retained owner keeps the reconciliation
        // order through charging and enqueue, even if the caller is cancelled.
        let admission = self.terminal_tasks.spawn(async move {
            let _reconciliation_permit = reconciliation_permit;
            let (command, retained_bytes) =
                match tokio::task::spawn_blocking(move || {
                    session::ToolHistoryPersistenceCommand::charge_mutation(mutation)
                }).await {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        tracing::warn!(target: "codex_core::session", %error, "failed to prepare completed-tool consumption state");
                        return;
                    }
                };
            let mut writer = session.tool_history_persistence.writer().await;
            if let Err(err) = writer.enqueue_prepared_mutation(
                command,
                retained_bytes,
                "completed-tool consumption state",
            ) {
                tracing::warn!(target: "codex_core::session",
                    "failed to enqueue completed-tool consumption state; in-memory state is not durable: {err}"
                );
            }
        });
        if let Err(error) = admission.await {
            tracing::warn!(target: "codex_core::session", %error, "completed-tool consumption admission did not finish");
        }
    }
}
