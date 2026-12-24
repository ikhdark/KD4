//! Root-turn validation launch ownership.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;


use codex_protocol::protocol::ValidationAttempt;

/// Shared launch ownership and duplicate suppression for one root turn.
#[derive(Debug, Default)]
pub struct FullSuiteBudget(
    Mutex<HashMap<String, SuiteReservation>>,
    Arc<tokio::sync::Mutex<()>>,
    Mutex<CompilationChanges>,
);

#[derive(Debug, Default)]
struct CompilationChanges {
    revision: u64,
    paths: HashMap<String, HashMap<PathBuf, u64>>,
}

impl CompilationChanges {
    fn latest_reuse_edit(&self, inputs: &CompilationInputs) -> Option<u64> {
        let environment = inputs.reuse_environment.as_ref()?;
        let Some(edits) = self.paths.get(environment) else { return Some(0); };
        Some(if edits.len() <= inputs.fingerprints.len() {
            edits.iter().filter(|(path, _)| inputs.fingerprints.contains_key(*path))
                .map(|(_, revision)| *revision).max().unwrap_or(0)
        } else {
            inputs.fingerprints.keys().filter_map(|path| edits.get(path).copied())
                .max().unwrap_or(0)
        })
    }
}

/// Positive input evidence, deliberately independent of observation epochs.
/// Kept inside the existing opaque checkpoint revision string.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CompilationInputs {
    compilation_inputs_v1: String,
    edit_revision: u64,
    /// An open graph may later name paths edited before this observation.
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    observed_through: u64,
    /// Latest exact edit to an input whose path cannot be a JSON string.
    #[serde(default)]
    non_unicode_edit_revision: u64,
    /// Latest exact edit of a named input omitted by the fingerprint read budget or an I/O error.
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    unfingerprinted_edit_revision: u64,
    fingerprints: Arc<BTreeMap<PathBuf, String>>,
    #[serde(default)]
    closed_inputs: bool,
    /// Set only by the validation owner after proving dependency closure and
    /// binding the exact command, toolchain, configuration and environment.
    #[serde(default)]
    reuse_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reuse_environment: Option<String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_checkpoint: Option<CompilationRetryCheckpoint>,
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum CompilationRetryCheckpoint {
    ConfirmedInterruption {
        command: Vec<String>,
        #[serde(default)]
        tracks_typescript: bool,
    },
    RetryAdmitted,
}

fn revision_with_retry_checkpoint(
    revision: &str,
    checkpoint: &CompilationRetryCheckpoint,
) -> Option<String> {
    // Keep the existing opaque checkpoint tuple and leave fingerprint bytes
    // intact, rather than serializing the parsed input map again.
    let inputs = revision.strip_suffix('}')?;
    let retry = serde_json::to_string(checkpoint).ok()?;
    Some(format!(r#"{inputs},"retry_checkpoint":{retry}}}"#))
}

#[derive(Debug)]
enum CompilationRetry {
    Ineligible,
    Original(Vec<String>),
    ConfirmedInterruption { command: Vec<String>, tracks_typescript: bool },
}

fn is_zero_revision(revision: &impl PartialEq<u64>) -> bool { *revision == 0 }

// The current selection contains the normalized policy leaves. With observed
// named inputs the owner already matched the singleton to the literal launch.
// Do not reparse checkpointed shell text, especially during session restore.
fn selected_typescript_launch(selection: &str) -> bool {
    let Ok((_, leaves)) = serde_json::from_str::<(serde::de::IgnoredAny, String)>(selection)
        else { return false; };
    let Ok([leaf]) = serde_json::from_str::<[Vec<String>; 1]>(&leaves) else { return false; };
    crate::validation::is_typescript_launch(&leaf)
}

fn same_compilation_retry_inputs(
    previous: &CompilationInputs, current: &CompilationInputs, tracks_typescript: bool, selection: &str,
) -> bool {
    // The path edit map is session-local; its checkpoint clock can reset per
    // path on resume. Require the same observed fingerprints and no newer
    // exact edit, rather than treating the missing in-memory clock as a change.
    current.edit_revision <= previous.edit_revision
        && current.compilation_inputs_v1 == previous.compilation_inputs_v1
        // Older TypeScript checkpoints had no named operands. New observations
        // alone prove neither a repair nor success. Preserve only the original
        // owner's single interruption retry, never relax an observed fingerprint.
        && ((current.fingerprints == previous.fingerprints && current.closed_inputs == previous.closed_inputs)
            || (!tracks_typescript && !previous.closed_inputs && previous.fingerprints.is_empty()
                && !current.fingerprints.is_empty() && selected_typescript_launch(selection)))
        && current.reuse_context == previous.reuse_context
        && current.reuse_environment == previous.reuse_environment
        && current.command == previous.command
}

fn compilation_inputs_changed(previous: Option<&CompilationInputs>, current: Option<&CompilationInputs>) -> bool {
    let Some(current) = current else { return false; };
    let Some(previous) = previous else {
        // A legacy epoch-only checkpoint has no source baseline. Only a new
        // exact edit observed by this budget can establish repair inputs.
        return current.edit_revision > 0;
    };
    if current.compilation_inputs_v1 == previous.compilation_inputs_v1
        && current.closed_inputs && previous.closed_inputs {
        return current.fingerprints != previous.fingerprints
            || current.edit_revision > previous.edit_revision;
    }
    // Matching serializable fingerprints cannot disprove a fresh exact edit
    // to an input whose path was omitted from the checkpoint.
    let baseline = previous.edit_revision.max(previous.observed_through);
    if current.non_unicode_edit_revision.max(current.unfingerprinted_edit_revision) > baseline {
        return true;
    }
    if current.compilation_inputs_v1 == previous.compilation_inputs_v1
        && !current.fingerprints.is_empty() && current.fingerprints == previous.fingerprints {
        return false;
    }
    current.compilation_inputs_v1 != previous.compilation_inputs_v1
        || current.edit_revision > baseline
        || current.fingerprints.iter().any(|(path, fingerprint)|
            previous.fingerprints.get(path).is_some_and(|before| before != fingerprint))
}

#[derive(Debug)]
struct SuiteReservation {
    /// None when a started entry no longer has a live handler permit.
    generation: Option<Arc<()>>,
    started: bool,
    policy: Option<PolicyAttempt>,
    compilation_only: bool,
    success: Option<serde_json::Value>,
    // Project observations are for this execution alone. Never persist them
    // in retry checkpoints or consult them to skip a validation launch.
    project: Option<ProjectObservation>,
}

#[derive(Debug)]
struct ProjectObservation {
    command: Vec<String>,
    environment: String,
    before: u64,
    inputs: BTreeMap<PathBuf, String>,
}

impl ProjectObservation {
    fn current(&self, changes: &CompilationChanges) -> bool {
        changes.paths.get(&self.environment).is_none_or(|edits| {
            self.inputs.keys().all(|path| edits.get(path).is_none_or(|revision| *revision <= self.before))
        })
    }
}

#[derive(Debug)]
struct PolicyAttempt {
    selection: String,
    source_revision: Arc<String>,
    compilation_inputs: Option<CompilationInputs>,
    retry: CompilationRetry,
}

/// Compilation kind travels inside the opaque selection, preserving the
/// existing (selection, revision) checkpoint wire shape. Legacy entries remain
/// non-compilation identities; compilation repairs use stricter freshness checks.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedCompilationSelection {
    compilation_selection_v1: String,
}

/// Dropping a prelaunch reservation releases that call's reservation only.
pub struct FullSuitePermit {
    budget: Arc<FullSuiteBudget>,
    owner: String,
    generation: Arc<()>,
    interruption_retry: bool,
}

impl FullSuitePermit {
    pub fn bind_project_receipt(
        &self, command: &[String], environment: &str, before: u64, inputs: BTreeMap<PathBuf, String>,
    ) {
        let mut state = self.budget.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.get_mut(&self.owner)
            && entry.generation.as_ref().is_some_and(|value| Arc::ptr_eq(value, &self.generation))
            && entry.compilation_only && !entry.started
        {
            entry.project = Some(ProjectObservation {
                command: command.to_vec(), environment: environment.to_owned(), before, inputs,
            });
        }
    }

    /// Policy admission only. This is not evidence that a process started.
    pub fn interruption_retry(&self) -> bool {
        self.interruption_retry
    }
}

const DUPLICATE_CALL: &str = "Full-suite launch blocked: this tool call already reserved or crossed the possible-start boundary; resume its live run instead of launching it twice.";

impl FullSuiteBudget {
    pub fn compilation_edit_clock(&self) -> u64 {
        self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).revision
    }

    /// Binding is separate from repair/change evidence: a named source graph
    /// alone is never dependency closure. Missing/unreadable inputs stay unknown.
    pub fn bind_compilation_reuse(
        &self, revision: &str, context: &str, environment: &str, command: &[String],
        before_observation: u64,
    ) -> Option<String> {
        let mut inputs: CompilationInputs = serde_json::from_str(revision).ok()?;
        if context.is_empty() || command.first().is_none_or(String::is_empty)
            || !inputs.closed_inputs || inputs.fingerprints.is_empty()
            || inputs.fingerprints.values().any(|hash|
                hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return None;
        }
        inputs.reuse_context = Some(context.to_owned());
        inputs.reuse_environment = Some(environment.to_owned());
        if inputs.edit_revision > before_observation
            || self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .latest_reuse_edit(&inputs) != Some(inputs.edit_revision)
        {
            return None;
        }
        inputs.command = command.to_vec();
        serde_json::to_string(&inputs).ok()
    }

    /// An admission snapshot for drift diagnostics only. Unlike evidence
    /// inputs this may be an open set; it cannot certify successful execution.
    pub fn observed_compilation_inputs(&self, owner: &str) -> Option<Arc<BTreeMap<PathBuf, String>>> {
        let state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.get(owner).filter(|entry| entry.started && entry.compilation_only)?;
        let inputs = entry.policy.as_ref()?.compilation_inputs.as_ref()?;
        (!inputs.fingerprints.is_empty()).then(|| Arc::clone(&inputs.fingerprints))
    }

    pub fn compilation_evidence_inputs(&self, owner: &str) -> Option<Vec<PathBuf>> {
        let state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.get(owner).filter(|entry| entry.compilation_only)?;
        if let Some(binding) = &entry.project {
            return Some(binding.inputs.keys().cloned().collect());
        }
        let inputs = entry.policy.as_ref()?.compilation_inputs.as_ref()?;
        (inputs.closed_inputs && inputs.reuse_context.is_some())
            .then(|| inputs.fingerprints.keys().cloned().collect())
    }

    /// Called only by the settled execution owner, with a fresh reobservation of
    /// every consumed input. Success is session-local and never checkpointed.
    pub fn record_compilation_success(
        &self, owner: &str, current: BTreeMap<PathBuf, String>, mut evidence: serde_json::Value,
    ) {
        // Serialize publication with exact edit accounting, not with the
        // filesystem reads or the child process. Lock order: edits, then attempts.
        let changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = state.get_mut(owner).filter(|entry| entry.started && entry.compilation_only) else { return; };
        if let Some(binding) = &entry.project {
            if binding.current(&changes) && binding.inputs == current
                && let Some(receipt) = evidence.as_object_mut()
            {
                receipt.insert("argv".into(), serde_json::json!(binding.command));
                entry.success = Some(evidence);
            }
            return;
        }
        let Some(inputs) = entry.policy.as_ref().and_then(|policy|
            policy.compilation_inputs.as_ref()) else { return; };
        if inputs.closed_inputs && inputs.reuse_context.is_some()
            && changes.latest_reuse_edit(inputs) == Some(inputs.edit_revision)
            && !current.is_empty() && !inputs.command.is_empty() && *inputs.fingerprints == current
            && let Some(receipt) = evidence.as_object_mut()
        {
            // Optional validation attribution is not the command owner. Keep
            // argv from admission even when no such attribution was requested.
            receipt.insert("argv".into(), serde_json::json!(inputs.command));
            entry.success = Some(evidence);
        }
    }

    /// Return the retained success for this launch owner only while its
    /// tracked inputs are current. Consumers reobserve filesystem identities.
    pub fn owned_compilation_success(&self, owner: &str) -> Option<serde_json::Value> {
        let changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.get(owner)?;
        if let Some(binding) = &entry.project {
            return binding.current(&changes).then(|| entry.success.clone()).flatten();
        }
        let inputs = entry.policy.as_ref()?.compilation_inputs.as_ref()?;
        (changes.latest_reuse_edit(inputs) == Some(inputs.edit_revision))
            .then(|| entry.success.clone()).flatten()
    }

    /// Exact patch effects only; unknown writers and command completion are
    /// not evidence that a compilation input changed. No child work holds this
    /// lock.
    pub fn record_compilation_input_changes(&self, environment: &str, paths: &[PathBuf]) {
        if paths.is_empty() { return; }
        let mut changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        changes.revision = changes.revision.saturating_add(1);
        let revision = changes.revision;
        let edits = changes.paths.entry(environment.to_owned()).or_default();
        for path in paths {
            edits.insert(path.clone(), revision);
        }
    }

    pub fn compilation_revision(
        &self, scope: &str, environment: &str, relevant_inputs: &[PathBuf],
        closed_inputs: bool, mut fingerprints: BTreeMap<PathBuf, String>,
    ) -> String {
        let mut edit_revision = 0;
        let mut non_unicode_edit_revision = 0;
        let mut unfingerprinted_edit_revision = 0;
        let mut observe_edit = |path: &PathBuf, revision: u64| {
            edit_revision = edit_revision.max(revision);
            if path.to_str().is_none() {
                non_unicode_edit_revision = non_unicode_edit_revision.max(revision);
            } else if !fingerprints.contains_key(path) {
                unfingerprinted_edit_revision = unfingerprinted_edit_revision.max(revision);
            }
        };
        let mut observed_through;
        {
            let changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            observed_through = changes.revision;
            if let Some(edits) = changes.paths.get(environment) {
                if relevant_inputs.len() <= edits.len() {
                    for path in relevant_inputs {
                        if let Some(&revision) = edits.get(path) {
                            observe_edit(path, revision);
                        }
                    }
                } else {
                    // Prepare membership outside the lock. Reacquire the current
                    // edits rather than using a potentially stale copy.
                    drop(changes);
                    let candidates = relevant_inputs.iter().collect::<HashSet<_>>();
                    let changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    observed_through = changes.revision;
                    if let Some(edits) = changes.paths.get(environment) {
                        if candidates.len() <= edits.len() {
                            for path in candidates {
                                if let Some(&revision) = edits.get(path) {
                                    observe_edit(path, revision);
                                }
                            }
                        } else {
                            for (path, &revision) in edits {
                                if candidates.contains(path) {
                                    observe_edit(path, revision);
                                }
                            }
                        }
                    }
                }
            }
        }

        // A non-Unicode key would fail serialization of the entire checkpoint.
        // Keep other fingerprints without replacing the key with a lossy alias.
        let observed_count = fingerprints.len();
        fingerprints.retain(|path, _| path.to_str().is_some());
        let closed_inputs = closed_inputs
            && fingerprints.len() == observed_count
            && relevant_inputs.len() == fingerprints.len()
            && relevant_inputs.iter().all(|path| fingerprints.contains_key(path));
        serde_json::to_string(&CompilationInputs {
            compilation_inputs_v1: scope.to_owned(), edit_revision,
            observed_through: if closed_inputs { 0 } else { observed_through },
            non_unicode_edit_revision,
            unfingerprinted_edit_revision,
            closed_inputs,
            fingerprints: Arc::new(fingerprints),
            reuse_context: None,
            reuse_environment: None,
            command: Vec::new(),
            retry_checkpoint: None,
        }).unwrap_or_default()
    }

    /// Serialize only admission checkpoint publication, never the child run.
    pub async fn checkpoint_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.1.lock().await
    }

    /// Move checkpoint custody into the task that settles admission.
    pub async fn owned_checkpoint_guard(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.1).lock_owned().await
    }

    pub fn reserve(
        self: &Arc<Self>,
        full_suite: bool,
        owner: String,
    ) -> Result<Option<FullSuitePermit>, String> {
        if !full_suite {
            return Ok(None);
        }
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.contains_key(&owner) {
            return Err(DUPLICATE_CALL.into());
        }
        let generation = Arc::new(());
        state.insert(
            owner.clone(),
            SuiteReservation {
                generation: Some(Arc::clone(&generation)),
                started: false,
                policy: None,
                compilation_only: false,
                success: None, project: None,
            },
        );
        Ok(Some(FullSuitePermit {
            budget: Arc::clone(self),
            owner,
            generation,
            interruption_retry: false,
        }))
    }

    /// Admission is atomic with in-flight reservations. Dropped prelaunch calls
    /// release their identity; only the runtime owner can mark possible execution.
    /// Compilation repairs require changed inputs except for one explicitly
    /// submitted, identical retry of an owner-confirmed interrupted launch.
    pub fn reserve_policy(
        self: &Arc<Self>,
        owner: String,
        selection: String,
        source_revision: String,
        compilation_only: bool,
        retry_command: Option<&[String]>,
    ) -> Result<FullSuitePermit, String> {
        let compilation_inputs = if compilation_only {
            serde_json::from_str(&source_revision).ok()
        } else {
            None
        };
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.contains_key(&owner) {
            return Err(DUPLICATE_CALL.into());
        }
        let mut unchanged = state.values()
            .filter(|entry| entry.compilation_only == compilation_only)
            .filter_map(|entry| entry.policy.as_ref())
            .filter(|previous| {
                if compilation_only {
                    !compilation_inputs_changed(
                        previous.compilation_inputs.as_ref(), compilation_inputs.as_ref(),
                    )
                } else {
                    previous.source_revision.as_str() == source_revision.as_str()
                        && previous.selection == selection
                }
            });
        let previous = unchanged.next();
        let retry = previous.is_some_and(|previous| {
            let CompilationRetry::ConfirmedInterruption { command, tracks_typescript } = &previous.retry
                else { return false; };
            retry_command == Some(command.as_slice())
                && previous.selection == selection
                && previous.compilation_inputs.as_ref().zip(compilation_inputs.as_ref())
                    .is_some_and(|(previous, current)|
                        same_compilation_retry_inputs(previous, current, *tracks_typescript, &selection))
        }) && unchanged.next().is_none();
        let interruption_retry = retry;
        let (source_revision, retry) = if retry {
            // The second admission is distinct in a checkpoint even when the
            // selection and every tracked input are identical. A pending or
            // started second attempt therefore blocks all other retries.
            let revision = revision_with_retry_checkpoint(
                &source_revision, &CompilationRetryCheckpoint::RetryAdmitted,
            ).ok_or("unable to checkpoint the interrupted compilation retry")?;
            (revision, CompilationRetry::Ineligible)
        } else if previous.is_some() {
            return Err("validation already admitted and no relevant input change or available owner-confirmed retry was established; retain its result or resume its live process. Unsupported or unavailable input evidence is not proof of unchanged source.".into());
        } else {
            let retry = match (compilation_inputs.as_ref(), retry_command) {
                (Some(_), Some(command)) => CompilationRetry::Original(command.to_vec()),
                _ => CompilationRetry::Ineligible,
            };
            (source_revision, retry)
        };
        let generation = Arc::new(());
        state.insert(owner.clone(), SuiteReservation {
            generation: Some(Arc::clone(&generation)), started: false,
            policy: Some(PolicyAttempt {
                selection, source_revision: Arc::new(source_revision),
                compilation_inputs, retry,
            }),
            compilation_only, success: None, project: None,
        });
        Ok(FullSuitePermit { budget: Arc::clone(self), owner, generation, interruption_retry })
    }

    /// Called only by the terminal execution owner, never by a status
    /// observation or from a command's output. A retry cannot grant another one.
    pub fn confirm_compilation_interruption(&self, owner: &str) -> bool {
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = state.get_mut(owner)
            .filter(|entry| entry.started && entry.compilation_only && entry.success.is_none())
        else { return false; };
        let Some(policy) = entry.policy.as_mut() else { return false; };
        let CompilationRetry::Original(command) = &policy.retry else { return false; };
        let Some(revision) = revision_with_retry_checkpoint(
            &policy.source_revision,
            &CompilationRetryCheckpoint::ConfirmedInterruption { command: command.clone(), tracks_typescript: true },
        ) else { return false; };
        policy.source_revision = Arc::new(revision);
        policy.retry = CompilationRetry::ConfirmedInterruption { command: command.clone(), tracks_typescript: true };
        true
    }

    /// These are admission facts, never passing validation evidence.
    pub fn persisted_attempts(&self) -> Vec<ValidationAttempt> {
        let mut attempts = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .values().filter(|entry| entry.started).filter_map(|entry| {
                let policy = entry.policy.as_ref()?;
                let selection = if entry.compilation_only {
                    serde_json::json!({"compilation_selection_v1": policy.selection}).to_string()
                } else {
                    policy.selection.clone()
                };
                Some((selection, Arc::clone(&policy.source_revision)))
            })
            .collect::<Vec<_>>();
        attempts.sort();
        attempts
    }

    pub fn restore_policy_attempts(&self, attempts: &[ValidationAttempt]) {
        if attempts.is_empty() {
            return;
        }
        // Seed the exact-edit clock before any new repair. Restored paths are
        // fingerprint candidates, never fresh change events by themselves.
        let mut restored_revision = 0;
        let parsed_attempts = attempts.iter().map(|attempt| {
            let compiled = serde_json::from_str::<PersistedCompilationSelection>(&attempt.0).ok();
            let mut inputs = serde_json::from_str::<CompilationInputs>(&attempt.1).ok();
            if let Some(inputs) = inputs.as_ref() {
                restored_revision = restored_revision.max(inputs.edit_revision).max(inputs.observed_through);
            }
            let retry = match inputs.as_mut().and_then(|inputs| inputs.retry_checkpoint.take()) {
                Some(CompilationRetryCheckpoint::ConfirmedInterruption { command, tracks_typescript })
                    if compiled.is_some() && !command.is_empty() => {
                        CompilationRetry::ConfirmedInterruption { command, tracks_typescript }
                    }
                _ => CompilationRetry::Ineligible,
            };
            (attempt, compiled, inputs, retry)
        }).collect::<Vec<_>>();
        {
            let mut changes = self.2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            changes.revision = changes.revision.max(restored_revision);
        }
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Index the exact checkpoint identity. Borrow the revision strings and
        // finish duplicate detection before mutating the reservation map.
        // Hashing long revisions costs more than a short scan. The product
        // bounds scan work (including newly inserted reservations); only pay
        // for the index when that bound is large.
        let compare_bound = attempts.len().saturating_mul(state.len().saturating_add(attempts.len()));
        let unique = (attempts.len() > 1 && compare_bound > 512 * 512).then(|| {
            let mut seen: HashSet<_> = state.values().filter_map(|entry| {
                let policy = entry.policy.as_ref()?;
                Some((entry.compilation_only, policy.selection.as_str(), policy.source_revision.as_str()))
            }).collect();
            parsed_attempts.iter().map(|(attempt, compilation, _, _)| {
                let selection = compilation.as_ref().map_or(attempt.0.as_str(), |value| {
                    value.compilation_selection_v1.as_str()
                });
                seen.insert((compilation.is_some(), selection, attempt.1.as_str()))
            }).collect::<Vec<_>>()
        });
        let mut recovered_index = state.len();
        for (index, (attempt, compilation, inputs, retry)) in parsed_attempts.into_iter().enumerate() {
            let compilation_only = compilation.is_some();
            let selection = compilation.map(|value| value.compilation_selection_v1)
                .unwrap_or_else(|| attempt.0.clone());
            let duplicate = unique.as_ref().map_or_else(|| {
                state.values().any(|entry| entry.compilation_only == compilation_only
                    && entry.policy.as_ref().is_some_and(|policy|
                        policy.selection == selection && policy.source_revision == attempt.1))
            }, |unique| !unique[index]);
            if duplicate {
                continue;
            }
            // Recovery keys only separate reservations in memory. Admission
            // still compares the exact selection and revision above.
            let slot = loop {
                let key = format!("recovered-policy:{recovered_index}");
                recovered_index += 1;
                if let std::collections::hash_map::Entry::Vacant(slot) = state.entry(key) {
                    break slot;
                }
            };
            slot.insert(SuiteReservation {
                generation: None, started: true,
                policy: Some(PolicyAttempt {
                    selection,
                    source_revision: Arc::clone(&attempt.1),
                    compilation_inputs: if compilation_only { inputs } else { None },
                    retry,
                }),
                compilation_only, success: None, project: None,
            });
        }
    }


    pub fn reserved_for(&self, owner: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(owner)
            .is_some_and(|state| !state.started)
    }

    pub fn started_for(&self, owner: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(owner)
            .is_some_and(|state| state.started)
    }

    /// Only the launch owner may call this after proving no process was created.
    pub fn acknowledge_not_spawned(&self, owner: &str) {
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.get_mut(owner) {
            // Keep the reservation while its handler is alive. A sandbox retry
            // must cross start again, never fall through an absent reservation.
            if entry.generation.is_some() {
                entry.started = false;
            } else {
                state.remove(owner);
            }
        }
    }

    pub fn start(&self, owner: &str) -> Result<(), String> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = state.get_mut(owner).filter(|state| !state.started) else {
            return Err(DUPLICATE_CALL.into());
        };
        state.started = true;
        Ok(())
    }
}

impl Drop for FullSuitePermit {
    fn drop(&mut self) {
        let mut state = self
            .budget
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.get_mut(&self.owner).filter(|entry| {
            entry.generation.as_ref().is_some_and(|generation| {
                Arc::ptr_eq(generation, &self.generation)
            })
        }) {
            if entry.started {
                // Retain a possibly executed attempt. An owner that proves no
                // spawn later can remove it even though this handler is gone.
                entry.generation = None;
            } else {
                state.remove(&self.owner);
            }
        }
    }
}
