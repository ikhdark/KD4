//! Advance execution baselines, build per-request collectors and settle validation state.

use super::convergence::NO_PROGRESS_ASSESSMENT_THRESHOLD;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use sha2::Digest;
use sha2::Sha256;

use crate::turn_timing::TurnTimingState;

use super::DeterministicDispatchLedger;
use super::GenerationRequestDisposition;
use super::SamplingRequestAnalysis;
use super::SamplingRequestBaselines;
use super::SamplingRequestSettledState;
use super::SamplingRequestSignalCollector;
use super::SamplingRequestSignalState;
use super::TurnExecutionControl;
use super::action_identity::canonical_tool_action;
use super::action_identity::structured_action_identity_from_canonical;

impl TurnExecutionControl {


    pub(crate) fn new_with_timing(timing: Arc<TurnTimingState>) -> Self {
        Self {
            issued_directives: BTreeSet::new(),



            delivered_agent_events: BTreeSet::new(),
            plan: None,
            plan_updated_since_input: false,
            plan_revision: 0,
            input_revision: 0,
            instruction_revision: 0,
            dispatch_ledger: Arc::new(Mutex::new(DeterministicDispatchLedger::new(timing))),
            recent_cycles: VecDeque::new(),
            last_state_revision: None,
            directive_issued: false,
            budget_progress_evidence: BTreeSet::new(),
            delivered_coverage: BTreeMap::new(),
            evidence_fingerprint: OnceLock::new(),
            artifact_source_coverage: BTreeMap::new(),
            failed_validation_checks: BTreeSet::new(),
            validation_check_descriptions: BTreeMap::new(),
            validation_check_labels: BTreeMap::new(),

            validation_check_orders: BTreeMap::new(),
            compilation_check_scopes: BTreeMap::new(),
            successful_compilation_scopes: BTreeMap::new(),
            next_validation_request: AtomicU64::new(0),
            pending_validation_processes: BTreeMap::new(),
            pending_command_collections: BTreeMap::new(),
            late_commands: Default::default(),
            validation_log_capture_incomplete: false,
            no_progress_streak: 0,
            continuations_without_progress: 0,
            source_actions_since_progress: 0,
            next_assessment_at: NO_PROGRESS_ASSESSMENT_THRESHOLD,
            serial_single_action_streak: 0,
            tool_free_exec_streak: 0,
            batching_advice_issued: false,
            unproductive_wait_streak: 0,
            wait_advice_issued: false,
            guard_notice_pending: None,
            guard_notice_outcome: None,
        }
    }



    pub(crate) fn baselines_with_tool_exposure_revision(
        &self,
        mutation_revision: u64,
        tool_exposure_revision: u64,
    ) -> SamplingRequestBaselines {
        SamplingRequestBaselines {
            mutation_revision,
            attributed_mutation_revision: mutation_revision,
            command_mutation_intent_revision: 0,
            plan_revision: self.plan_revision,
            plan_progress_revision: self.plan.as_ref().map(|plan| plan.progress_revision.clone()),
            input_revision: self.input_revision,
            instruction_revision: self.instruction_revision,
            tool_exposure_revision,
            evidence_fingerprint: self.evidence_fingerprint.get_or_init(|| {
                // Retained aliases carry the same delivered evidence. A new
                // artifact ID alone must not make an unchanged read progress.
                let coverage = self.delivered_coverage.iter()
                    .filter(|(key, _)| !self.artifact_source_coverage.contains_key(*key))
                    .collect::<Vec<_>>();
                #[expect(
                    clippy::expect_used,
                    reason = "derived evidence serialization contains only strings, string-keyed maps, collections, and integer ranges"
                )]
                let evidence = serde_json::to_vec(&(
                    &self.budget_progress_evidence,
                    &coverage,
                    &self.delivered_agent_events,
                ))
                .expect("ordered evidence contains only JSON-serializable values");
                hex::encode(Sha256::digest(evidence))
            }).clone(),
        }
    }

    pub(crate) fn collector(
        &self,
        baselines: &SamplingRequestBaselines,
    ) -> SamplingRequestSignalCollector {
        SamplingRequestSignalCollector {
            next_ordinal: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(SamplingRequestSignalState::default())),
            late_commands: Arc::clone(&self.late_commands),
            dispatch_ledger: Some(Arc::clone(&self.dispatch_ledger)),
            request_state_revision: baselines.revision_key(),
            observed_state: format!(
                "attributed_mutation={};plan={};input={};instruction={};tool_exposure={}",
                baselines.attributed_mutation_revision,
                baselines.plan_revision,
                baselines.input_revision,
                baselines.instruction_revision,
                baselines.tool_exposure_revision,
            ),
            request_ordinal: self.next_validation_request.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub(crate) fn initial_generation_request(
        &self,
        baselines: &SamplingRequestBaselines,
    ) -> GenerationRequestDisposition {
        GenerationRequestDisposition {
            purpose: Some(TurnTimingGenerationPurpose::InitialReasoning),
            relevant_state_fingerprint: baselines.relevant_state_fingerprint(),
            failure_fingerprint: None,
            terminal_completion_only: false,
        }
    }


    pub(crate) fn continuation_generation_request_with_analysis(
        &self,
        baselines: &SamplingRequestBaselines,
        analysis: &SamplingRequestAnalysis<'_>,
        settled: &SamplingRequestSettledState,
        has_pending_input: bool,
    ) -> GenerationRequestDisposition {
        let collector = analysis.collector;
        let relevant_state_fingerprint = self
            .baselines_with_tool_exposure_revision(
                settled.mutation_revision,
                settled.tool_exposure_revision,
            )
            .relevant_state_fingerprint();
        GenerationRequestDisposition {
            // A server-requested continuation can finish reasoning or issue a
            // tool even when the preceding response changed no tracked state.
            // Only an explicit owner result may complete work without sampling.
            purpose: collector.generation_purpose(baselines, settled, has_pending_input, false),
            relevant_state_fingerprint,
            failure_fingerprint: analysis
                .deterministic_cycle()
                .and_then(|cycle| cycle.failure_fingerprint.clone()),
            terminal_completion_only: false,
        }
    }


    pub(crate) fn accepted_context_input(&mut self, instructions_changed: bool) {
        self.plan_updated_since_input = false;
        self.issued_directives.clear();

        self.input_revision = self.input_revision.saturating_add(1);
        // New input is progress; advisories re-arm for the new request.
        self.reset_assessment(NO_PROGRESS_ASSESSMENT_THRESHOLD);
        // What follows new input is not attributable to an earlier notice.
        self.guard_notice_pending = None;
        self.serial_single_action_streak = 0;
        self.tool_free_exec_streak = 0;
        self.unproductive_wait_streak = 0;
        // A report from a child or peer is new information, not a new instruction.
        // New instructions reset passive cycle identity, not durable recovery debt.
        if instructions_changed {
            self.batching_advice_issued = false;
            self.wait_advice_issued = false;
            self.instruction_revision = self.instruction_revision.saturating_add(1);
            self.reset_convergence();
        }
        let mut ledger = self
            .dispatch_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let timing = Arc::clone(&ledger.timing);

        let syntax_failures = std::mem::take(&mut ledger.argument_syntax_failures);
        let failure_identities = std::mem::take(&mut ledger.failure_identities);
        *ledger = DeterministicDispatchLedger::new(timing);

        ledger.argument_syntax_failures = syntax_failures;
        // Attempt identity is not dispatch proof; the history's observed state
        // decides whether a later attempt is still an unchanged repeat.
        ledger.failure_identities = failure_identities;
        drop(ledger);
    }

    /// Existing durable call/result pairs are the failure-memory journal.
    /// Reparse with this build before retaining a versioned syntax diagnosis.
    /// We do not rehydrate state-sensitive schema/plan/artifact failures.
    pub(crate) fn rehydrate_argument_failures(
        &self,
        items: &[codex_protocol::models::ResponseItem],
    ) {
        use codex_protocol::models::ResponseItem;
        let recent = &items[items.len().saturating_sub(256)..];
        let mut calls = BTreeMap::new();
        let mut diagnoses = BTreeMap::new();
        for item in recent {
            match item {
                ResponseItem::FunctionCall {
                    name,
                    namespace: None,
                    arguments,
                    call_id,
                    ..
                } => {
                    let payload = ToolPayload::Function {
                        arguments: arguments.clone(),
                    };
                    let canonical = canonical_tool_action(&payload);
                    if canonical.identity_payload.is_none()
                        && let Some(action) = structured_action_identity_from_canonical(
                            &ToolName::plain(name.clone()),
                            &payload,
                            &canonical,
                        )
                    {
                        calls.insert(call_id, action.identity);
                    }
                }
                ResponseItem::FunctionCallOutput {
                    call_id, output, ..
                } if output.success == Some(false) => {
                    if let Some(identity) = calls.get(call_id) {
                        diagnoses.insert(
                            identity.clone(),
                            format!("json-argument-syntax-v1:{identity}"),
                        );
                    }
                }
                _ => {}
            }
        }
        self.dispatch_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .argument_syntax_failures = diagnoses;
    }





    pub(crate) fn admit_directive(&mut self, directive: &str) -> bool {
        self.issued_directives.insert(directive.to_string())
    }


    pub(crate) fn settled_revision_key(&self, settled: &SamplingRequestSettledState) -> String {
        super::dispatch_revision_key(
            settled.mutation_revision,
            self.plan_revision,
            self.input_revision,
            settled.tool_exposure_revision,
        )
    }

}
