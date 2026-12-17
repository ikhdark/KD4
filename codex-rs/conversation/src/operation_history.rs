//! Persisted operation-attempt records and pure retry advice; capture remains in core.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::{BuildHasher, Hash};
use std::sync::Arc;
use std::sync::OnceLock;

use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OperationAttempt {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    source: Value,
    strategy: codex_tools::ToolName,
    pub operation: String,
    input_revision: Option<String>,
    #[serde(default)]
    effective_input_known: bool,
    parameters: Option<Value>,
    backend: Value,
    configuration_revision: String,
    observed_state_revision: String,
    outcome: String,
    failure_code: Option<ToolFailureCode>,
    fingerprint: Option<String>,
    original_failure: Option<ToolFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_failure_preview: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_original: Option<ArchivedOperationAttempt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    handler_not_started: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    observation_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_collection: Option<ProcessCollection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_resolution: Option<ProcessResolution>,
    #[serde(skip)]
    persistence_unavailable: bool,
    #[serde(skip)]
    pub recovery_deferred: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProcessCollection {
    handle_digest: String,
    exit_code: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProcessResolution {
    collector_call_id: String,
    exit_code: i32,
}

/// Private tool-history storage, not a model-visible tool-output handle.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ArchivedOperationAttempt {
    pub offset: u64,
    pub bytes: u64,
    pub sha256: String,
}

impl ArchivedOperationAttempt {
    pub(crate) fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.bytes)
    }
}

impl OperationAttempt {
    pub(crate) fn archived_original(&self) -> Option<&ArchivedOperationAttempt> {
        self.archived_original.as_ref()
    }

    pub(crate) fn needs_archive(&self) -> bool {
        const INLINE_OPERATION_ATTEMPT_BYTES: usize = 1024;
        self.archived_original.is_none()
            && serde_json::to_writer(Remaining(INLINE_OPERATION_ATTEMPT_BYTES), self).is_err()
    }

    pub(crate) fn archive(&mut self, original: ArchivedOperationAttempt) {
        self.archived_original = Some(original);
        self.parameters = None;
        // Replay needs typed execution/effect state and exact owner
        // continuations, not the complete provider diagnostic.
        let keep_exact_recovery = self.requires_owner_recovery();
        self.owner_failure_preview = self.original_failure.as_ref().map(bounded_owner_failure);
        if keep_exact_recovery {
            if let Some(failure) = self.original_failure.as_mut() {
                failure.message.clear();
                failure.field_errors.clear();
                failure.details = None;
            }
        } else {
            self.original_failure = None;
        }
    }
}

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

    fn release_archived_recovery(&mut self, position: usize) {
        let attempt = self.get(position);
        if attempt.archived_original.is_some() && attempt.original_failure.is_some() {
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

    pub(crate) fn needs_migration(&self, operation: &str) -> bool {
        if self.iter().any(|attempt| attempt.needs_archive()) {
            return true;
        }
        // The migration pass also clears archived exact failures that no
        // longer own recovery. Do not skip that existing cleanup.
        let mut archived_recovery = self.iter().enumerate().filter_map(|(index, attempt)| {
            (attempt.archived_original.is_some() && attempt.original_failure.is_some())
                .then_some(index)
        });
        let Some(first) = archived_recovery.next() else {
            return false;
        };
        let pending = self.0.index(operation).pending_positions();
        !pending.contains(&first) || archived_recovery.any(|index| !pending.contains(&index))
    }

    pub(crate) fn try_archive(
        &mut self,
        operation: &str,
        mut archive_original: impl FnMut(&mut OperationAttempt) -> Result<(), String>,
    ) -> Result<(), String> {
        for page in &mut Arc::make_mut(&mut self.0).attempts.pages {
            let oversized = page.iter().enumerate()
                .filter_map(|(index, attempt)| attempt.needs_archive().then_some(index))
                .collect::<Vec<_>>();
            if !oversized.is_empty() {
                let page = Arc::make_mut(page);
                for position in oversized {
                    archive_original(Arc::make_mut(&mut page[position]))?;
                }
            }
        }
        let pending = self.0.index(operation).pending_positions();
        let archive = Arc::make_mut(&mut self.0);
        for position in 0..archive.attempts.len {
            if !pending.contains(&position) {
                archive.attempts.release_archived_recovery(position);
            }
        }
        Ok(())
    }

    pub(crate) fn record(&mut self, attempt: &OperationAttempt) -> bool {
        if self.0.index(&attempt.operation).contains_identity(attempt) {
            return false;
        }
        let archive = Arc::make_mut(&mut self.0);
        let Some(index) = archive.index.get_mut() else {
            unreachable!("operation index was initialized");
        };
        index.insert_identity(attempt);
        if let Some(resolved) = index.record_input(attempt, archive.attempts.len) {
            archive.attempts.release_archived_recovery(resolved);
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
            unreachable!("operation index was initialized");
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
            archive.attempts.release_archived_recovery(position);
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
            if attempt.outcome == "success" {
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

pub struct OperationAttemptInput {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub source: Value,
    pub strategy: codex_tools::ToolName,
    pub operation: String,
    pub input_revision: Option<String>,
    pub effective_input_known: bool,
    pub parameters: Option<Value>,
    pub backend: Value,
    pub configuration_revision: String,
    pub observed_state_revision: String,
}

pub fn digest(value: Value) -> String {
    crate::tool_history::sha256(
        codex_config::schema::canonicalize(&value)
            .to_string()
            .as_bytes(),
    )
}

impl OperationAttempt {
    pub fn new(input: OperationAttemptInput) -> Self {
        Self {
            thread_id: input.thread_id, turn_id: input.turn_id, call_id: input.call_id,
            source: input.source, strategy: input.strategy, operation: input.operation,
            input_revision: input.input_revision, effective_input_known: input.effective_input_known,
            parameters: input.parameters, backend: input.backend,
            configuration_revision: input.configuration_revision, observed_state_revision: input.observed_state_revision,
            outcome: "unknown".into(), failure_code: None, fingerprint: None,
            original_failure: None,
            owner_failure_preview: None,
            archived_original: None,
            handler_not_started: false,
            observation_only: false,
            process_collection: None,
            owner_resolution: None,
            persistence_unavailable: false,
            recovery_deferred: false,
        }
    }

    pub fn settle_outcome(&mut self, outcome: codex_tools::ToolOutputOutcome, failure: Option<ToolFailure>) {
        self.outcome = match outcome {
            codex_tools::ToolOutputOutcome::Success => "success",
            codex_tools::ToolOutputOutcome::Failure => "failure",
            codex_tools::ToolOutputOutcome::TimedOut => "timed_out",
            codex_tools::ToolOutputOutcome::Skipped => "skipped",
            codex_tools::ToolOutputOutcome::Yielded => "yielded",
        }.into();
        if let Some(failure) = failure { self.record_failure(failure); }
    }
    fn unsuccessful(&self) -> bool {
        matches!(self.outcome.as_str(), "failure" | "timed_out")
    }

    pub fn mark_requested_input(&mut self) {
        self.effective_input_known = false;
    }

    pub fn mark_handler_not_started(&mut self) {
        self.handler_not_started = true;
    }

    pub fn mark_observation_only(&mut self) {
        self.observation_only = true;
    }

    // Set only by the native dispatch adapter, not from a model assertion.
    pub fn record_process_collection(&mut self, handle_digest: String, exit_code: i32) {
        self.process_collection = Some(ProcessCollection { handle_digest, exit_code });
    }

    pub(crate) fn has_process_collection(&self) -> bool {
        self.process_collection.is_some()
    }

    pub fn mark_persistence_unavailable(&mut self) {
        self.persistence_unavailable = true;
    }

    pub fn owner_effects(&self) -> Option<codex_protocol::tool_failure::ToolEffectsState> {
        self.original_failure.as_ref().map(|failure| failure.effects)
    }

    pub fn owner_continuation_count(&self) -> usize {
        self.original_failure.as_ref().map_or(0, |failure| failure.live_operations.len())
    }


    fn record_failure(&mut self, failure: ToolFailure) {
        self.failure_code = Some(failure.code);
        // These coarse/legacy categories do not establish a cause. Keep
        // each instance distinct rather than hashing its diagnostic prose.
        if self.effective_input_known
            && self.input_revision.is_some()
            && !matches!(
                failure.code,
                ToolFailureCode::Failed | ToolFailureCode::UncertainEffects
            )
        {
            self.fingerprint = Some(digest(serde_json::json!({
                "version": 1, "operation": self.operation, "input": self.input_revision,
                "configuration": self.configuration_revision,
                "observed_state": self.observed_state_revision, "code": failure.code,
                "fields": failure.field_errors,
            })));
        }
        self.original_failure = Some(failure);
    }

    fn requires_owner_recovery(&self) -> bool {
        !self.handler_not_started && self.owner_resolution.is_none()
            && self.unsuccessful() && self.original_failure.as_ref().is_some_and(|failure| {
            let admission_refused = self.strategy.namespace.as_deref() == Some("agents")
                && self.strategy.name == "spawn_agent"
                && failure.dispatch_state
                    == Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted)
                && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Completed
                && failure.code == ToolFailureCode::Failed
                && failure.live_operations.is_empty();
            // The native process owner already refuses a replacement while
            // a matching managed build is pending. This result did not launch
            // anything. A permanent generic fence would mask that owner's
            // release once collection retires the handle.
            let managed_build_refused = self.strategy.namespace.is_none()
                && self.strategy.name == "exec_command"
                && failure.code == ToolFailureCode::RequiredOperationBlocked
                && failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None
                && !failure.live_operations.is_empty()
                && failure.live_operations.iter().all(|handle| handle.process_interaction_arguments().is_some());
            // These admission refusals do not duplicate a launch. This is not
            // permission to skip current gates.
            !admission_refused && !managed_build_refused
                && (failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown
                || failure.execution_state == codex_protocol::tool_failure::ToolExecutionState::Unknown
                || !failure.live_operations.is_empty())
        })
    }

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
        // transcript. Every original instance remains in the history journal.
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
            "grouping": "typed_failure_context_not_proven_shared_cause",
            "state_coverage": "observed_revisions_only_external_changes_unknown",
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
            "retry_policy": "memory_is_not_authorization_or_a_permanent_retry_ban; unresolved_effects_require_owner_recovery_regardless_of_observed_state; settled_no_effects_transient_failures_allow_reconsideration",
        });
        OperationAttemptAdvisory {
            delivery,
            pending_recovery: pending_recovery
                .and_then(|position| attempts.map(|attempts| Arc::clone(attempts.get(position)))),
        }
    }

    /// Reuse the original owner's recovery, not a generic retry prohibition.
    /// Transient, settled no-effects failures remain eligible for retry.
    pub fn recovery_preflight(&mut self, advisory: &OperationAttemptAdvisory) -> Option<ToolFailure> {
        let owner = advisory.pending_recovery.as_ref()?.original_failure.as_ref()?;
        // Repeating an owner-issued continuation is recovery, not a replacement
        // launch. Compare the verified handle's arguments, not diagnostic text.
        if owner.live_operations.iter().any(|handle| {
            let arguments = if self.strategy.namespace.is_none() && self.strategy.name == "write_stdin" {
                handle.process_interaction_arguments()
            } else {
                (self.strategy.to_string() == handle.tool).then_some(&handle.arguments)
            };
            arguments.is_some_and(|arguments| self.parameters.as_ref().is_some_and(|parameters| {
                parameters["kind"] == "function" && &parameters["arguments"] == arguments
            }))
        }) {
            return None;
        }
        let mut failure = ToolFailure::no_effects(ToolFailureCode::UncertainEffects,
            "Retry was not started: recover the originating invocation's uncertain effects or live operation first.");
        failure.safe_next_actions.clone_from(&owner.safe_next_actions);
        failure.live_operations.clone_from(&owner.live_operations);
        failure.details = Some(serde_json::json!({
            "retry_path_preflight": true,
            "prior_effects": owner.effects,
            "operation_history": advisory.delivery,
        }));
        self.recovery_deferred = true;
        Some(failure)
    }
}


/// The dispatch owner keeps exact continuation arguments separate from the
/// bounded model-facing view. Only the archive persists the original failure.
pub struct OperationAttemptAdvisory {
    pub delivery: Value,
    pending_recovery: Option<Arc<OperationAttempt>>,
}

const MAX_OWNER_FAILURE_BYTES: usize = 2048;

struct Remaining(usize);
impl std::io::Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            std::io::Error::other("retry diagnostic exceeds delivery budget")
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bounded_owner_failure(owner: &ToolFailure) -> Value {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return serde_json::json!(owner);
    }
    let end = owner.message.floor_char_boundary(owner.message.len().min(192));
    let mut summary = serde_json::json!({
        "message": &owner.message[..end],
        "message_truncated": end != owner.message.len(),
        "diagnostics_omitted": true,
        "original_record": "use the previous thread, turn and call identifiers",
        "live_operation_count": owner.live_operations.len(),
        "code": owner.code,
        "execution_state": owner.execution_state,
        "effects": owner.effects,
        "retry_safe": owner.retry_safe,
    });
    if let Some(dispatch_state) = owner.dispatch_state {
        summary["dispatch_state"] = serde_json::json!(dispatch_state);
    }
    insert_small_field(&mut summary, "live_operations", &owner.live_operations);
    insert_small_field(&mut summary, "safe_next_actions", &owner.safe_next_actions);
    if !owner.field_errors.is_empty() {
        insert_small_field(&mut summary, "field_errors", &owner.field_errors);
    }
    summary
}

fn insert_small_field(summary: &mut Value, key: &str, value: &impl Serialize) {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok() {
        summary[key] = serde_json::json!(value);
        if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), &*summary).is_err() {
            summary.as_object_mut().unwrap_or_else(|| unreachable!("summary is an object")).remove(key);
        }
    }
}

/// Bound legacy or externally acquired advisory JSON before model delivery.
pub fn retry_advice_for_delivery(advisory: &Value) -> Cow<'_, Value> {
    let Some((fields, previous, owner)) = (|| {
        let fields = advisory.as_object()?;
        let previous = fields.get("last_unsuccessful_attempt")?.as_object()?;
        let owner = previous.get("owner_failure")?.as_object()?;
        Some((fields, previous, owner))
    })() else {
        return Cow::Borrowed(advisory);
    };
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return Cow::Borrowed(advisory);
    }

    let message = owner.get("message").and_then(Value::as_str).unwrap_or_default();
    // Even if every byte needs JSON escaping, this prefix fits the envelope.
    let end = message.floor_char_boundary(message.len().min(192));
    let mut summary = serde_json::json!({
        "message": &message[..end],
        "message_truncated": end != message.len(),
        "diagnostics_omitted": true,
        "original_record": "use the previous thread, turn and call identifiers",
        "live_operation_count": owner.get("live_operations")
            .and_then(Value::as_array).map_or(0, Vec::len),
    });
    for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe"] {
        if let Some(value) = owner.get(key) {
            summary[key] = value.clone();
        }
    }
    // Copy small actionable fields whole, never truncate recovery arguments.
    // An actual preflight refusal separately carries its owner's exact handles.
    for key in ["live_operations", "safe_next_actions", "field_errors"] {
        if let Some(value) = owner.get(key) {
            insert_small_field(&mut summary, key, value);
        }
    }

    let mut previous_view: serde_json::Map<String, Value> = previous.iter()
        .filter(|(key, _)| key.as_str() != "owner_failure")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    previous_view.insert("owner_failure".into(), summary);
    let mut view: serde_json::Map<String, Value> = fields.iter()
        .filter(|(key, _)| key.as_str() != "last_unsuccessful_attempt")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    view.insert("last_unsuccessful_attempt".into(), Value::Object(previous_view));
    Cow::Owned(Value::Object(view))
}

pub fn annotate_failure(failure: &mut ToolFailure, advisory: &Value) {
    let details = failure.details.get_or_insert_with(|| serde_json::json!({}));
    if !details.is_object() {
        *details = serde_json::json!({"owner_details": details.take()});
    }
    details["operation_history"] = retry_advice_for_delivery(advisory).into_owned();
}
