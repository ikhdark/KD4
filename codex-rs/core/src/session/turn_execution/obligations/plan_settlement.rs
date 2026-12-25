//! Reconcile retained validation evidence with the plan at settlement and stop boundaries.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::task_disposition::TaskSettlement;
use crate::tools::context::RequiredToolTerminal;

use super::super::SamplingRequestSignalCollector;
use super::super::TurnExecutionControl;
use super::ObligationPrerequisites;

pub(crate) async fn load_plan_validation_receipt(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    artifact_id: &str,
) -> Result<codex_agent_task_store::NativeCommandResult, crate::tools::command_output_artifact::DurableReceiptLoadError> {
    let value = crate::tools::command_output_artifact::load_durable_receipt_checked(
        turn.config.codex_home.as_path(),
        &session.thread_id().to_string(),
        artifact_id,
    ).await?;
    serde_json::from_value(value)
        .map_err(|_| crate::tools::command_output_artifact::DurableReceiptLoadError::Incompatible)
}

pub(crate) async fn verify_plan_validation_receipt(
    turn: &crate::session::turn_context::TurnContext,
    proof: &codex_agent_task_store::NativeCommandResult,
    argv: &[String],
) -> Result<(), &'static str> {
    let Some(environment) = turn.environments.primary() else {
        return Err("local execution environment unavailable");
    };
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    proof.verify_current(argv, environment.native_cwd().as_path(), turn.config.cwd.as_path(), Some(&sandbox)).await
}

impl crate::session::Session {
    /// Registration, publication and live settlement use the same root and checkout.
    pub(crate) fn plan_worker_owner(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Result<(Arc<codex_agent_task_store::LocalAgentTaskStore>, String, std::path::PathBuf), &'static str> {
        let control = &self.services.agent_control;
        let coordinator = control.task_coordinator();
        let root = control.session_id().to_string();
        if turn.session_source.is_non_root_agent()
            || coordinator.root_session_id().as_deref() != Some(root.as_str())
        {
            return Err("worker proof requires this root's durable task store");
        }
        let store = coordinator.store().ok_or("worker proof requires initialized durable coordination")?;
        let cwd = turn.environments.primary().ok_or("worker proof requires a local root workspace")?
            .native_cwd().to_path_buf();
        let repository = codex_git_utils::get_git_repo_root(&cwd).unwrap_or(cwd);
        Ok((store, root, repository))
    }
}

pub(crate) async fn observe_plan_validation(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    plan: &mut crate::plan_store::PlanExecutionSnapshot,
) {
    if plan.validation_receipts.is_empty() {
        return;
    }
    use codex_agent_task_store::StoreError;
    use codex_conversation::plan_store::PlanValidationEvidence;

    let receipts = Arc::clone(&plan.validation_receipts);
    let targets = receipts.iter().filter_map(|receipt| receipt.worker_target()).collect::<Vec<_>>();
    let workers = if targets.is_empty() {
        Ok(Default::default())
    } else {
        match session.plan_worker_owner(turn) {
            Ok((store, root, repository)) => store.observe_plan_worker_proofs(
                &root, &repository, &targets,
            ).await.map_err(|_| "worker proof store or repository unavailable"),
            Err(reason) => Err(reason),
        }
    };
    let mut observed = BTreeMap::new();
    for receipt in receipts.iter() {
        // One native observation per exact proof/workload at this decision. Do
        // not carry a positive result across decisions: the local edit counter
        // misses outside writers and the native file revision is not a checksum.
        let observation = match &receipt.evidence {
            PlanValidationEvidence::Command { artifact_id, argv } => {
                let key = (artifact_id.as_str(), argv.as_slice());
                if let Some(observation) = observed.get(&key) {
                    *observation
                } else {
                    let observation = match load_plan_validation_receipt(session, turn, artifact_id).await {
                        Ok(proof) => verify_plan_validation_receipt(turn, &proof, argv).await,
                        Err(error) => Err(error.model_reason()),
                    };
                    observed.insert(key, observation);
                    observation
                }
            }
            PlanValidationEvidence::Worker(proof) => match &workers {
                Err(reason) => Err(*reason),
                Ok(verified) => match verified.get(&proof.target) {
                    Some(Ok(current)) if current == proof.as_ref() => Ok(()),
                    Some(Ok(_)) => Err("worker receipt or source identity differs from the retained proof"),
                    Some(Err(StoreError::AttemptNotActive(_))) => Err("worker proof attempt was superseded"),
                    Some(Err(StoreError::DependencyBlocked { .. })) => Err("worker proof dependencies no longer verify"),
                    Some(Err(StoreError::CriterionResultsInvalid(_))) => Err("worker proof source inspection no longer verifies"),
                    _ => Err("worker proof could not be confirmed for the current assignment and workspace"),
                },
            },
            PlanValidationEvidence::InvalidBinding => Err("retained proof does not match the inventory policy"),
        };
        if let Err(reason) = observation {
            plan.reopen_stale_validation(receipt);
            plan.stale_validation_reasons.insert(receipt.obligation_id.clone(), reason);
            if reason == codex_agent_task_store::NativeCommandResult::REVISION_MISMATCH {
                plan.changed_validation_dependencies.insert(receipt.obligation_id.clone());
            }
        }
    }
}

impl TurnExecutionControl {
    pub(crate) fn with_active_plan(
        mut self,
        plan: Option<crate::plan_store::PlanExecutionSnapshot>,
    ) -> Self {
        self.refresh_plan(plan);
        self.plan_updated_since_input = false;
        self
    }

    /// Called at the settlement boundary, after publication tasks have settled.
    /// Tool observation ordinals never choose the authoritative checklist.
    pub(crate) fn refresh_plan(&mut self, plan: Option<crate::plan_store::PlanExecutionSnapshot>) {
        if self.plan != plan {
            self.plan_revision = self.plan_revision.saturating_add(1);
            // Explanation-only edits do not make an inherited checklist current.
            if self.plan.as_ref().map(|plan| &plan.progress_revision)
                != plan.as_ref().map(|plan| &plan.progress_revision)
            {
                self.plan_updated_since_input = plan.is_some();
            }
        }
        self.plan = plan;
    }

    pub(crate) async fn refresh_plan_for_settlement(
        &mut self,
        session: &crate::session::Session,
        turn: &crate::session::turn_context::TurnContext,
        mut plan: Option<crate::plan_store::PlanExecutionSnapshot>,
        completion_possible: bool,
    ) {
        if let Some(current) = plan.as_mut() {
            let reports_blocker = !current.validation_receipts.is_empty()
                && turn.extension_data.get::<ObligationPrerequisites>().is_some_and(|owner| {
                    owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).report.is_some()
                });
            if completion_possible || reports_blocker {
                observe_plan_validation(session, turn, current).await;
            } else if let Some(previous) = self.plan.as_ref()
                && !previous.stale_validation_ids.is_empty()
            {
                // Nonterminal continuations need no new filesystem reads. Keep
                // observed debt for the same claim until the next live decision.
                let receipts = Arc::clone(&current.validation_receipts);
                for receipt in receipts.iter().filter(|receipt| {
                    previous.stale_validation_ids.contains(&receipt.obligation_id)
                        && previous.validation_receipts.contains(receipt)
                }) {
                    current.reopen_stale_validation(receipt);
                    if previous.changed_validation_dependencies.contains(&receipt.obligation_id) {
                        current.changed_validation_dependencies.insert(receipt.obligation_id.clone());
                    }
                    if let Some(reason) = previous.stale_validation_reasons.get(&receipt.obligation_id) {
                        current.stale_validation_reasons.insert(receipt.obligation_id.clone(), reason);
                    }
                }
            }
        }
        self.refresh_plan(plan);
    }

    /// Retain known check failures and declared scope debt at the terminal boundary.
    /// A completed checklist is not task-acceptance proof, but an unresolved
    /// owner requirement must not disappear from warnings, resume or child handoffs.
    pub(crate) fn completion_assessment(
        &self,
        mutation_revision: u64,
        additional_gap: Option<String>,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let unmet = self.plan.as_ref().map(|plan| plan.obligations.unresolved.clone()).unwrap_or_default();
        let mut evidence_refs = self.failed_validation_checks.iter()
            .map(|check| format!("native:validation:{check}")).collect::<Vec<_>>();
        if let Some(plan) = &self.plan {
            evidence_refs.push(format!("native:plan:{}", plan.revision));
        }
        let failed_checks: Vec<String> = self.failed_validation_checks.iter().map(|check| {
            self.validation_check_descriptions.get(check).cloned().unwrap_or_else(|| check.clone())
        }).collect();
        let validation_uncertainty =
            (!failed_checks.is_empty() || !self.pending_validation_processes.is_empty()
                || self.validation_log_capture_incomplete).then(|| {
                codex_protocol::protocol::TurnValidationUncertainty {
                    version: 1,
                    failed_checks: failed_checks.iter().take(4)
                        .map(|check| check.chars().take(192).collect())
                        .collect(),
                    // The launch identity describes which validation lacks a terminal
                    // observation. A process ID would be stale across recovery.
                    pending_checks: self.pending_validation_processes.values().take(4)
                        .map(|pending| format!(
                            "One of {} pending: validation check {} had no terminal result at settlement.",
                            self.pending_validation_processes.len(), pending.check,
                        ))
                        .collect(),
                    capture_incomplete: self.validation_log_capture_incomplete,
                }
            });
        let settlement = if !unmet.is_empty()
            || validation_uncertainty.is_some()
            || additional_gap.is_some()
        {
            TaskSettlement::HandoffWithGaps
        } else if self.plan_completed()
            && self.plan.as_ref().is_some_and(|plan| plan.obligations.completed > 0)
        {
            // Only the current input's checklist is accounted for. Neither an
            // inherited checklist nor an empty set of failures proves acceptance.
            TaskSettlement::ChecklistOnly
        } else {
            TaskSettlement::Unverified
        };
        codex_protocol::protocol::TurnCompletionAssessment {
            task_disposition: Some(codex_protocol::protocol::TurnTaskDisposition {
                plan_revision: self.plan.as_ref().map(|plan| plan.revision.clone()),
                input_revision: Some(self.input_revision.to_string()),
                mutation_revision,
                unmet_obligations: unmet,
                evidence_refs,
                ..settlement.disposition("host_declared_plan_and_native_validation; not independent task acceptance")
            }),
            validation_uncertainty,
            failed_checks,
            verification_gaps: self.plan.iter().flat_map(|plan| {
                plan.obligations.unresolved.iter().map(|id| {
                    let text = plan.requirement_texts.get(id).map(String::as_str)
                        .unwrap_or("text unavailable in owner snapshot");
                    let end = text.char_indices().nth(320).map_or(text.len(), |(offset, _)| offset);
                    let suffix = if end == text.len() { "" } else { " (excerpt)" };
                    let validation = plan.stale_validation_reasons.get(id)
                        .map(|reason| format!(" Retained native validation receipt rejected: {reason}."))
                        .unwrap_or_default();
                    format!(
                        "Declared plan requirement {id} is unresolved (plan revision {}); requirement: {:?}{suffix}.{validation}",
                        plan.revision, &text[..end],
                    )
                })
            }).chain(additional_gap).collect(),
            ..Default::default()
        }
    }


    /// Owner-derived checklist accounting only, never proof of task completion.
    pub(crate) fn plan_completed(&self) -> bool {
        self.plan_updated_since_input
            && self
                .plan
                .as_ref()
                .is_some_and(|plan| plan.has_steps && plan.obligations.unresolved.is_empty())
    }

    pub(crate) fn unresolved_plan(&self) -> Option<&crate::plan_store::PlanExecutionSnapshot> {
        // Task debt survives resume and steering even without a plan edit.
        self.plan
            .as_ref()
            .filter(|plan| !plan.obligations.unresolved.is_empty())
    }

    pub(crate) fn plan_snapshot(&self) -> Option<&crate::plan_store::PlanExecutionSnapshot> {
        self.plan.as_ref()
    }

    pub(crate) fn has_pending_validation_for_stop(&self) -> bool {
        !self.pending_validation_processes.is_empty()
    }

    pub(crate) fn has_pending_command_collections(&self) -> bool {
        !self.pending_command_collections.is_empty() || !self.pending_validation_processes.is_empty()
    }

    pub(crate) fn pending_command_process_ids(&self) -> Vec<u32> {
        self.pending_validation_processes
            .keys()
            .chain(self.pending_command_collections.keys())
            .filter_map(|id| u32::try_from(*id).ok())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn settle_pre_capture_commands(
        &mut self,
        receipts: &[(u32, crate::tools::context::ExecCommandToolOutput)],
    ) -> bool {
        if !receipts.is_empty() {
            // The new provider request has not run any tools. Settle only
            // observations of the original launches tracked on this turn.
            return self.settle(&SamplingRequestSignalCollector::default(), receipts);
        }
        false
    }

    pub(crate) fn obligation_stop_assessment(
        &self,
        mutation_revision: u64,
        blocked: &RequiredToolTerminal,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let mut assessment = self.completion_assessment(
            mutation_revision,
            Some(blocked.message.clone()),
        );
        if let Some(disposition) = assessment.task_disposition.as_mut() {
            // Keep all unresolved IDs, including siblings of a blocked operation.
            // This receipt never claims every obligation was attempted or blocked.
            disposition.evidence_refs.push(format!("native:required_tool:{}", blocked.call_id));
            TaskSettlement::RequiredOperationBlocked.apply(disposition);
        }
        assessment
    }
}
