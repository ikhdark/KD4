use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::tools::context::RequiredToolTerminal;

use super::SamplingRequestSettledState;
use super::SamplingRequestSignalCollector;
use super::TurnExecutionControl;

#[derive(Clone)]
struct MissingPrerequisiteRead {
    receipt_call_id: String,
    requested_path: String,
    canonical_uri: String,
    native_path: String,
    environment_id: String,
    mutation_revision: u64,
    user_intent_epoch: u64,
}

#[derive(Default)]
struct ObligationPrerequisiteState {
    reads: VecDeque<MissingPrerequisiteRead>,
    report: Option<BlockedPrerequisite>,
    complete_reads: VecDeque<(String, CompleteReadWitness)>,
    pinned_complete_reads: BTreeMap<String, CompleteReadWitness>,
    held_exact_read: Option<HeldExactRead>,
    recovery_reads: BTreeMap<(String, String), ObligationReadProgress>,
}

#[derive(Clone)]
struct CompleteReadWitness {
    canonical_uri: String,
    environment_id: String,
    digest: String,
    epoch: u64,
    mutation: u64,
}

type ObligationReadProgress = CompleteReadWitness;

impl CompleteReadWitness {
    async fn is_current(
        &self,
        environment: Option<&crate::session::turn_context::TurnEnvironment>,
        path: &str,
        mutation: u64,
    ) -> bool {
        let current = crate::tools::handlers::read_file::obligation_source_fingerprint(
            environment, path, &self.environment_id, &self.canonical_uri,
        ).await.ok().flatten();
        if current.as_ref() != Some(&self.digest) {
            tracing::debug!(
                canonical_uri = %self.canonical_uri, environment_id = %self.environment_id,
                prior_sha256 = %self.digest, current_sha256 = ?current,
                "read_witness_source_changed_or_unavailable",
            );
            return false;
        }
        if mutation != self.mutation {
            tracing::debug!(
                canonical_uri = %self.canonical_uri, environment_id = %self.environment_id,
                sha256 = %self.digest, "global_revision_changed_unrelated",
            );
        }
        true
    }
}

impl MissingPrerequisiteRead {
    async fn is_current(
        &self,
        environment: Option<&crate::session::turn_context::TurnEnvironment>,
    ) -> bool {
        crate::tools::handlers::read_file::obligation_source_fingerprint(
            environment, &self.requested_path, &self.environment_id, &self.canonical_uri,
        ).await.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }
}

struct HeldExactRead {
    user_intent_epoch: u64,
    path: String,
    requirements: BTreeMap<String, String>,
}

#[derive(Default)]
struct ObligationPrerequisites(Mutex<ObligationPrerequisiteState>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlockedPrerequisiteArgs {
    obligation_ids: Vec<String>,
    receipt_call_id: String,
    path: String,
    source: BlockedPrerequisiteSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockedPrerequisiteSource {
    input_id: String,
    sha256: String,
}

pub(crate) struct BlockedPrerequisite {
    missing: MissingPrerequisiteRead,
    plan_call_id: String,
    plan_revision: String,
    obligation_ids: Vec<String>,
}

impl BlockedPrerequisite {
    pub(crate) fn question(&self) -> codex_protocol::request_user_input::RequestUserInputQuestion {
        codex_protocol::request_user_input::RequestUserInputQuestion {
            id: "missing_prerequisite".into(),
            header: "Missing file".into(),
            question: format!(
                "The required file {:?} was not found in environment {:?}, and only you can supply it. Where can I read the file, or can you place it at that path and confirm?",
                self.missing.native_path, self.missing.environment_id,
            ),
            is_other: false,
            is_secret: false,
            options: None,
        }
    }

    pub(crate) fn plan_call_id(&self) -> &str {
        &self.plan_call_id
    }

    pub(crate) fn terminal(&self) -> RequiredToolTerminal {
        RequiredToolTerminal {
            call_id: self.plan_call_id.clone(),
            cause: crate::tools::context::RequiredToolTerminalCause::Blocked,
            message: self.question().question,
        }
    }

    pub(crate) fn read_evidence_ref(&self) -> String {
        format!("native:read_file:{}", self.missing.receipt_call_id)
    }
}

/// Called only by the native filesystem owner after its primary read returns
/// NotFound. Neither command output nor model-authored JSON can mint this record.
pub(crate) async fn record_missing_prerequisite_read(
    invocation: &crate::tools::context::ToolInvocation,
    requested_path: &str,
    canonical_uri: String,
    native_path: String,
    environment_id: &str,
) {
    let turn = &invocation.step_context.turn;
    if invocation.cancellation_token.is_cancelled() {
        return;
    }
    let mutation_revision = invocation.tracker.lock().await.current_mutation_revision();
    let user_intent_epoch = invocation.step_context.user_intent_epoch;
    if user_intent_epoch != invocation.session.input_queue.incorporated_user_intent_epoch() {
        return;
    }
    super::declarations::observe_case_read(turn, &canonical_uri, requested_path);
    let entry = MissingPrerequisiteRead {
        receipt_call_id: invocation.call_id.clone(),
        requested_path: requested_path.to_string(),
        canonical_uri,
        native_path,
        environment_id: environment_id.to_string(),
        mutation_revision,
        user_intent_epoch,
    };
    let state = turn.extension_data.get_or_init(ObligationPrerequisites::default);
    let mut state = state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Retain bounded turn-local observations, not a cross-turn permission cache.
    state.reads.retain(|previous| previous.receipt_call_id != entry.receipt_call_id);
    state.reads.push_back(entry);
    if state.reads.len() > 32 {
        state.reads.pop_front();
    }
}

/// Record presence only for a native live read, and exact proof only after
/// complete source bytes survive the delivered projection.
pub(crate) async fn record_complete_obligation_read(
    invocation: &crate::tools::context::ToolInvocation,
    requested_path: &str,
    canonical_uri: &str,
    environment_id: &str,
    complete_digest: Option<&str>,
) {
    let turn = &invocation.step_context.turn;
    if invocation.cancellation_token.is_cancelled() {
        return;
    }
    let epoch = invocation.step_context.user_intent_epoch;
    if epoch != invocation.session.input_queue.incorporated_user_intent_epoch() {
        return;
    }
    super::declarations::observe_case_read(turn, canonical_uri, requested_path);
    let plan = if complete_digest.is_some() {
        invocation.session.services.plan_store.execution_snapshot().await
    } else {
        None
    };
    let mutation = invocation.tracker.lock().await.current_mutation_revision();
    let owner = turn.extension_data.get_or_init(ObligationPrerequisites::default);
    let mut state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if invocation.cancellation_token.is_cancelled()
        || epoch != invocation.session.input_queue.incorporated_user_intent_epoch()
    {
        return;
    }
    let contradicted = |read: &MissingPrerequisiteRead| {
        read.environment_id == environment_id && read.canonical_uri == canonical_uri
            && read.user_intent_epoch == epoch && read.mutation_revision <= mutation
    };
    state.reads.retain(|previous| !contradicted(previous));
    if state.report.as_ref().is_some_and(|report| contradicted(&report.missing)) {
        state.report = None;
    }
    let Some(digest) = complete_digest else { return };
    let witness = CompleteReadWitness {
        canonical_uri: canonical_uri.to_owned(),
        environment_id: environment_id.to_owned(),
        digest: digest.to_owned(),
        epoch,
        mutation,
    };
    // Record only concrete reads matching an already-open requirement, not
    // arbitrary reads performed in the same turn. A model can't mint this
    // witness with a tool argument, output string, or plan status.
    if let Some(plan) = &plan {
        for (id, requirement) in plan.requirement_texts.iter() {
            if exact_user_read_path(requirement) == Some(requested_path) {
                state.recovery_reads.insert(
                    (id.clone(), requested_path.to_owned()),
                    witness.clone(),
                );
            }
        }
    }

    let required_path = |path: &str| plan.as_ref().is_some_and(|plan| {
        plan.obligations.unresolved.iter().any(|id| {
            plan.requirement_texts.get(id).and_then(|text| exact_user_read_path(text)) == Some(path)
        })
    });
    let held_path = state.held_exact_read.as_ref().filter(|held| held.user_intent_epoch == epoch)
        .map(|held| held.path.clone());
    state.pinned_complete_reads.retain(|path, proof| {
        proof.epoch == epoch && (required_path(path) || held_path.as_ref() == Some(path))
    });
    if required_path(requested_path) || held_path.as_deref() == Some(requested_path) {
        state.pinned_complete_reads.insert(requested_path.to_owned(), witness);
    } else {
        state.complete_reads.retain(|(path, _)| path != requested_path);
        state.complete_reads.push_back((requested_path.to_owned(), witness));
        if state.complete_reads.len() > 32 {
            state.complete_reads.pop_front();
        }
    }
}

impl ObligationPrerequisiteState {
    fn witnessed_read(&self, path: &str, epoch: u64) -> Option<CompleteReadWitness> {
        self.pinned_complete_reads.get(path).filter(|read| read.epoch == epoch)
            .or_else(|| self.complete_reads.iter().rev().find_map(|(observed, read)| {
                (observed == path && read.epoch == epoch).then_some(read)
            }))
            .cloned()
    }
}

/// A deliberately narrow operative form, not a language-based work planner.
/// Whole-file native acquisition is opt-in, not inferred from plain "Read"
/// instructions. Other methods and differently scoped reads keep their
/// existing plan owner's semantics.
fn exact_user_read_path(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix("Use read_file to read ")?;
    let (path, tail) = if let Some(delimiter @ ('`' | '"' | '\'')) = rest.chars().next() {
        rest[1..].split_once(delimiter)?
    } else {
        rest.split_once(char::is_whitespace)?
    };
    let tail = tail.trim_start().strip_prefix("in one complete read")?;
    (!path.is_empty()
        && !path.contains(['*', '?', '<', '>', '|', '\r', '\n'])
        && tail.chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, '.' | ',' | ';')))
        .then_some(path)
}

/// Preserve the explicit exact-read requirement when rejecting an ordinary
/// final. Other requirement types keep their existing plan owner's semantics.
pub(crate) async fn hold_exact_read_for_obligation(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    plan: &crate::plan_store::PlanExecutionSnapshot,
    epoch: u64,
) {
    let owner = turn.extension_data.get_or_init(ObligationPrerequisites::default);
    if owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .held_exact_read.as_ref().is_some_and(|held| held.user_intent_epoch == epoch)
    {
        return;
    }
    let history = session.clone_history().await;
    let Some(content) = history.raw_items().iter().rev().find_map(|item| match item {
        codex_protocol::models::ResponseItem::Message { id: Some(id), role, content, .. }
            if role == "user" && codex_conversation::event_mapping::is_user_input_item_id(id) =>
        {
            Some(content)
        }
        _ => None,
    }) else {
        return;
    };
    let Some((text, path)) = content.iter().find_map(|part| match part {
        codex_protocol::models::ContentItem::InputText { text } => {
            exact_user_read_path(text).map(|path| (text, path))
        }
        _ => None,
    }) else {
        return;
    };
    // Reuse only the accepted, still-unresolved request pin. A model-authored
    // row cannot fabricate a new source-bound acceptance gate.
    let requirements = plan.requirement_texts.iter()
        .filter(|(_, requirement)| *requirement == text)
        .map(|(id, requirement)| (id.clone(), requirement.clone()))
        .collect::<BTreeMap<_, _>>();
    if !requirements.is_empty() {
        owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).held_exact_read =
            Some(HeldExactRead { user_intent_epoch: epoch, path: path.to_string(), requirements });
    }
}

pub(crate) async fn check_exact_read_plan_closure(
    step: &crate::session::step_context::StepContext,
    staged: &codex_conversation::plan_store::StagedPlanUpdate<'_>,
    mutation_revision: u64,
) -> Result<(), String> {
    let turn = &step.turn;
    let epoch = step.user_intent_epoch;
    let mut paths: BTreeSet<String> = staged.newly_completed_exact_input_pins()
        .filter_map(exact_user_read_path).map(str::to_owned).collect();
    let owner = turn.extension_data.get::<ObligationPrerequisites>();
    let witnesses = {
        let state = owner.as_ref().map(|owner| {
            owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if let Some(held) = state.as_ref().and_then(|state| state.held_exact_read.as_ref())
            .filter(|held| held.user_intent_epoch == epoch)
        {
            let staged = &staged.update;
            let unresolved = staged.lineage.obligation_summary(&staged.current).unresolved;
            if held.requirements.iter().any(|(id, text)| {
                !unresolved.contains(id)
                    && !staged.lineage.compaction_anchor_closed(&format!("[{id}] {text}"), true)
            }) {
                paths.insert(held.path.clone());
            }
        }
        paths.into_iter().map(|path| {
            let witness = state.as_ref().and_then(|state| state.witnessed_read(&path, epoch));
            (path, witness)
        }).collect::<Vec<_>>()
    };
    for (path, witness) in witnesses {
        if let Some(witness) = witness
            && witness.is_current(step.environments.primary(), &path, mutation_revision).await
        {
            continue;
        }
        return Err(format!(
            "The held exact-read obligation needs a complete native read of current source {path:?}; no plan changes were made."
        ));
    }
    Ok(())
}

fn names_exact_prerequisite(text: &str, path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let delimiter = |c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';');
    text.match_indices(path).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let mut after = text[start + path.len()..].chars();
        let end = after.next();
        before.is_none_or(delimiter)
            && (end.is_none_or(delimiter)
                || end == Some('.') && after.next().is_none_or(delimiter))
    })
}

/// User-only input is an explicit accepted-source contract. A failed read
/// proves absence, never that the agent is forbidden from supplying a remedy.
fn declares_user_only_prerequisite(text: &str, path: &str) -> bool {
    if path.is_empty() || path.contains(['\r', '\n']) {
        return false;
    }
    let plain = format!("Only the user can provide {path}; do not create or substitute it.");
    let quoted = format!("Only the user can provide `{path}`; do not create or substitute it.");
    [plain, quoted].iter().any(|declaration| {
        text.match_indices(declaration.as_str()).any(|(start, _)| {
            let before = text[..start].rsplit('\n').next().unwrap_or_default().trim_end();
            before.is_empty() || before.ends_with(['.', '!', '?'])
        })
    })
}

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

pub(crate) async fn observe_plan_validation(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    plan: &mut crate::plan_store::PlanExecutionSnapshot,
) {
    if plan.validation_receipts.is_empty() {
        return;
    }
    let receipts = Arc::clone(&plan.validation_receipts);
    let mut observed = BTreeMap::new();
    for receipt in receipts.iter() {
        // One native observation per exact proof/workload at this decision. Do
        // not carry a positive result across decisions: the local edit counter
        // misses outside writers and the native file revision is not a checksum.
        let key = (receipt.artifact_id.as_str(), receipt.argv.as_slice());
        let observation = if let Some(observation) = observed.get(&key) {
            *observation
        } else {
            let observation = match load_plan_validation_receipt(session, turn, &receipt.artifact_id).await {
                Ok(proof) => verify_plan_validation_receipt(turn, &proof, &receipt.argv).await,
                Err(error) => Err(error.model_reason()),
            };
            observed.insert(key, observation);
            observation
        };
        if let Err(reason) = observation {
            plan.reopen_stale_validation(receipt);
            plan.stale_validation_reasons.insert(receipt.obligation_id.clone(), reason);
            if reason == "source or binary revision no longer matches the retained receipt" {
                plan.changed_validation_dependencies.insert(receipt.obligation_id.clone());
            }
        }
    }
}

/// Validate a model-issued report against the current plan owner, exact native
/// read, and authentic user input. This reports an observed missing prerequisite
/// only: it neither resolves plan IDs nor grants work or certifies other options.
pub(crate) async fn report_blocked_prerequisite(
    invocation: &crate::tools::context::ToolInvocation,
    expected_revision: &str,
    mut args: BlockedPrerequisiteArgs,
) -> Result<Value, String> {
    let turn = &invocation.step_context.turn;
    let session = &invocation.session;
    let user_intent_epoch = invocation.step_context.user_intent_epoch;
    let _publication = tokio::select! {
        guard = session.services.plan_store.publication_guard() => guard,
        _ = invocation.cancellation_token.cancelled() => return Err("report_blocked cancelled".into()),
    };
    let mut plan = session.services.plan_store.execution_snapshot().await
        .ok_or("report_blocked requires an active unresolved plan")?;
    tokio::select! {
        biased;
        () = invocation.cancellation_token.cancelled() => return Err("report_blocked cancelled".into()),
        () = observe_plan_validation(session, turn, &mut plan) => {}
    }
    args.obligation_ids.sort_unstable();
    let mut current_ids = plan.obligations.unresolved.clone();
    current_ids.sort_unstable();
    if current_ids.is_empty() || args.obligation_ids != current_ids || plan.revision != expected_revision {
        return Err("report_blocked requires the current plan revision and every still-unresolved ID; finish independent work first".into());
    }
    if current_ids.iter().any(|id| {
        plan.requirement_texts
            .get(id)
            .is_none_or(|text| !names_exact_prerequisite(text, &args.path))
    }) {
        return Err("report_blocked cannot stop work while unresolved obligations do not name this prerequisite".into());
    }
    let (_scope_guard, scope) = tokio::select! {
        result = session.plan_scope_inputs() => result
            .map_err(|error| format!("report_blocked could not read accepted input provenance: {error}"))?,
        _ = invocation.cancellation_token.cancelled() => return Err("report_blocked cancelled".into()),
    };
    let source_is_authentic = scope.reconciliation_value()["scope_change_refs"]
        .as_array().is_some_and(|refs| refs.iter().any(|reference| {
            reference["input_id"].as_str() == Some(args.source.input_id.as_str())
                && reference["sha256"].as_str() == Some(args.source.sha256.as_str())
        }));
    if !source_is_authentic {
        return Err("report_blocked source must identify an authentic accepted user input".into());
    }
    let history = session.clone_history().await;
    let source_names_prerequisite = history.raw_items().iter().any(|item| {
        let codex_protocol::models::ResponseItem::Message {
            id: Some(id), role, content, ..
        } = item else {
            return false;
        };
        if id.as_str() != args.source.input_id.as_str() || role != "user" {
            return false;
        }
        content.iter().any(|part| {
            let codex_protocol::models::ContentItem::InputText { text } = part else {
                return false;
            };
            hex::encode(Sha256::digest(text.as_bytes())) == args.source.sha256
                && declares_user_only_prerequisite(text, &args.path)
                && current_ids.iter().any(|id| plan.requirement_texts.get(id) == Some(text))
        })
    });
    if !source_names_prerequisite {
        return Err("report_blocked requires an unresolved accepted user request explicitly declaring that only the user can provide this exact prerequisite and it must not be created or substituted".into());
    }
    let primary = invocation.step_context.environments.primary();
    let owner = turn.extension_data.get::<ObligationPrerequisites>()
        .ok_or("report_blocked requires a settled native NotFound receipt from this turn")?;
    let missing = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .reads.iter().find(|observed| {
            observed.receipt_call_id == args.receipt_call_id
                && observed.requested_path == args.path
                && observed.user_intent_epoch == user_intent_epoch
        }).cloned().ok_or("report_blocked receipt does not match the prerequisite")?;
    if !invocation.cancellation_token.run_until_cancelled(missing.is_current(primary))
        .await.ok_or("report_blocked cancelled")?
    {
        return Err("report_blocked could not confirm that the named source is still missing".into());
    }
    let mut receipts = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if invocation.cancellation_token.is_cancelled()
        || user_intent_epoch != session.input_queue.incorporated_user_intent_epoch()
        || turn.extension_data.get::<crate::agent::task_coordinator::AuthoredReceiptSealed>().is_some()
        || !receipts.reads.iter().any(|read| read.receipt_call_id == missing.receipt_call_id)
    {
        return Err("report_blocked no longer has current tool authority or evidence".into());
    }
    let output = serde_json::json!({
        "blocked_prerequisite": {
            "receipt_call_id": missing.receipt_call_id,
            "path": missing.native_path,
            "canonical_uri": missing.canonical_uri,
            "environment_id": missing.environment_id,
            "obligation_ids": current_ids,
            "plan_revision": plan.revision,
        },
        "request_state": "incomplete",
    });
    receipts.report = Some(BlockedPrerequisite {
        missing,
        plan_call_id: invocation.call_id.clone(),
        plan_revision: plan.revision,
        obligation_ids: current_ids,
    });
    Ok(output)
}

/// The gate can ask for another ordinary model decision; it cannot dispatch tools.
pub(crate) enum ObligationStoppingDecision {
    Allow,
    Continue(String),
    Suspend,
}

// The two ordinary deferrals concern one unsuccessful strategy: trying to
// finish without changing an outstanding requirement. Reaching the limit
// doesn't revoke tool or mutation authority; it changes the recovery route.
const MAX_STAGNANT_FINAL_DEFERRALS: u8 = 2;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObligationStoppingState {
    attempts: BTreeMap<String, u8>,
    credited_reads: BTreeSet<(String, String, String)>,
    credited_settlements: BTreeSet<String>,
    #[serde(default)]
    renewed_invalidations: BTreeSet<(String, String)>,
    #[serde(default)]
    reviewed_blockers: BTreeSet<String>,
    #[serde(default)]
    last_deferral_input: Option<(String, u64)>,
    #[serde(default)]
    progress_recovery_turn: Option<String>,
}

impl ObligationStoppingState {
    fn renew(&mut self, id: &str) {
        if let Some(attempts) = self.attempts.get_mut(id) {
            *attempts = 0;
            self.reviewed_blockers.remove(id);
        }
    }

    async fn observe_exact_reads(
        &mut self,
        plan: &crate::plan_store::PlanExecutionSnapshot,
        step: &crate::session::step_context::StepContext,
        mutation: u64,
        epoch: u64,
    ) {
        let Some(owner) = step.turn.extension_data.get::<ObligationPrerequisites>() else {
            return;
        };
        let reads = {
            let state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.recovery_reads.iter().filter_map(|((id, path), read)| {
                // Only a still-current, explicitly required acquisition renews its allowance.
                let credit = (id.clone(), path.clone(), read.digest.clone());
                (read.epoch == epoch && self.attempts.contains_key(id)
                    && plan.requirement_texts.get(id).and_then(|text| exact_user_read_path(text)) == Some(path)
                    && !self.credited_reads.contains(&credit))
                    .then(|| (credit, read.clone()))
            }).collect::<Vec<_>>()
        };
        let mut current = BTreeMap::new();
        for (credit, read) in reads {
            let (id, path, digest) = &credit;
            let key = (path.clone(), read.environment_id.clone(), read.canonical_uri.clone(), digest.clone());
            let matches = if let Some(matches) = current.get(&key) {
                *matches
            } else {
                let matches = read.is_current(step.environments.primary(), path, mutation).await;
                current.insert(key, matches);
                matches
            };
            if matches {
                self.renew(id);
                self.credited_reads.insert(credit);
            }
        }
    }

    fn observe_invalidated_dependencies(&mut self, plan: &crate::plan_store::PlanExecutionSnapshot) {
        // Only the current native validity check can reopen this receipt. The
        // same invalidated proof is one transition, even across cold resume.
        for receipt in &*plan.validation_receipts {
            if plan.changed_validation_dependencies.contains(&receipt.obligation_id)
                && self.renewed_invalidations.insert((receipt.obligation_id.clone(), receipt.artifact_id.clone()))
            {
                self.attempts.entry(receipt.obligation_id.clone()).or_insert(0);
                self.renew(&receipt.obligation_id);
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
            if self.plan.as_ref().map(|plan| &plan.revision) != plan.as_ref().map(|plan| &plan.revision) {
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
    pub(crate) fn completion_assessment(&self, mutation_revision: u64) -> codex_protocol::protocol::TurnCompletionAssessment {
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
                        .map(|pending| format!("Validation check {} had no terminal result at settlement.", pending.check))
                        .collect(),
                    capture_incomplete: self.validation_log_capture_incomplete,
                }
            });
        let gaps = !unmet.is_empty() || validation_uncertainty.is_some();
        codex_protocol::protocol::TurnCompletionAssessment {
            task_disposition: Some(codex_protocol::protocol::TurnTaskDisposition {
                schema_version: 1,
                plan_revision: self.plan.as_ref().map(|plan| plan.revision.clone()),
                input_revision: Some(self.input_revision.to_string()),
                mutation_revision,
                request_state: if gaps { "incomplete" } else { "acceptance_unproven" }.into(),
                artifact_state: "semantic_acceptance_unverified".into(),
                terminal_action: if gaps { "handoff_with_gaps" } else { "handoff_unverified" }.into(),
                unmet_obligations: unmet, evidence_refs,
                authority: "host_declared_plan_and_native_validation; not independent task acceptance".into(),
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
            }).collect(),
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

    pub(crate) async fn take_blocked_prerequisite(
        &self,
        step: &crate::session::step_context::StepContext,
        user_intent_epoch: u64,
    ) -> Option<BlockedPrerequisite> {
        let owner = step.turn.extension_data.get::<ObligationPrerequisites>()?;
        let report = owner.0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .report.take()?;
        let plan = self.unresolved_plan()?;
        let mut unresolved = plan.obligations.unresolved.clone();
        unresolved.sort_unstable();
        (report.plan_revision == plan.revision
            && report.obligation_ids == unresolved
            && report.missing.user_intent_epoch == user_intent_epoch
            && report.missing.is_current(step.environments.primary()).await)
            .then_some(report)
    }

    pub(crate) fn plan_snapshot(&self) -> Option<&crate::plan_store::PlanExecutionSnapshot> {
        self.plan.as_ref()
    }

    pub(crate) fn has_pending_validation_for_stop(&self) -> bool {
        !self.pending_validation_processes.is_empty()
    }

    pub(crate) fn pending_validation_process_ids(&self) -> Vec<u32> {
        self.pending_validation_processes
            .keys()
            .filter_map(|id| u32::try_from(*id).ok())
            .collect()
    }

    pub(crate) fn settle_pre_capture_validation(
        &mut self,
        receipts: &[(u32, crate::tools::context::ExecCommandToolOutput)],
    ) {
        if !receipts.is_empty() {
            // The new provider request has not run any tools. Settle only
            // observations of the original launches tracked on this turn.
            self.settle(&SamplingRequestSignalCollector::default(), receipts);
        }
    }

    pub(crate) async fn decide_obligation_stop(
        &mut self,
        session: &crate::session::Session,
        step: &crate::session::step_context::StepContext,
        settled_state: &SamplingRequestSettledState,
        epoch: u64,
        accepted_user_prompt: bool,
    ) -> std::io::Result<ObligationStoppingDecision> {
        let Some(plan) = self.plan.as_ref().filter(|plan| !plan.obligations.unresolved.is_empty()) else {
            return Ok(ObligationStoppingDecision::Allow);
        };
        use super::obligation_recovery_store;
        if self.obligation_stopping.is_none() {
            self.obligation_stopping = Some(obligation_recovery_store::load(session).await?
                .map(serde_json::from_value).transpose()
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
                .unwrap_or_default());
        }
        let prior = self.obligation_stopping.as_ref().expect("obligation checkpoint is loaded");
        let mut state = prior.clone();

        // Display renames and splits keep the original debt. While old debt
        // is open, only newly accepted, source-bound original work may open
        // another allowance, and it never resets the old requirement's count.
        let previous_debt_settled = prior.attempts.keys().all(|id| {
            !plan.obligations.unresolved.contains(id)
                && (plan.completed_requirement_ids.contains(id)
                    || plan.retired_requirement_ids.contains(id))
        });
        let tracked_sources: BTreeSet<&str> = prior.attempts.keys().filter_map(|id| {
            plan.original_input_sources.get(id).map(|source| source.sha256())
        }).collect();
        for id in &plan.obligations.unresolved {
            let new_source = plan.original_input_sources.get(id)
                .is_some_and(|source| !tracked_sources.contains(source.sha256()));
            if previous_debt_settled || new_source {
                state.attempts.entry(id.clone()).or_insert(0);
            }
        }

        // A previously open ID completed through the plan owner grants one
        // reconciliation opportunity, not another allowance for its siblings.
        let settled = state.attempts.keys().filter(|id| {
            plan.completed_requirement_ids.contains(*id) && !plan.obligations.unresolved.contains(*id)
        }).fold(false, |credited, id| state.credited_settlements.insert(id.clone()) || credited);
        state.observe_exact_reads(plan, step, settled_state.mutation_revision, epoch).await;
        state.observe_invalidated_dependencies(plan);
        let recoverable = plan.obligations.unresolved.iter().any(|id| {
            state.attempts.get(id).is_some_and(|attempts| *attempts < MAX_STAGNANT_FINAL_DEFERRALS)
        });
        let turn_id = &step.turn.sub_id;
        let current_input = (accepted_user_prompt && session.input_queue.is_current_user_intent(epoch))
            .then_some((turn_id, epoch));
        let fresh_input = current_input.is_some_and(|(turn_id, epoch)| {
            state.last_deferral_input.as_ref().is_none_or(|(previous_turn, previous_epoch)| {
                previous_turn != turn_id || epoch > *previous_epoch
            })
        });
        // Only attributed workspace changes earn this extra opportunity, not
        // arbitrary commands, repeated reads, or changes to the plan display.
        // Keep it one-shot for this turn even if more edits occur afterward.
        let attributed_mutation = settled_state.attributed_mutation_revision;
        let progress_recovery = attributed_mutation > self.last_obligation_deferral_mutation
            && state.progress_recovery_turn.as_ref() != Some(turn_id);
        let alternate_recovery = !settled && !recoverable && (fresh_input || progress_recovery);
        let blocker_review = if !settled && !recoverable && !alternate_recovery {
            state.attempts.keys().fold(false, |new, id| {
                let open = plan.obligations.unresolved.contains(id)
                    || (!plan.completed_requirement_ids.contains(id)
                        && !plan.retired_requirement_ids.contains(id));
                (open && state.reviewed_blockers.insert(id.clone())) || new
            })
        } else {
            false
        };
        if !settled && !recoverable && !blocker_review && !alternate_recovery {
            return Ok(ObligationStoppingDecision::Suspend);
        }
        let mut directive = format!(
            "Final answer deferred: unresolved requirement IDs {} (revision {}). Use the normal tools to advance the outstanding work, or recover an existing operation through its owner. Keep obligations not established as finished unresolved. Results already retained in this turn remain valid; do not repeat a completed read, search or check whose inputs have not changed. For a prerequisite explicitly reserved to the user, use update_plan.report_blocked with fresh native NotFound evidence and the authentic source. An unchanged failed attempt or generic blocker claim does not resolve this debt.",
            plan.obligations.unresolved.join(", "), plan.revision,
        );
        if !plan.stale_validation_ids.is_empty() {
            directive.push_str(" Retained native validation for some unresolved inventory IDs is not current; do not reuse those historical receipts.");
            for receipt in plan.validation_receipts.iter().filter(|receipt| {
                plan.stale_validation_reasons.contains_key(&receipt.obligation_id)
            }).take(4) {
                if let Some(reason) = plan.stale_validation_reasons.get(&receipt.obligation_id) {
                    directive.push_str(&format!(
                        " Validation for {} (receipt {}) was rejected: {reason}.",
                        receipt.obligation_id, receipt.artifact_id,
                    ));
                }
            }
        }
        if alternate_recovery {
            if fresh_input {
                directive.push_str(" New user input was accepted since the last deferral. Address the current request within its scope without closing unrelated obligations.");
            }
            if progress_recovery {
                state.progress_recovery_turn = Some(turn_id.clone());
                directive.push_str(" The workspace advanced since the last deferral. Continue from the attributed changes and use the owner workflow for any missing verification; do not replay the edit.");
            }
        }
        if let Some((turn_id, epoch)) = current_input
            && fresh_input
        {
            state.last_deferral_input = Some((turn_id.clone(), epoch));
        }
        if blocker_review {
            directive.push_str(" This strategy is stalled. Do not repeat the failed approach or draft another handoff. Recover an existing owner operation, choose a different applicable recovery route, or complete independent obligations. If a verified user-only prerequisite remains, invoke the appropriate user input path; if no permitted route exists, retain the concrete blocker and leave its obligation open.");
        }
        for id in &plan.obligations.unresolved {
            if let Some(attempts) = state.attempts.get_mut(id) {
                *attempts = attempts.saturating_add(1).min(MAX_STAGNANT_FINAL_DEFERRALS);
            }
        }
        if &state != prior {
            let record = serde_json::to_value(&state).map_err(std::io::Error::other)?;
            obligation_recovery_store::save(session, &record).await?;
            self.obligation_stopping = Some(state);
        }
        self.last_obligation_deferral_mutation = attributed_mutation;
        Ok(ObligationStoppingDecision::Continue(directive))
    }

    pub(crate) fn obligation_stop_assessment(
        &self,
        mutation_revision: u64,
        blocked: Option<&RequiredToolTerminal>,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let mut assessment = self.completion_assessment(mutation_revision);
        if let Some(disposition) = assessment.task_disposition.as_mut() {
            // Keep all unresolved IDs, including siblings of a blocked operation.
            // This receipt never claims every obligation was attempted or blocked.
            disposition.terminal_action = if let Some(blocked) = blocked {
                disposition.evidence_refs.push(format!("native:required_tool:{}", blocked.call_id));
                assessment.verification_gaps.push(blocked.message.clone());
                "blocked_required_operation"
            } else {
                "stopped_with_unresolved_obligations"
            }.into();
        }
        assessment
    }
}
