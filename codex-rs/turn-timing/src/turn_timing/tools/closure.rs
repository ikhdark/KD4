use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_protocol::protocol::SamplingGenerationId;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTimingToolCallIdentity;
use codex_protocol::protocol::TurnTimingToolCallSource;
use codex_protocol::protocol::TurnTimingToolClosure;

use super::{MAX_TOOL_CALL_TIMINGS, tool_counts_as_useful_first_action};
use crate::turn_timing::{ArchiveEvent, ArchiveProducer, TurnTimingState, u128_to_u64_ms};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::turn_timing) struct ToolClosureEntry {
    pub(in crate::turn_timing) identity: Arc<TurnTimingToolCallIdentity>,
    pub(in crate::turn_timing) accepted_at_ns: Option<u128>,
    timing_paired: bool,
    terminal: bool,
    persisted: bool,
    /// The exact exec/wait packet that carried this settled nested call.
    delivering_projection: Option<ToolExecutionId>,
}

impl ToolClosureEntry {
    fn new(identity: Arc<TurnTimingToolCallIdentity>) -> Self {
        Self {
            identity,
            accepted_at_ns: None,
            timing_paired: false,
            terminal: false,
            persisted: false,
            delivering_projection: None,
        }
    }
}

/// Readiness tallies for accepted entries only. The ledger still owns all
/// entries and builds diagnostics from them when a snapshot is requested.
#[derive(Clone, Copy, Debug, Default)]
struct ToolClosurePending {
    timing: usize,
    terminal: usize,
    persistence: usize,
    delivery: usize,
}

impl ToolClosurePending {
    fn for_entry(entry: &ToolClosureEntry) -> Self {
        Self {
            timing: usize::from(!entry.timing_paired),
            terminal: usize::from(!entry.terminal),
            persistence: usize::from(!entry.persisted),
            delivery: usize::from(
                !entry.persisted
                    && (entry.identity.source != TurnTimingToolCallSource::CodeMode
                        || entry.delivering_projection.is_some()),
            ),
        }
    }

    fn update(&mut self, previous: Self, entry: &ToolClosureEntry) {
        let current = Self::for_entry(entry);
        self.timing = self.timing - previous.timing + current.timing;
        self.terminal = self.terminal - previous.terminal + current.terminal;
        self.persistence = self.persistence - previous.persistence + current.persistence;
        self.delivery = self.delivery - previous.delivery + current.delivery;
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::turn_timing) struct ToolClosureLedger {
    pub(in crate::turn_timing) entries: BTreeMap<ToolExecutionId, ToolClosureEntry>,
    pending: ToolClosurePending,
    // Collision buckets reference the same immutable identity as entries.
    call_index: BTreeMap<u64, Vec<Arc<TurnTimingToolCallIdentity>>>,
    // Code Mode wire IDs include the originating cell. Keep ambiguous IDs
    // ambiguous through persistence so a replay cannot bind a different child.
    nested_call_index: BTreeMap<String, Option<ToolExecutionId>>,
    checkpoint_unresolved: BTreeSet<ToolExecutionId>,
    nested_by_projection: BTreeMap<ToolExecutionId, Vec<ToolExecutionId>>,
    call_key_hasher: std::collections::hash_map::RandomState,
    orphan_calls: BTreeMap<ToolExecutionId, ToolClosureEntry>,
    duplicate_call_id_count: u32,
    duplicate_acceptance_count: u32,
    duplicate_timing_count: u32,
    duplicate_persistence_count: u32,
}

impl ToolClosureLedger {
    fn call_key(
        &self,
        call_id: &str,
        generation: &SamplingGenerationId,
        source: TurnTimingToolCallSource,
    ) -> u64 {
        std::hash::BuildHasher::hash_one(
            &self.call_key_hasher,
            (
                generation.0.as_str(),
                source == TurnTimingToolCallSource::CodeMode,
                call_id,
            ),
        )
    }

    fn accepted_call(
        &self,
        call_id: &str,
        generation: &SamplingGenerationId,
        source: TurnTimingToolCallSource,
    ) -> Option<&TurnTimingToolCallIdentity> {
        self.call_index
            .get(&self.call_key(call_id, generation, source))?
            .iter()
            .map(Arc::as_ref)
            .find(|identity| {
                identity.call_id == call_id
                    && &identity.sampling_generation_id == generation
                    && identity.source == source
            })
    }

    fn has_accepted_call(
        &self, call_id: &str, generation: &SamplingGenerationId, source: TurnTimingToolCallSource,
    ) -> bool {
        self.accepted_call(call_id, generation, source).is_some()
    }

    fn update_checkpoint_unresolved(index: &mut BTreeSet<ToolExecutionId>, entry: &ToolClosureEntry) {
        if entry.timing_paired && entry.terminal {
            index.remove(&entry.identity.execution_id);
        } else {
            index.insert(entry.identity.execution_id.clone());
        }
    }

    fn reject_duplicate_call_id(
        &mut self,
        call_id: &str,
        sampling_generation_id: &SamplingGenerationId,
        source: TurnTimingToolCallSource,
    ) -> bool {
        let duplicate = self.has_accepted_call(call_id, sampling_generation_id, source);
        if duplicate {
            self.duplicate_call_id_count = self.duplicate_call_id_count.saturating_add(1);
        }
        duplicate
    }

    fn register_accepted(&mut self, identity: TurnTimingToolCallIdentity) -> bool {
        let execution_id = identity.execution_id.clone();
        if self.entries.contains_key(&execution_id) {
            self.duplicate_acceptance_count = self.duplicate_acceptance_count.saturating_add(1);
            return true;
        }
        if self.has_accepted_call(
            &identity.call_id,
            &identity.sampling_generation_id,
            identity.source,
        ) {
            self.duplicate_call_id_count = self.duplicate_call_id_count.saturating_add(1);
            return false;
        }
        let key = self.call_key(
            &identity.call_id,
            &identity.sampling_generation_id,
            identity.source,
        );
        let identity = Arc::new(identity);
        let entry = match self.orphan_calls.remove(&execution_id) {
            Some(mut entry) => {
                entry.identity = Arc::clone(&identity);
                entry
            }
            None => ToolClosureEntry::new(Arc::clone(&identity)),
        };
        self.call_index.entry(key).or_default().push(identity);
        // Promoted orphans contribute their existing flags with the accepted identity.
        self.pending.update(ToolClosurePending::default(), &entry);
        Self::update_checkpoint_unresolved(&mut self.checkpoint_unresolved, &entry);
        if entry.identity.source == TurnTimingToolCallSource::CodeMode {
            self.nested_call_index.entry(entry.identity.call_id.clone())
                .and_modify(|owner| *owner = None)
                .or_insert_with(|| Some(execution_id.clone()));
        }
        self.entries.insert(execution_id, entry);
        true
    }

    pub(in crate::turn_timing) fn record_timing(&mut self, identity: TurnTimingToolCallIdentity, terminal: bool) {
        let execution_id = identity.execution_id.clone();
        let (entry, accepted) = if let Some(entry) = self.entries.get_mut(&execution_id) {
            (entry, true)
        } else {
            (
                self.orphan_calls
                    .entry(execution_id)
                    .or_insert_with(|| ToolClosureEntry::new(Arc::new(identity))),
                false,
            )
        };
        let previous = accepted.then(|| ToolClosurePending::for_entry(entry));
        if entry.timing_paired {
            self.duplicate_timing_count = self.duplicate_timing_count.saturating_add(1);
        } else {
            entry.timing_paired = true;
        }
        entry.terminal |= terminal;
        if let Some(previous) = previous {
            self.pending.update(previous, entry);
            Self::update_checkpoint_unresolved(&mut self.checkpoint_unresolved, entry);
        }
    }

    fn record_persisted(&mut self, identity: TurnTimingToolCallIdentity) {
        let execution_id = identity.execution_id.clone();
        let (entry, accepted) = if let Some(entry) = self.entries.get_mut(&execution_id) {
            (entry, true)
        } else {
            (
                self.orphan_calls
                    .entry(execution_id)
                    .or_insert_with(|| ToolClosureEntry::new(Arc::new(identity))),
                false,
            )
        };
        let previous = accepted.then(|| ToolClosurePending::for_entry(entry));
        if entry.persisted {
            self.duplicate_persistence_count = self.duplicate_persistence_count.saturating_add(1);
        } else {
            entry.persisted = true;
        }
        // A durably persisted direct result is a terminal outcome even when a
        // failed task join prevented its dispatch guard from recording one.
        entry.terminal = true;
        if let Some(previous) = previous {
            self.pending.update(previous, entry);
            Self::update_checkpoint_unresolved(&mut self.checkpoint_unresolved, entry);
        }
    }

    fn record_nested_projection_persisted(&mut self, projection: &TurnTimingToolCallIdentity) {
        let Some(children) = self.nested_by_projection.remove(&projection.execution_id) else {
            return;
        };
        for id in children {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            let previous = ToolClosurePending::for_entry(entry);
            if entry.persisted {
                self.duplicate_persistence_count =
                    self.duplicate_persistence_count.saturating_add(1);
            } else {
                entry.persisted = true;
            }
            // Nested CodeMode results are carried inside their owning direct
            // call's canonical projection, or inside the later `wait`
            // projection that delivered them. Once that projection is
            // persisted, every child represented by it has a terminal
            // model-visible outcome even if cancellation dropped the child
            // future before its timing guard could attach an explicit outcome
            // label.
            entry.terminal = true;
            self.pending.update(previous, entry);
            Self::update_checkpoint_unresolved(&mut self.checkpoint_unresolved, entry);
        }
    }

    /// Packet formation, not generation membership or acknowledgment time,
    /// determines which nested outcomes a direct result can attest.
    fn bind_nested_results_to_projection(
        &mut self,
        projection_execution_id: &ToolExecutionId,
        delivered_call_ids: &[String],
    ) {
        for call_id in delivered_call_ids {
            let Some(Some(id)) = self.nested_call_index.get(call_id) else {
                // Missing or ambiguous wire identity is not proof of custody.
                continue;
            };
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            if entry.persisted || entry.delivering_projection.is_some() {
                continue;
            }
            let previous = ToolClosurePending::for_entry(entry);
            entry.delivering_projection = Some(projection_execution_id.clone());
            self.pending.update(previous, entry);
            self.nested_by_projection.entry(projection_execution_id.clone())
                .or_default().push(id.clone());
        }
    }

    fn record_persisted_execution(&mut self, execution_id: &ToolExecutionId) {
        let Some(identity) = self
            .entries
            .get(execution_id)
            .filter(|entry| {
                entry.identity.source == TurnTimingToolCallSource::Direct && !entry.persisted
            })
            .map(|entry| entry.identity.as_ref().clone())
        else {
            return;
        };
        self.record_nested_projection_persisted(&identity);
        self.record_persisted(identity);
    }

    fn repair_persisted_terminal_entries_missing_timing(&mut self) -> u32 {
        let mut repaired = 0_u32;
        for entry in self
            .entries
            .values_mut()
            .filter(|entry| entry.persisted && entry.terminal && !entry.timing_paired)
        {
            // Durable missing-output repair is authoritative evidence that the
            // accepted call reached a terminal projection. A dropped dispatch
            // guard may have lost only the timing-pair bit; restoring that bit
            // must not erase duplicates, orphans, overflow, or missing output.
            let previous = ToolClosurePending::for_entry(entry);
            entry.timing_paired = true;
            self.pending.update(previous, entry);
            Self::update_checkpoint_unresolved(&mut self.checkpoint_unresolved, entry);
            repaired = repaired.saturating_add(1);
        }
        repaired
    }

    fn lifecycle_closed(&self) -> bool {
        self.orphan_calls.is_empty()
            && self.pending.timing == 0
            && self.pending.terminal == 0
            && self.pending.persistence == 0
    }

    fn no_delivery_pending(&self) -> bool {
        // After sealing, fully terminal direct calls cannot deliver a new
        // projection for an unbound nested result. Return that evidence gap
        // without marking it closed. Preserve the snapshot's u32 count
        // comparisons for this early return (unlike full lifecycle closure).
        let accepted = self.entries.len();
        let minimum = accepted.min(u32::MAX as usize);
        // Sealing prevents orphan promotion. Keep the gap in the receipt,
        // but don't wait for a producer that cannot resolve it.
        accepted - self.pending.timing >= minimum
            && accepted - self.pending.terminal >= minimum
            && self.pending.delivery == 0
    }

    pub(in crate::turn_timing) fn snapshot(&self) -> TurnTimingToolClosure {
        self.snapshot_with_checkpoint_filter(false)
    }

    pub(in crate::turn_timing) fn snapshot_for_checkpoint(&self) -> TurnTimingToolClosure {
        self.snapshot_with_checkpoint_filter(true)
    }

    fn snapshot_with_checkpoint_filter(&self, checkpoint: bool) -> TurnTimingToolClosure {
        let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        let accepted = self.entries.len();
        let timing_paired_count = accepted - self.pending.timing;
        let terminal_count = accepted - self.pending.terminal;
        let persisted_count = accepted - self.pending.persistence;
        let all_settled = self.pending.timing == 0
            && self.pending.terminal == 0 && self.pending.persistence == 0;
        let unresolved_calls = if checkpoint {
            self.checkpoint_unresolved.iter().filter_map(|id| self.entries.get(id))
                .map(|entry| entry.identity.as_ref().clone()).collect()
        } else {
            self.entries.values().filter(|entry| !(entry.timing_paired && entry.terminal && entry.persisted))
                .map(|entry| entry.identity.as_ref().clone()).collect()
        };
        let (mut orphan_timing_count, mut orphan_persistence_count) = (0usize, 0usize);
        let mut orphan_calls = Vec::new();
        for entry in self.orphan_calls.values() {
            orphan_timing_count += usize::from(entry.timing_paired);
            orphan_persistence_count += usize::from(entry.persisted);
            orphan_calls.push(entry.identity.as_ref().clone());
        }
        let complete = all_settled
            && orphan_calls.is_empty()
            && self.duplicate_call_id_count == 0
            && self.duplicate_acceptance_count == 0
            && self.duplicate_timing_count == 0
            && self.duplicate_persistence_count == 0;
        TurnTimingToolClosure {
            measurement_available: true,
            accepted_count: count(self.entries.len()),
            timing_paired_count: count(timing_paired_count),
            terminal_count: count(terminal_count),
            persisted_count: count(persisted_count),
            duplicate_call_id_count: self.duplicate_call_id_count,
            duplicate_acceptance_count: self.duplicate_acceptance_count,
            duplicate_timing_count: self.duplicate_timing_count,
            duplicate_persistence_count: self.duplicate_persistence_count,
            orphan_timing_count: count(orphan_timing_count),
            orphan_persistence_count: count(orphan_persistence_count),
            // The authoritative ledger retains every entry; only detail rows are capped.
            overflow_count: 0,
            unresolved_calls,
            orphan_calls,
            complete,
        }
    }
}

impl TurnTimingState {
    /// Registers one exact direct or nested execution at the point where the
    /// runtime accepts ownership of it. Completion and abort publication use
    /// this ledger rather than aggregate call counts.
    pub fn try_record_accepted_tool_call(
        &self,
        call_id: &str,
        execution_id: &ToolExecutionId,
        source: TurnTimingToolCallSource,
        parent_call_id: Option<&str>,
        tool_name: &str,
    ) -> bool {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() || state.tool_call_acceptance_sealed {
            state.invalid_transition();
            return false;
        }
        let sampling_generation_id = SamplingGenerationId(
            state
                .current_generation_index
                .map(|index| format!("generation-{index}"))
                .unwrap_or_else(|| "generation-pending".to_string()),
        );
        let observation_generation = codex_protocol::timing::observations::enabled()
            .then(|| sampling_generation_id.0.clone());
        let is_new = !state.tool_closure.entries.contains_key(execution_id);
        let accepted = state
            .tool_closure
            .register_accepted(TurnTimingToolCallIdentity {
                call_id: call_id.to_string(),
                execution_id: execution_id.clone(),
                source,
                parent_call_id: parent_call_id.map(str::to_string),
                sampling_generation_id,
            });
        if accepted && is_new {
            state.measurements.app_server.request(&execution_id.0, sample.time.monotonic_ns);
            if let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) {
                // A new acceptance just inserted this entry; record a missing one
                // as an invalid ledger transition rather than panicking.
                match state.tool_closure.entries.get_mut(execution_id) {
                    Some(entry) => entry.accepted_at_ns = Some(elapsed_ns),
                    None => state.invalid_transition(),
                }
                state
                    .milestones
                    .first_tool_accepted_ns
                    .get_or_insert(elapsed_ns);
                if tool_counts_as_useful_first_action(tool_name) {
                    state
                        .milestones
                        .first_useful_tool_accepted_ns
                        .get_or_insert(elapsed_ns);
                }
            }
            state.counters.tool_call_count = state.counters.tool_call_count.saturating_add(1);
            if let Some(generation_index) = state.current_generation_index
                && let Some(request) = state.model_requests.iter_mut().find(|request| {
                    request.generation_index == generation_index
                        && request.generation_owner
                })
            {
                request.tool_call_count = request.tool_call_count.saturating_add(1);
            }
        }
        drop(state);
        if accepted {
            if is_new && let Some(generation) = observation_generation {
            self.observe_runtime("tool_accepted", &execution_id.0, serde_json::json!({
                "call_id":call_id, "parent_call_id":parent_call_id, "source":source,
                "tool":tool_name, "owner_at_ns":sample.time.monotonic_ns,
                "generation_id":generation}));
            }
            self.signal_tool_closure_changed();
        }
        accepted
    }

    pub fn reject_duplicate_tool_call_id_if_accepted(
        &self,
        call_id: &str,
        source: TurnTimingToolCallSource,
    ) -> bool {
        let mut state = self.state();
        let sampling_generation_id = SamplingGenerationId(
            state
                .current_generation_index
                .map(|index| format!("generation-{index}"))
                .unwrap_or_else(|| "generation-pending".to_string()),
        );
        let duplicate =
            state
                .tool_closure
                .reject_duplicate_call_id(call_id, &sampling_generation_id, source);
        drop(state);
        if duplicate {
            self.signal_tool_closure_changed();
        }
        duplicate
    }

    pub fn record_tool_call_acceptance_closed(&self) {
        self.state().tool_call_acceptance_sealed = true;
        self.signal_tool_closure_changed();
    }

    pub fn repair_terminal_tool_timing_after_durable_projection(&self) -> u32 {
        let mut state = self.state();
        if !state.tool_call_acceptance_sealed || state.completed_snapshot.is_some() {
            return 0;
        }
        let repaired = state
            .tool_closure
            .repair_persisted_terminal_entries_missing_timing();
        drop(state);
        if repaired > 0 {
            self.signal_tool_closure_changed();
        }
        repaired
    }

    pub async fn wait_for_tool_closure_after_seal(&self) -> TurnTimingToolClosure {
        loop {
            let changed = self.tool_closure_changed.notified();
            {
                let state = self.state();
                if state.tool_call_acceptance_sealed
                    && (state.tool_result_persistence_barrier_failed
                        || state.tool_closure.lifecycle_closed()
                        || (state.queued_durable_tool_result_execution_ids.is_empty()
                            && state.tool_closure.no_delivery_pending()))
                {
                    return state.tool_closure.snapshot();
                }
            }
            changed.await;
        }
    }

    pub(in crate::turn_timing) fn signal_tool_closure_changed(&self) {
        self.tool_closure_changed.notify_waiters();
        self.tool_closure_changed.notify_one();
    }

    /// Records the point at which a direct tool result has been inserted into
    /// model-visible history. This is intentionally separate from durable
    /// rollout persistence.
    pub async fn record_tool_outputs_model_visible<'a>(
        &self,
        call_ids: impl Iterator<Item = &'a str> + Send,
    ) {
        // Keep the existing async observer interface, but diagnostic I/O must
        // not hold up the publication of the already-committed tool result.
        for call_id in call_ids {
            self.record_tool_output_model_visible(call_id);
        }
    }

    pub fn record_tool_result_executions_model_visible(&self, executions: &[ToolExecutionId]) {
        for id in executions {
            self.record_direct_output_model_visible(None, Some(id));
        }
    }

    pub fn record_tool_output_model_visible(&self, call_id: &str) {
        self.record_direct_output_model_visible(Some(call_id), None);
    }

    fn record_direct_output_model_visible(&self, call_id: Option<&str>, known_id: Option<&ToolExecutionId>) {
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        let model_visible_at_ms = state
            .elapsed_since_start(sample.time.monotonic_ns)
            .map(u128_to_u64_ms);
        let generation = SamplingGenerationId(state.current_generation_index
            .map(|index| format!("generation-{index}"))
            .unwrap_or_else(|| "generation-pending".into()));
        let execution_id = if let Some(known_id) = known_id {
            if !state.tool_closure.entries.get(known_id)
                .is_some_and(|entry| entry.identity.source == TurnTimingToolCallSource::Direct)
            {
                return;
            }
            Some(known_id.clone())
        } else {
            call_id.and_then(|call_id| state.tool_closure.accepted_call(
                call_id, &generation, TurnTimingToolCallSource::Direct,
            )).map(|identity| identity.execution_id.clone())
        };
        let mut candidates = state.tool_calls.iter_mut().filter(|tool_call| {
            tool_call.source == TurnTimingToolCallSource::Direct
                && execution_id.as_ref().map_or_else(
                    || call_id == Some(tool_call.call_id.as_str())
                        && tool_call.sampling_generation_id == generation,
                    |id| &tool_call.execution_id == id,
                )
        });
        if let Some(tool_call) = candidates.next() {
            if candidates.next().is_none() && tool_call.output_model_visible_at_ms.is_none() {
                tool_call.output_model_visible_at_ms = model_visible_at_ms;
            }
        } else if execution_id.is_some() && state.tool_calls.len() >= MAX_TOOL_CALL_TIMINGS {
            // The capped row cannot carry this result's consumption edge.
            state.unrecorded_tool_result_consumptions =
                state.unrecorded_tool_result_consumptions.saturating_add(1);
            state.archive_record(&mut archive, false, || ArchiveEvent::ModelVisible { execution_id, at_ms: model_visible_at_ms });
        }
    }

    /// Resolve wire IDs while their producing generation is still current, before
    /// yielding to persistence. A later generation may reuse the same wire ID.
    pub fn tool_result_execution_id(&self, call_id: &str) -> Option<ToolExecutionId> {
        let state = self.state();
        let generation = SamplingGenerationId(state.current_generation_index
            .map(|index| format!("generation-{index}"))
            .unwrap_or_else(|| "generation-pending".into()));
        state.tool_closure.accepted_call(call_id, &generation, TurnTimingToolCallSource::Direct)
            .map(|identity| identity.execution_id.clone())
    }

    /// Binds only settled calls in the frozen packet, while its producing
    /// direct call's generation is still current.
    pub fn record_code_mode_projection_delivery(
        &self,
        projection_call_id: &str,
        delivered_call_ids: &[String],
    ) {
        let Some(projection_execution_id) = self.tool_result_execution_id(projection_call_id) else {
            return;
        };
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        state
            .tool_closure
            .bind_nested_results_to_projection(&projection_execution_id, delivered_call_ids);
    }

    pub fn record_tool_result_executions_persisted(&self, executions: &[ToolExecutionId]) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        for execution in executions {
            state
                .queued_durable_tool_result_execution_ids
                .remove(execution);
            state.tool_closure.record_persisted_execution(execution);
        }
        // An empty flush or another call's successful write cannot repair an
        // earlier failed append. Keep waiters released until every accepted
        // result has actually crossed the durability boundary.
        if state.tool_closure.pending.persistence == 0 {
            state.tool_result_persistence_barrier_failed = false;
        }
        drop(state);
        self.signal_tool_closure_changed();
    }

    pub fn record_tool_result_executions_queued(&self, executions: &[ToolExecutionId]) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        state
            .queued_durable_tool_result_execution_ids
            .extend(executions.iter().cloned());
    }

    pub fn queued_tool_result_executions(&self) -> Vec<ToolExecutionId> {
        self.state()
            .queued_durable_tool_result_execution_ids
            .iter()
            .cloned()
            .collect()
    }

    /// Records that the terminal rollout barrier failed. This releases closure waiters without
    /// attesting that any queued result crossed the durability boundary.
    pub fn record_tool_result_persistence_barrier_failed(&self) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        state.tool_result_persistence_barrier_failed = true;
        drop(state);
        self.signal_tool_closure_changed();
    }
}
