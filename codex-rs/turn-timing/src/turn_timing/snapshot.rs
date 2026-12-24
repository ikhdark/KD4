use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingModelRequest;
use sha2::Digest;
use sha2::Sha256;

use super::accounting::credit_delta_text;
use super::{
    ClockSample, CreditBalanceWindow, ModelRequestTiming, PROCESS_WAIT_ATTRIBUTION_SEALED,
    TIMING_SCHEMA_VERSION, ToolClosureLedger, TurnTimingProfile, TurnTimingSnapshot,
    TurnTimingState, TurnTimingStateInner, add_saturating, measurements, u128_to_i64_ms,
    wall_clock,
};

#[derive(Default)]
pub(super) struct CheckpointedEntries {
    // Last exported value per retained request ordinal. The projection already
    // skips unchanged Arc-backed inputs without copying their public records.
    model_requests: BTreeMap<u64, TurnTimingModelRequest>,
    model_sources: Vec<ModelRequestTiming>,
    deterministic_continuation_receipts:
        BTreeMap<(String, String), TurnTimingDeterministicContinuationReceipt>,
    /// Interval count of the previous checkpoint's complete activity timeline.
    activity_intervals: usize,
    blocking_intervals: BTreeMap<u64, codex_protocol::timing::TurnTimingBlockingInterval>,
    closed_interval_ids: HashSet<u64>,
    dependency_edges: usize,
}

/// Activity intervals are only appended, except that the last interval written
/// can still be extended. Keep that interval and every later one, so a reader
/// rebuilds the timeline by replacing its intervals that start at or after the
/// first one kept here. Repeating the whole prefix made every checkpoint grow
/// with the number of earlier generations.
fn retain_new_activity_intervals(
    intervals: &mut Vec<codex_protocol::timing::TurnTimingActivityInterval>,
    previous_len: &mut usize,
) {
    let total = intervals.len();
    intervals.drain(..previous_len.saturating_sub(1).min(total));
    *previous_len = total;
}

/// Update the cache from this retained identity set. Compare against the last
/// exported value, not against every state a record has ever occupied.
fn retain_changed_checkpoint_entries<K: Ord, T: Clone + PartialEq>(
    entries: &mut Vec<T>,
    previous: &mut BTreeMap<K, T>,
    identity: impl Fn(&T) -> K,
) {
    let prior = std::mem::take(previous);
    entries.retain(|entry| {
        let key = identity(entry);
        let changed = prior.get(&key) != Some(entry);
        previous.insert(key, entry.clone());
        changed
    });
}

impl TurnTimingStateInner {
    /// Clone only the live observation inputs, not correctness history or tool
    /// detail that the checkpoint projection deliberately omits.
    fn checkpoint_clone(&self, cursor: &CheckpointedEntries) -> Self {
        if self.completed_snapshot.is_some() {
            return Self { completed_snapshot: self.completed_snapshot.clone(), ..Self::default() };
        }
        let timeline = &self.activity_timeline;
        // Checkpoint advancement can extend the last live interval.
        let prefix = cursor.activity_intervals.saturating_sub(1)
            .min(timeline.intervals.len().saturating_sub(1));
        let blocking = timeline.blocking.as_ref().map(|evidence|
            codex_protocol::timing::TurnTimingBlockingEvidence {
                version: evidence.version,
                intervals: evidence.intervals.iter().filter(|interval|
                    !cursor.closed_interval_ids.contains(&interval.id)).cloned().collect(),
                dependencies: evidence.dependencies[cursor.dependency_edges.min(evidence.dependencies.len())..].to_vec(),
                dropped_intervals: evidence.dropped_intervals,
                dropped_dependencies: evidence.dropped_dependencies,
            });
        Self {
            retry_decisions: self.retry_decisions.clone(),
            // Terminal capture owns this bounded inventory. Sampling checkpoints
            // retain existing request/usage facts, not repeated output inventories.
            measurements: measurements::Capture::default(),
            final_content: self.final_content.clone(),
            checkpoint_activity_prefix: prefix,
            activity_timeline: codex_protocol::timing::TurnTimingTimeline {
                version: timeline.version,
                clock_domain_id: timeline.clock_domain_id.clone(),
                started_at_ns: timeline.started_at_ns,
                duration_ns: timeline.duration_ns,
                intervals: timeline.intervals[prefix..].to_vec(),
                blocking,
                coarse_intervals: timeline.coarse_intervals.clone(),
                dropped_intervals: timeline.dropped_intervals,
                coverage_complete: timeline.coverage_complete,
                coverage_including_coarse_complete: timeline.coverage_including_coarse_complete,
                tail_unknown: timeline.tail_unknown,
                open_process_count: timeline.open_process_count,
            },
            credit_balance: self.credit_balance,
            started_sample: self.started_sample,
            last_monotonic_ns: self.last_monotonic_ns,
            activity: self.activity,
            active_tool_origins: self.active_tool_origins.clone(),
            exclusive: self.exclusive.clone(),
            unions: self.unions.clone(),
            local: self.local.clone(),
            milestones: self.milestones.clone(),
            counters: self.counters.clone(),
            model_requests: self.model_requests.clone(),
            model_request_history_truncated: self.model_request_history_truncated,
            accounted_model_responses: self.accounted_model_responses,
            proven_unsent_model_requests: self.proven_unsent_model_requests,
            latest_dispatched_usage_identity: self.latest_dispatched_usage_identity.clone(),
            prior_dispatched_usage_identity: self.prior_dispatched_usage_identity.clone(),
            active_provider_attempt: None,
            current_request_dispatched_ids: HashSet::new(),
            tool_calls: Vec::new(),
            tool_call_timing_overflow: self.tool_call_timing_overflow,
            detail_archive: None,
            archive_sequence: 0,
            model_detail_archive: None,
            model_archive_sequence: 0,
            unrecorded_tool_result_consumptions: self.unrecorded_tool_result_consumptions,
            tool_closure: ToolClosureLedger::default(),
            queued_durable_tool_result_execution_ids: BTreeSet::new(),
            tool_result_persistence_barrier_failed: self.tool_result_persistence_barrier_failed,
            tool_call_acceptance_sealed: self.tool_call_acceptance_sealed,
            background_tool_process_exits: BTreeMap::new(),
            current_generation_index: self.current_generation_index,
            current_generation_reason: self.current_generation_reason,
            current_generation_purpose: self.current_generation_purpose,
            current_generation_disposition: self.current_generation_disposition,
            current_relevant_state_fingerprint: self.current_relevant_state_fingerprint.clone(),
            current_failure_fingerprint: self.current_failure_fingerprint.clone(),
            next_attempt_kind: self.next_attempt_kind,
            legacy: self.legacy.clone(),
            completed_snapshot: self.completed_snapshot.clone(),
            attributed_client_union_ns: self.attributed_client_union_ns,
            client_critical_phases: self.client_critical_phases.clone(),
            pending_request_setup: self.pending_request_setup.clone(),
            dispatch_ready_snapshot: self.dispatch_ready_snapshot.clone(),
            ready_to_sample_ns: self.ready_to_sample_ns,
            pre_first_model_output: self.pre_first_model_output.clone(),
            tool_output_truncation_pending_continuation: self
                .tool_output_truncation_pending_continuation,
            tool_output_recovery_read_pending_continuation: self
                .tool_output_recovery_read_pending_continuation,
            deterministic_continuation_receipts: self.deterministic_continuation_receipts.clone(),
            deterministic_continuation_receipt_overflow: self
                .deterministic_continuation_receipt_overflow,
            undispatched_generation: self.undispatched_generation.clone(),
            undispatched_continuation_cause: self.undispatched_continuation_cause,
        }
    }
}

/// Adds the derived `wallClockProfile` to a terminal record's existing
/// `performanceObservations`, after its accepted-final tail is attached.
/// Checkpoints and records without that object are left unchanged.
pub fn attach_wall_clock_profile(timing: &mut TurnTiming) {
    if timing
        .activity_timeline
        .as_ref()
        .is_none_or(|timeline| timeline.tail_unknown)
        || !timing
            .performance_observations
            .as_ref()
            .is_some_and(serde_json::Value::is_object)
    {
        return;
    }
    let profile = wall_clock::snapshot(timing);
    if let Some(observations) = timing
        .performance_observations
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        observations.insert("wallClockProfile".to_owned(), profile);
    }
}

/// Reuse the authenticated, bounded artifact store instead of inventing a
/// second side-file lifecycle. Keep inline evidence if durable retention fails.
pub async fn retain_turn_timing_details(
    timing: TurnTiming,
    codex_home: &std::path::Path,
    thread_id: &str,
) -> TurnTiming {
    // The final request may complete after the last sampling checkpoint. Keep
    // the bounded terminal history and its real eviction flag so readers can
    // reconcile checkpoints without losing terminal usage and stream metrics.
    if timing
        .tool_calls
        .iter()
        .all(|call| call.lifecycle_events.is_empty() && call.timer_waits.is_empty())
    {
        return timing;
    }
    let Ok(bytes) = serde_json::to_vec(&timing.tool_calls) else {
        return timing;
    };
    // Small diagnostics already fit inline. A redundant cache write can start
    // a cold whole-store inventory and outlive this function's bounded wait,
    // delaying CLI shutdown even though the complete inline evidence was kept.
    if bytes.len() <= codex_tool_artifacts::LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES {
        return timing;
    }
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    // Retain creation ownership if storage outlives terminal delivery. In
    // particular, do not cancel between creating a file and retention cleanup.
    let artifact = tokio::spawn(async move {
        let codex_tool_artifacts::RawOutputArtifact::Stored {
            id,
            bytes: stored_bytes,
            finalized: true,
            truncated: false,
            ..
        } = codex_tool_artifacts::create_raw_output_artifact(&codex_home, &thread_id, &bytes).await
        else {
            return None;
        };
        if u64::try_from(bytes.len()).ok() != Some(stored_bytes) {
            return None;
        }
        let sha256 = tokio::task::spawn_blocking(move || hex::encode(Sha256::digest(&bytes)))
            .await.ok()?;
        Some(serde_json::json!({
            "schema_version": 1,
            "artifact_id": id.to_string(),
            "owner_thread_id": thread_id,
            "bytes": stored_bytes,
            "sha256": sha256,
        }))
    });
    let mut timing = timing;
    if let Ok(Ok(Some(receipt))) = tokio::time::timeout(TURN_TIMING_STORAGE_TIMEOUT, artifact).await {
        timing.tool_call_details_artifact_id = receipt["artifact_id"].as_str().map(str::to_owned);
        timing.measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion":1}))
            ["toolCallDetails"] = receipt;
        for call in &mut timing.tool_calls {
            call.lifecycle_events.clear();
            call.timer_waits.clear();
        }
    }
    timing
}

const TURN_TIMING_STORAGE_TIMEOUT: Duration = Duration::from_millis(100);

impl TurnTimingState {
    pub fn complete_snapshot(&self, thread_id: &str, turn_id: &str) -> TurnTimingSnapshot {
        use codex_protocol::timing::observations;
        use codex_protocol::timing::process_monotonic_ns;

        let observe = observations::runtime_async_enabled();
        let mut state = self.state();
        let cached = state.completed_snapshot.is_some();
        if !cached { state.measurements.performance.finish(); }
        let sample = self.clock.sample();
        state.retry_decisions.finish(sample.time.monotonic_ns, None);
        // Capture the actual call, excluding lock acquisition and journal I/O.
        let started = observe.then(process_monotonic_ns);
        self.missed_process_wait_attributions
            .fetch_or(PROCESS_WAIT_ATTRIBUTION_SEALED, Ordering::AcqRel);
        if !cached {
            self.drain_projection_timing(&mut state);
        }
        let snapshot = state.complete(sample, /*emit_retry_transition*/ true);
        if let Some(start_ns) = started {
            let end_ns = process_monotonic_ns();
            drop(state);
            let _ = observations::enqueue_runtime(
                "terminal_state_complete",
                thread_id,
                turn_id,
                turn_id,
                serde_json::json!({ "start_ns": start_ns, "end_ns": end_ns, "cached": cached }),
            );
        }
        snapshot
    }

    /// Freeze an observation without terminalizing live timers or task state.
    ///
    /// Scalar aggregates stay cumulative. Per-call details belong only to the
    /// final turn timing; aborted-turn recovery retains their counters instead.
    /// Request, receipt and blocking-interval entries already written unchanged
    /// by an earlier checkpoint of this turn are omitted, as are activity
    /// intervals before the previous checkpoint's last interval and dependency
    /// edges already written.
    pub fn sampling_checkpoint(&self) -> codex_protocol::protocol::SamplingTimingCheckpoint {
        // Serialize checkpoint acquisition with advancement of the delta cursor.
        let mut checkpointed = self.checkpointed_entries.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut observation, tool_closure, sample, cached) = {
            let mut state = self.state();
            self.drain_projection_timing(&mut state);
            let sample = self.clock.sample();
            (
                state.checkpoint_clone(&checkpointed),
                state.tool_closure.snapshot_for_checkpoint(),
                sample,
                state.completed_snapshot.is_some(),
            )
        };
        let mut snapshot = observation.complete(sample, /*emit_retry_transition*/ false);
        // No finish boundary exists yet. Skip terminal graph construction too,
        // rather than rebuilding the cumulative graph at every checkpoint.
        snapshot.activity_timeline.tail_unknown = true;
        let prior_requests = checkpointed.model_sources.iter()
            .map(|request| Arc::as_ptr(&request.0)).collect::<HashSet<_>>();
        let mut timing = snapshot.protocol_timing_with_checkpoint((!cached).then_some(&prior_requests));
        let first_ordinal = u64::from(snapshot.profile.counters.model_request_detail_eviction_count);
        let sources = &snapshot.profile.model_requests;
        let mut ordinals = sources.iter().enumerate().filter_map(|(index, request)| {
            (cached || !prior_requests.contains(&Arc::as_ptr(&request.0)))
                .then_some(first_ordinal + index as u64)
        });
        checkpointed.model_sources.clone_from(sources);
        timing.tool_calls.clear();
        timing.tool_closure = tool_closure;
        {
            let CheckpointedEntries {
                model_requests,
                model_sources: _,
                deterministic_continuation_receipts,
                activity_intervals,
                blocking_intervals,
                closed_interval_ids,
                dependency_edges,
            } = &mut *checkpointed;
            if model_requests.first_key_value().is_some_and(|(&ordinal, _)| ordinal < first_ordinal) {
                *model_requests = model_requests.split_off(&first_ordinal);
            }
            timing.model_requests.retain(|request| {
                let Some(ordinal) = ordinals.next() else { return true; };
                if model_requests.get(&ordinal) == Some(request) {
                    return false;
                }
                model_requests.insert(ordinal, request.clone());
                true
            });
            retain_changed_checkpoint_entries(
                &mut timing.deterministic_continuation_receipts,
                deterministic_continuation_receipts,
                |receipt| (receipt.wire_identity.clone(), receipt.action_bounds_hash.clone()),
            );
            if let Some(timeline) = timing.activity_timeline.as_mut() {
                if cached {
                    retain_new_activity_intervals(&mut timeline.intervals, activity_intervals);
                } else {
                    *activity_intervals = observation.checkpoint_activity_prefix + timeline.intervals.len();
                }
                if let Some(evidence) = timeline.blocking.as_mut() {
                    if cached {
                        evidence.intervals.retain(|interval| !closed_interval_ids.contains(&interval.id));
                    }
                    retain_changed_checkpoint_entries(
                        &mut evidence.intervals, blocking_intervals, |interval| interval.id,
                    );
                    closed_interval_ids.extend(evidence.intervals.iter()
                        .filter(|interval| interval.end_ns.is_some()).map(|interval| interval.id));
                    let total = evidence.dependencies.len();
                    if cached {
                        evidence.dependencies.drain(..(*dependency_edges).min(total));
                        *dependency_edges = total;
                    } else {
                        *dependency_edges += total;
                    }
                }
            }
        }
        codex_protocol::protocol::SamplingTimingCheckpoint {
            observed_at_unix_ms: sample.time.wall_unix_ms,
            tail_unknown: true,
            timing: Box::new(timing),
            runtime_identity: BTreeMap::new(),
            harness_build: None,
            incremental: true,
        }
    }
}

impl TurnTimingStateInner {
    pub(super) fn profile_valid(&self, partition_valid: bool) -> bool {
        self.started_sample.is_some()
            && partition_valid
            && self.counters.invalid_transition_count == 0
            && self.counters.clock_regression_count == 0
            && self.counters.saturation_count == 0
    }

    fn complete(&mut self, sample: ClockSample, emit_retry_transition: bool) -> TurnTimingSnapshot {
        if let Some(snapshot) = self.completed_snapshot.as_ref() {
            return snapshot.clone();
        }
        self.advance(sample.time.monotonic_ns);
        // A turn ending before its last generation dispatched did not run it.
        self.release_undispatched_generation(sample.time.monotonic_ns, emit_retry_transition);
        let started_sample = self.started_sample;
        let inclusive_duration_ns = started_sample
            .map(|started| {
                self.last_monotonic_ns
                    .unwrap_or(started.time.monotonic_ns)
                    .saturating_sub(started.time.monotonic_ns)
            })
            .unwrap_or_default();
        let partition_valid = self.exclusive.total_ns() == inclusive_duration_ns;
        if !partition_valid {
            self.invalid_transition();
        }
        let mut model_requests = self.model_requests.clone();
        for (origin, (_, elapsed_ns)) in &self.active_tool_origins {
            if let Some(request) = model_requests.iter_mut().find(|request| request.owns_generation(*origin)) {
                add_saturating(
                    &mut request.tool_active_union_ns,
                    *elapsed_ns,
                    &mut self.counters.saturation_count,
                );
            }
        }
        let profile_valid = self.profile_valid(partition_valid);
        let profile = TurnTimingProfile {
            measurements: self.measurements.clone(),
            retry_measurements: self.retry_decisions.measurement_snapshot(started_sample.map(|sample| sample.time.monotonic_ns)),
            schema_version: TIMING_SCHEMA_VERSION,
            started: started_sample.is_some(),
            profile_valid,
            classification_complete: self.exclusive.unclassified_ns == 0,
            inclusive_duration_ns,
            machine_duration_ns: inclusive_duration_ns
                .saturating_sub(self.exclusive.interactive_only_wait_ns),
            exclusive: self.exclusive.clone(),
            unions: self.unions.clone(),
            local: self.local.clone(),
            milestones: self.milestones.clone(),
            counters: self.counters.clone(),
            model_requests,
            model_request_history_truncated: self.model_request_history_truncated,
            tool_calls: self.tool_calls.clone(),
            tool_call_timing_overflow: self.tool_call_timing_overflow,
            tool_closure: self.tool_closure.snapshot(),
            deterministic_continuation_receipts: self
                .deterministic_continuation_receipts
                .values()
                .cloned()
                .collect(),
            deterministic_continuation_receipt_overflow: self
                .deterministic_continuation_receipt_overflow,
            pre_first_model_output: self.pre_first_model_output.clone(),
        };
        let legacy_profile = self
            .legacy
            .complete(self.last_monotonic_ns.unwrap_or(sample.time.monotonic_ns));
        let snapshot = TurnTimingSnapshot {
            activity_timeline: codex_protocol::timing::TurnTimingTimeline {
                duration_ns: u64::try_from(inclusive_duration_ns).unwrap_or(u64::MAX),
                coverage_complete: profile_valid && self.activity_timeline.dropped_intervals == 0,
                coverage_including_coarse_complete: Some(profile_valid),
                open_process_count: self.activity.observed_processes,
                ..self.activity_timeline.clone()
            },
            credit_delta: match self.credit_balance {
                CreditBalanceWindow::Account {
                    start: Some(start),
                    end: Some(end),
                } => Some(credit_delta_text(start - end)),
                _ => None,
            },
            started_at_unix_ms: started_sample.map(|started| started.time.wall_unix_ms),
            completed_at_unix_ms: started_sample.map(|_| sample.time.wall_unix_ms),
            completed_at_unix_secs: started_sample.map(|_| sample.time.wall_unix_ms / 1_000),
            duration_ms: started_sample.map(|_| u128_to_i64_ms(inclusive_duration_ns)),
            time_to_first_token_ms: self.milestones.first_model_content_ns.map(u128_to_i64_ms),
            legacy_profile,
            profile,
        };
        self.completed_snapshot = Some(snapshot.clone());
        snapshot
    }
}
