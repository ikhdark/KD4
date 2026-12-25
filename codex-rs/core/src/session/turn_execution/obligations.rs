use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::tools::parallel::required_terminal::RequiredToolTerminal;

use super::TurnExecutionControl;

mod plan_settlement;

pub(crate) use plan_settlement::load_plan_validation_receipt;
pub(crate) use plan_settlement::observe_plan_validation;
pub(crate) use plan_settlement::verify_plan_validation_receipt;

const FINISH_INDEPENDENT_WORK: &str =
    "report_blocked requires the current plan revision and every still-unresolved ID; finish independent work first";
const PREREQUISITE_NOT_RESERVED: &str =
    "report_blocked requires an unresolved accepted user request explicitly declaring that only the user can provide this exact prerequisite and it must not be created or substituted";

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
}

#[derive(Clone)]
struct CompleteReadWitness {
    canonical_uri: String,
    environment_id: String,
    digest: String,
    epoch: u64,
    mutation: u64,
}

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

#[derive(Default)]
struct ObligationPrerequisites(Mutex<ObligationPrerequisiteState>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlockedPrerequisiteArgs {
    obligation_ids: Vec<String>,
    receipt_call_id: String,
    path: String,
    source: codex_conversation::plan_store::PlanInputReference,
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
    // Keep witnesses for explicit open reads even if later unrelated reads
    // evict entries from the bounded pre-plan cache.
    let required_path = |path: &str| plan.as_ref().is_some_and(|plan| {
        plan.obligations.unresolved.iter().any(|id| {
            plan.requirement_texts.get(id).and_then(|text| exact_user_read_path(text)) == Some(path)
        })
    });
    state.pinned_complete_reads.retain(|path, proof| proof.epoch == epoch && required_path(path));
    if required_path(requested_path) {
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

pub(crate) async fn check_exact_read_plan_closure(
    step: &crate::session::step_context::StepContext,
    staged: &codex_conversation::plan_store::StagedPlanUpdate<'_>,
    mutation_revision: u64,
) -> Result<(), String> {
    let turn = &step.turn;
    let epoch = step.user_intent_epoch;
    let paths: BTreeSet<&str> = staged.newly_completed_exact_input_pins()
        .filter_map(exact_user_read_path).collect();
    let owner = turn.extension_data.get::<ObligationPrerequisites>();
    let witnesses = {
        let state = owner.as_ref().map(|owner| {
            owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        paths.into_iter().map(|path| {
            let witness = state.as_ref().and_then(|state| state.witnessed_read(path, epoch));
            (path, witness)
        }).collect::<Vec<_>>()
    };
    for (path, witness) in witnesses {
        if let Some(witness) = witness
            && witness.is_current(step.environments.primary(), path, mutation_revision).await
        {
            continue;
        }
        return Err(format!(
            "The exact-read obligation needs a complete native read of current source {path:?}; no plan changes were made."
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
    // Accept explicit equivalents, not a mere mention of a missing file.
    // Match the path byte-for-byte even when the surrounding words vary in case.
    let mut fence = None;
    text.lines().any(|line| {
        let line = line.trim();
        if let Some(mark) = ["```", "~~~"].into_iter().find(|mark| line.starts_with(*mark)) {
            fence = match fence {
                Some(open) if open == mark => None,
                Some(open) => Some(open),
                None => Some(mark),
            };
            return false;
        }
        if fence.is_some() || line.starts_with('>') {
            return false;
        }
        line.match_indices(path).any(|(start, _)| {
            let mut before = &line[..start];
            let mut after = &line[start + path.len()..];
            if let Some(quote @ ('`' | '"' | '\'')) = before.chars().next_back() {
                let Some(rest) = after.strip_prefix(quote) else { return false };
                before = &before[..before.len() - 1];
                after = rest;
            }
            if !before.ends_with(char::is_whitespace) {
                return false;
            }
            let prefix = before.rsplit(['.', '!', '?']).next().unwrap_or_default().trim();
            if !["only the user can provide", "only the user can supply",
                "only I can provide", "only I can supply"]
                .iter().any(|form| prefix.eq_ignore_ascii_case(form))
            {
                return false;
            }
            let Some(rule) = after.trim_start().strip_prefix([';', '.']) else { return false };
            let (rule, _) = rule.split_once(['.', '!']).unwrap_or((rule, ""));
            ["do not create or substitute it", "don't create or substitute it",
                "you must not create or substitute it"]
                .iter().any(|form| rule.trim().eq_ignore_ascii_case(form))
        })
    })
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
        return Err(FINISH_INDEPENDENT_WORK.into());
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
    // The scope owner includes retained input pins even after compaction.
    // Authenticate the unresolved requirement itself, never a rendered summary.
    let source_names_prerequisite = current_ids.iter().any(|id| {
        plan.requirement_texts.get(id).is_some_and(|text| {
            hex::encode(Sha256::digest(text.as_bytes())) == args.source.sha256()
                && scope.authenticates_user_request(&args.source, plan.original_input_sources.get(id))
                && declares_user_only_prerequisite(text, &args.path)
        })
    });
    if !source_names_prerequisite {
        return Err(PREREQUISITE_NOT_RESERVED.into());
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
        "request_state": crate::task_disposition::TaskSettlement::MissingPrerequisite.request_state(),
    });
    receipts.report = Some(BlockedPrerequisite {
        missing,
        plan_call_id: invocation.call_id.clone(),
        plan_revision: plan.revision,
        obligation_ids: current_ids,
    });
    Ok(output)
}

impl TurnExecutionControl {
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
}
