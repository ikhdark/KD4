use super::bounded_owner_failure;
use super::digest;
use super::OperationAttempt;
use super::OperationAttemptAdvisory;
use super::ProcessResolution;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::BuildHasher;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::OnceLock;

const INDEX_INITIALIZED: &str = "operation index was initialized";

/// Share untouched operations across copy-on-write tool-history snapshots.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct OperationAttempts(Arc<AttemptArchive>);

const ATTEMPT_PAGE_SIZE: usize = 256;
const ATTEMPT_INDEX_SHARDS: usize = 64;

/// Store positions as before, but share sealed pages between archive
/// snapshots. Only the partly filled tail can detach and copy record refs.
#[derive(Clone, Debug, Default)]
struct AttemptPages {
    pages: Vec<Arc<Vec<Arc<OperationAttempt>>>>,
    len: usize,
}

impl AttemptPages {
    fn push(&mut self, attempt: Arc<OperationAttempt>) {
        if self.len.is_multiple_of(ATTEMPT_PAGE_SIZE) {
            self.pages.push(Arc::new(Vec::new()));
        }
        Arc::make_mut(self.pages.last_mut().unwrap_or_else(|| unreachable!("an append has a page"))).push(attempt);
        self.len += 1;
    }

    fn iter(&self) -> impl Iterator<Item = &Arc<OperationAttempt>> {
        self.pages.iter().flat_map(|page| page.iter())
    }

    fn get(&self, position: usize) -> &Arc<OperationAttempt> {
        &self.pages[position / ATTEMPT_PAGE_SIZE][position % ATTEMPT_PAGE_SIZE]
    }

    fn release_shortened_recovery(&mut self, position: usize) {
        let attempt = self.get(position);
        if attempt.is_shortened() && attempt.original_failure.is_some() {
            let page = Arc::make_mut(&mut self.pages[position / ATTEMPT_PAGE_SIZE]);
            Arc::make_mut(&mut page[position % ATTEMPT_PAGE_SIZE]).original_failure = None;
        }
    }
}

impl Serialize for AttemptPages {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;

        // Keep the old ordered checkpoint array; pages are a live detail.
        let mut output = serializer.serialize_seq(Some(self.len))?;
        for attempt in self.iter() {
            output.serialize_element(attempt)?;
        }
        output.end()
    }
}

impl<'de> Deserialize<'de> for AttemptPages {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let attempts = Vec::<Arc<OperationAttempt>>::deserialize(deserializer)?;
        let mut pages = Self::default();
        for attempt in attempts {
            pages.push(attempt);
        }
        Ok(pages)
    }
}

/// The live summaries hold positions, never copies of owner diagnostics.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
struct AttemptArchive {
    attempts: AttemptPages,
    #[serde(skip)]
    index: OnceLock<AttemptIndex>,
}

impl AttemptArchive {
    fn index(&self, operation: &str) -> &AttemptIndex {
        self.index.get_or_init(|| {
            let mut index = AttemptIndex::default();
            for (position, attempt) in self.attempts.iter().enumerate() {
                index.insert_identity(attempt);
                // Legacy advisory lookup checked both the bucket and record.
                if attempt.operation == operation {
                    let _ = index.record_input(attempt, position);
                }
            }
            index
        })
    }
}

impl OperationAttempts {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<OperationAttempt>> {
        self.0.attempts.iter()
    }

    pub(crate) fn pending(&self, operation: &str) -> impl Iterator<Item = &OperationAttempt> {
        self.0.index(operation).pending_positions().into_iter()
            .map(|position| self.0.attempts.get(position).as_ref())
    }

    fn needs_shortening(&self, operation: &str) -> bool {
        if self.iter().any(|attempt| attempt.needs_shortening()) {
            return true;
        }
        // Shortening also clears exact failures that no longer own recovery.
        let mut shortened_recovery = self.iter().enumerate().filter_map(|(index, attempt)| {
            (attempt.is_shortened() && attempt.original_failure.is_some()).then_some(index)
        });
        let Some(first) = shortened_recovery.next() else {
            return false;
        };
        let pending = self.0.index(operation).pending_positions();
        !pending.contains(&first) || shortened_recovery.any(|index| !pending.contains(&index))
    }

    /// Shortens the large records that an older build left complete.
    pub(crate) fn shorten(&mut self, operation: &str) {
        if !self.needs_shortening(operation) {
            return;
        }
        for page in &mut Arc::make_mut(&mut self.0).attempts.pages {
            let oversized = page.iter().enumerate()
                .filter_map(|(index, attempt)| attempt.needs_shortening().then_some(index))
                .collect::<Vec<_>>();
            if !oversized.is_empty() {
                let page = Arc::make_mut(page);
                for position in oversized {
                    Arc::make_mut(&mut page[position]).shorten_if_large();
                }
            }
        }
        let pending = self.0.index(operation).pending_positions();
        let archive = Arc::make_mut(&mut self.0);
        for position in 0..archive.attempts.len {
            if !pending.contains(&position) {
                archive.attempts.release_shortened_recovery(position);
            }
        }
    }

    /// Forgets where an older build kept full records, in a file that another thread owns.
    pub(crate) fn drop_archive_locators(&mut self) {
        if self.iter().all(|attempt| attempt.archived_original.is_none()) {
            return;
        }
        for page in &mut Arc::make_mut(&mut self.0).attempts.pages {
            for attempt in Arc::make_mut(page) {
                if attempt.archived_original.is_some() {
                    Arc::make_mut(attempt).archived_original = None;
                }
            }
        }
    }

    pub(crate) fn record(&mut self, attempt: &OperationAttempt) -> bool {
        if self.0.index(&attempt.operation).contains_identity(attempt) {
            return false;
        }
        let archive = Arc::make_mut(&mut self.0);
        let Some(index) = archive.index.get_mut() else {
            unreachable!("{INDEX_INITIALIZED}");
        };
        index.insert_identity(attempt);
        if let Some(resolved) = index.record_input(attempt, archive.attempts.len) {
            archive.attempts.release_shortened_recovery(resolved);
        }
        archive.attempts.push(Arc::new(attempt.clone()));
        true
    }

    pub(crate) fn resolve_process_collection(
        &mut self,
        operation: &str,
        continuation: &OperationAttempt,
    ) {
        let Some(receipt) = continuation.process_collection.as_ref() else {
            return;
        };
        let archive = &self.0;
        // Each backend bucket contains one strategy. Only a launch can be
        // resolved by collection; process exit says nothing about whether a
        // particular ambiguous write/close/terminate request was applied.
        if !archive.attempts.iter().next().is_some_and(|first| first.strategy.namespace.is_none() && first.strategy.name == "exec_command") {
            return;
        }
        let mut matching = Vec::new();
        for position in archive.index(operation).unresolved_effect_positions() {
            let origin = archive.attempts.get(position);
            if origin.thread_id != continuation.thread_id {
                continue;
            }
            let Some(owner) = origin.original_failure.as_ref() else {
                continue;
            };
            let [handle] = owner.live_operations.as_slice() else {
                continue;
            };
            if handle.process_interaction_arguments().is_some()
                && digest(handle.arguments.clone()) == receipt.handle_digest {
                matching.push(position);
            }
        }
        if matching.is_empty() {
            return;
        }
        let archive = Arc::make_mut(&mut self.0);
        let Some(index) = archive.index.get_mut() else {
            unreachable!("{INDEX_INITIALIZED}");
        };
        for position in matching {
            let origin = archive.attempts.get(position);
            let Some(revision) = origin.input_revision.as_deref() else {
                unreachable!("indexed effective input");
            };
            index.remove_unresolved_effect(origin, revision, position);
            let page = Arc::make_mut(&mut archive.attempts.pages[position / ATTEMPT_PAGE_SIZE]);
            Arc::make_mut(&mut page[position % ATTEMPT_PAGE_SIZE]).owner_resolution =
                Some(ProcessResolution {
                    collector_call_id: continuation.call_id.clone(),
                    exit_code: receipt.exit_code,
                });
            archive.attempts.release_shortened_recovery(position);
        }
    }

    pub(crate) fn advisory_for(
        previous: Option<&Self>,
        attempt: &OperationAttempt,
    ) -> OperationAttemptAdvisory {
        let (Some(previous), Some(revision)) = (previous, attempt.input_revision.as_deref()) else {
            return attempt.advisory(None, None, None, None);
        };
        let index = previous.0.index(&attempt.operation);
        let input = index.by_input.get(revision).and_then(|shard| shard.get(revision));
        let state = index.matching_state(revision, attempt);
        let pending = index.unresolved_effect(revision, attempt)
            .or_else(|| state.and_then(|state| state.pending_recovery));
        attempt.advisory(Some(&previous.0.attempts), input, state, pending)
    }
}

/// Shards detach independently. Shard complete identities rather than just
/// their thread or input prefix, which can be common to every attempt.
#[derive(Clone, Debug)]
struct AttemptIndexShards<T> {
    seed: std::hash::RandomState,
    shards: [Option<Arc<T>>; ATTEMPT_INDEX_SHARDS],
}

impl<T> Default for AttemptIndexShards<T> {
    fn default() -> Self {
        Self { seed: Default::default(), shards: std::array::from_fn(|_| None) }
    }
}

impl<T> AttemptIndexShards<T> {
    fn shard(&self, key: &(impl Hash + ?Sized)) -> usize {
        self.seed.hash_one(key) as usize % ATTEMPT_INDEX_SHARDS
    }

    fn get(&self, key: &(impl Hash + ?Sized)) -> Option<&T> {
        self.shards[self.shard(key)].as_deref()
    }
}

impl<T: Clone + Default> AttemptIndexShards<T> {
    fn get_mut(&mut self, key: &(impl Hash + ?Sized)) -> &mut T {
        let index = self.shard(key);
        Arc::make_mut(self.shards[index].get_or_insert_with(|| Arc::new(T::default())))
    }
}

type AttemptStateLookup = BTreeMap<String, BTreeMap<String, BTreeMap<String, AttemptStateHistory>>>;
type UnresolvedEffectLookup = BTreeMap<String, BTreeMap<String, BTreeSet<usize>>>;

#[derive(Clone, Debug, Default)]
struct AttemptIndex {
    calls_by_thread: AttemptIndexShards<BTreeMap<String, BTreeSet<String>>>,
    by_input: AttemptIndexShards<BTreeMap<String, AttemptInputHistory>>,
    by_state: AttemptIndexShards<AttemptStateLookup>,
    // The attempt archive already scopes this index to a strategy/backend.
    // Neither observed state nor configuration is evidence of resolution.
    unresolved_effects: AttemptIndexShards<UnresolvedEffectLookup>,
}

impl AttemptIndex {
    fn contains_identity(&self, attempt: &OperationAttempt) -> bool {
        self.calls_by_thread
            .get(&(&attempt.thread_id, &attempt.call_id))
            .and_then(|shard| shard.get(&attempt.thread_id))
            .is_some_and(|calls| calls.contains(&attempt.call_id))
    }

    fn insert_identity(&mut self, attempt: &OperationAttempt) {
        self.calls_by_thread
            .get_mut(&(&attempt.thread_id, &attempt.call_id))
            .entry(attempt.thread_id.clone())
            .or_default()
            .insert(attempt.call_id.clone());
    }

    fn matching_state(
        &self,
        revision: &str,
        attempt: &OperationAttempt,
    ) -> Option<&AttemptStateHistory> {
        if !attempt.effective_input_known {
            return None;
        }
        self.by_state
            .get(&(revision, &attempt.configuration_revision, &attempt.observed_state_revision))?
            .get(revision)?
            .get(&attempt.configuration_revision)?
            .get(&attempt.observed_state_revision)
    }

    fn unresolved_effect(&self, revision: &str, attempt: &OperationAttempt) -> Option<usize> {
        if !attempt.effective_input_known || attempt.observation_only {
            return None;
        }
        self.unresolved_effects
            .get(&(&attempt.thread_id, revision))?
            .get(&attempt.thread_id)?
            .get(revision)?
            .last()
            .copied()
    }

    fn unresolved_effect_positions(&self) -> impl Iterator<Item = usize> + '_ {
        self.unresolved_effects.shards.iter().flatten()
            .flat_map(|shard| shard.values())
            .flat_map(BTreeMap::values)
            .flat_map(|positions| positions.iter().copied())
    }

    fn remove_unresolved_effect(&mut self, attempt: &OperationAttempt, revision: &str, position: usize) {
        let shard = self.unresolved_effects.get_mut(&(&attempt.thread_id, revision));
        if let Some(inputs) = shard.get_mut(&attempt.thread_id) {
            if let Some(positions) = inputs.get_mut(revision) {
                positions.remove(&position);
                if positions.is_empty() {
                    inputs.remove(revision);
                }
            }
            if inputs.is_empty() {
                shard.remove(&attempt.thread_id);
            }
        }
    }

    fn pending_positions(&self) -> BTreeSet<usize> {
        self.by_state.shards.iter().flatten()
            .flat_map(|shard| shard.values())
            .flat_map(BTreeMap::values)
            .flat_map(BTreeMap::values)
            .filter_map(|state| state.pending_recovery)
            .chain(self.unresolved_effect_positions())
            .collect()
    }

    fn record_input(&mut self, attempt: &OperationAttempt, position: usize) -> Option<usize> {
        let revision = attempt.input_revision.as_deref()?;
        let by_input = self.by_input.get_mut(revision).entry(revision.to_owned()).or_default();
        by_input.attempts += 1;
        let unsuccessful = attempt.unsuccessful();
        if unsuccessful {
            by_input.unsuccessful += 1;
            by_input.latest_unsuccessful = Some(position);
        }
        if attempt.effective_input_known {
            let state = self.by_state
                .get_mut(&(revision, &attempt.configuration_revision, &attempt.observed_state_revision))
                .entry(revision.to_owned())
                .or_default()
                .entry(attempt.configuration_revision.clone())
                .or_default()
                .entry(attempt.observed_state_revision.clone())
                .or_default();
            if unsuccessful {
                state.unsuccessful += 1;
                state.latest_unsuccessful = Some(position);
            }
            if attempt.outcome == super::AttemptOutcome::Known(codex_tools::ToolOutputOutcome::Success) {
                return state.pending_recovery.take();
            }
            if attempt.requires_owner_recovery() {
                if attempt.observation_only {
                    // Preserve observation retry behavior without treating a
                    // trusted read-only runtime as an unresolved external action.
                    return state.pending_recovery.replace(position);
                }
                self.unresolved_effects
                    .get_mut(&(&attempt.thread_id, revision))
                    .entry(attempt.thread_id.clone())
                    .or_default()
                    .entry(revision.to_owned())
                    .or_default()
                    .insert(position);
            }
        }
        None
    }
}

#[derive(Clone, Debug, Default)]
struct AttemptInputHistory {
    attempts: usize,
    unsuccessful: usize,
    latest_unsuccessful: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct AttemptStateHistory {
    pending_recovery: Option<usize>,
    unsuccessful: usize,
    latest_unsuccessful: Option<usize>,
}

impl OperationAttempt {
    fn advisory(
        &self,
        attempts: Option<&AttemptPages>,
        input: Option<&AttemptInputHistory>,
        state: Option<&AttemptStateHistory>,
        pending_recovery: Option<usize>,
    ) -> OperationAttemptAdvisory {
        let recovery_required = pending_recovery.is_some();
        // All these records have the same exact strategy and parameters. Surface
        // its latest relevant failure and occurrence count, not an ever-growing
        // transcript. Every instance remains in the ledger.
        let same_state_failure = state.and_then(|state| state.latest_unsuccessful);
        let last_failure = pending_recovery.or(same_state_failure)
            .or_else(|| input.and_then(|input| input.latest_unsuccessful))
            .and_then(|position| attempts.map(|attempts| attempts.get(position)));
        let delivery = serde_json::json!({
            "version": 1, "instance": {
                "thread_id": self.thread_id, "turn_id": self.turn_id, "call_id": self.call_id,
                "source": self.source, "strategy": self.strategy, "operation": self.operation,
                "input_revision": self.input_revision, "backend": self.backend,
                "effective_input_known": self.effective_input_known,
                "configuration_revision": self.configuration_revision,
                "observed_state_revision": self.observed_state_revision,
                "outcome": self.outcome, "failure_code": self.failure_code,
                "fingerprint": self.fingerprint,
            },
            "grouping": codex_protocol::operation_history::FAILURE_GROUPING,
            "state_coverage": codex_protocol::operation_history::STATE_COVERAGE,
            "parameters_and_original_result": {"thread_id": self.thread_id,
                "turn_id": self.turn_id, "call_id": self.call_id},
            "previous_attempt_count": input.map_or(0, |input| input.attempts),
            "previous_unsuccessful_attempt_count": input.map_or(0, |input| input.unsuccessful),
            "unchanged_unsuccessful_attempt_count": state.map_or(0, |state| state.unsuccessful),
            "recovery_required": recovery_required,
            "last_unsuccessful_attempt": last_failure.map(|attempt| serde_json::json!({
                "thread_id": attempt.thread_id, "turn_id": attempt.turn_id,
                "call_id": attempt.call_id, "source": attempt.source,
                "strategy": attempt.strategy, "parameters_revision": attempt.input_revision,
                "outcome": attempt.outcome, "failure_code": attempt.failure_code,
                "fingerprint": attempt.fingerprint,
                "owner_failure": attempt.owner_failure_preview.clone()
                    .or_else(|| attempt.original_failure.as_ref().map(bounded_owner_failure)),
                "observed_state_revision": attempt.observed_state_revision,
                "configuration_revision": attempt.configuration_revision,
                "same_observed_state": attempt.observed_state_revision == self.observed_state_revision,
                "effect_state": attempt.owner_effects(),
                "owner_resolution": attempt.owner_resolution,
                "restart_protection": attempt.persistence_unavailable.then_some("not_confirmed"),
            })),
            "recovery_reason": recovery_required.then_some("originating_owner_resolution_missing"),
            "retry_policy": codex_protocol::operation_history::RETRY_POLICY,
        });
        OperationAttemptAdvisory {
            delivery,
            pending_recovery: pending_recovery
                .and_then(|position| attempts.map(|attempts| Arc::clone(attempts.get(position)))),
        }
    }
}
