//! Decode tool signals and derive stable outcome and validation evidence.

use std::borrow::Cow;

use codex_config::schema::canonicalize as canonicalize_json;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::plan_store::PlanUpdateEffect;
use crate::unified_exec::process_inventory::ProcessWaitStatus;

use super::AuthoritativeWaitDisposition;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use crate::tool_history::SourceDependencyV1;
use std::collections::BTreeSet;
use super::action_identity::canonical_tool_action;
use super::action_identity::tool_name_matches;

const NO_STRUCTURED_RECOVERY: &str =
    "owner supplied no structured recovery; inspect the retained diagnostic";

pub(super) fn is_validation_policy_refusal(signal: Option<&Value>) -> bool {
    signal.is_some_and(|signal| signal["validation_policy_refusal"] == true)
}

impl SamplingToolOutcome {
    pub(super) fn from_signal(
        ordinal: u64,
        outcome_context: ToolOutputOutcomeContext,
        plan: Option<UpdatePlanArgs>,
        signal: Option<&Value>,
    ) -> Self {
        let refused = is_validation_policy_refusal(signal);
        let signal = signal.filter(|_| !refused);
        let outcome_context = if refused {
            ToolOutputOutcomeContext::new(ToolOutputOutcome::Skipped)
        } else {
            outcome_context
        };
        let kind = sampling_tool_outcome_kind(outcome_context.outcome, signal);
        Self {
            ordinal,
            kind,
            skip_disposition: outcome_context.skip_disposition,
            compilation_evidence_reused: signal
                .is_some_and(crate::validation_task::is_compilation_evidence_reuse),
            plan: plan.filter(|_| !refused),
            verification_gap: signal.is_some_and(|value| is_plan_update(value) && value["verification_gap"] == true),
            plan_status_revision: signal
                .filter(|signal| is_plan_update(signal))
                .filter(|signal| {
                    signal["effect"] == PlanUpdateEffect::StatusOnly.as_str()
                        && signal["no_progress"] != true
                })
                .and_then(|signal| signal["revision"].as_str())
                .map(str::to_owned),
            quiet_code_mode_result: signal.is_some_and(|signal| signal["quiet_code_mode_result"] == true),
            source_evidence: sampling_source_evidence(signal),
            source_artifact_id: signal
                .and_then(|signal| signal["source_artifact_id"].as_str())
                .map(str::to_string),
            failure_fingerprint: None,
            failure_recovery: signal.and_then(failure_recovery_from_value),
            failure_is_terminal: sampling_failure_is_terminal(signal),
            failure_diagnosis_reused: false,
            failure_repeats_unchanged_attempt: false,
            canonical_artifact_required: false,
            nested_in_code_mode: false,
            scoped_artifact_recovery: false,
            scoped_wait_recovery: false,
            code_mode_cell_id: None,
            wraps_nested_terminal: signal
                .and_then(|signal| signal.get("nested_ordinal"))
                .and_then(Value::as_u64)
                .is_some(),
            tests_executed: signal.is_some_and(|signal| signal["command_validation"]["tests"] == true),
            validation_failure_excerpt: None,
            command_log_capture_incomplete: signal
                .is_some_and(|signal| signal["command_log_capture_incomplete"] == true),
            process_observation_progress: signal
                .is_some_and(|signal| signal["process_observation_progress"] == true),
            settled_process_wait: signal
                .and_then(|signal| signal.get("settled_process_wait"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|row| {
                    row["status"].as_str().and_then(ProcessWaitStatus::from_wire)
                        .is_some_and(ProcessWaitStatus::is_settled)
                })
                .filter_map(serialized_evidence_identity)
                .collect(),
            validation_mutation_revision: signal
                .and_then(|signal| signal["validation_mutation_revision"].as_u64()),
            background_process_id: signal
                .and_then(|signal| signal["background_process_id"].as_u64()),
            observed_process_id: signal.and_then(|signal| signal["observed_process_id"].as_u64()),
            collected_command_passed: signal.and_then(|signal| signal["collected_command_passed"].as_bool()),
            owner_wait_terminal: signal
                .and_then(|signal| signal.get("authoritative_wait_owner_v1"))
                .and_then(AuthoritativeWaitDisposition::from_proof)
                == Some(AuthoritativeWaitDisposition::Terminal),
        }
    }

    pub(super) fn plain(ordinal: u64, kind: SamplingToolOutcomeKind, plan: Option<UpdatePlanArgs>) -> Self {
        let outcome = match kind {
            SamplingToolOutcomeKind::Success => ToolOutputOutcome::Success,
            SamplingToolOutcomeKind::Yielded => ToolOutputOutcome::Yielded,
            SamplingToolOutcomeKind::Timeout => ToolOutputOutcome::TimedOut,
            SamplingToolOutcomeKind::Skipped => ToolOutputOutcome::Skipped,
            SamplingToolOutcomeKind::Failure
            | SamplingToolOutcomeKind::Blocked
            | SamplingToolOutcomeKind::Unknown
            | SamplingToolOutcomeKind::RecoverableCancellation => ToolOutputOutcome::Failure,
        };
        let mut sampling_outcome =
            Self::from_signal(ordinal, ToolOutputOutcomeContext::new(outcome), plan, None);
        // A plain outcome has already been classified by its caller. Preserve
        // distinctions that cannot be reconstructed from the coarse protocol
        // outcome alone (blocked and recoverable cancellation both serialize
        // as generic failures).
        sampling_outcome.kind = kind;
        sampling_outcome
    }

    pub(super) fn observation_identity(&self) -> Option<String> {
        if self.settled_process_wait.is_empty() {
            self.source_evidence.as_ref().and_then(value_evidence_identity)
        } else {
            // The action binds the requested handles. Only actual observations
            // contribute evidence; neither elapsed time nor pending siblings do.
            serialized_evidence_identity(&self.settled_process_wait)
        }
    }

    pub(super) fn is_failure_evidence(&self) -> bool {
        outcome_reopens_failure_evidence(self.kind, self.skip_disposition)
    }
}

fn outcome_reopens_failure_evidence(
    kind: SamplingToolOutcomeKind,
    skip_disposition: Option<ToolOutputSkipDisposition>,
) -> bool {
    match kind {
        SamplingToolOutcomeKind::Success
        | SamplingToolOutcomeKind::Yielded
        | SamplingToolOutcomeKind::Unknown => false,
        SamplingToolOutcomeKind::Skipped => {
            skip_disposition == Some(ToolOutputSkipDisposition::BlockingRequiredOperation)
        }
        SamplingToolOutcomeKind::Failure
        | SamplingToolOutcomeKind::Blocked
        | SamplingToolOutcomeKind::Timeout
        | SamplingToolOutcomeKind::RecoverableCancellation => true,
    }
}

fn sampling_tool_outcome_kind(
    outcome: ToolOutputOutcome,
    signal: Option<&Value>,
) -> SamplingToolOutcomeKind {
    let signalled = signal
        .and_then(|value| value.get("outcome"))
        .and_then(Value::as_str)
        .map(SamplingToolOutcomeKind::from_signal);
    match outcome {
        ToolOutputOutcome::Success => signalled.unwrap_or(SamplingToolOutcomeKind::Success),
        // A signal can refine a transport-level failure, but cannot turn it into
        // success, an advisory skip, or unclassified non-failure evidence.
        ToolOutputOutcome::Failure => match signalled {
            Some(
                kind @ (SamplingToolOutcomeKind::Blocked
                | SamplingToolOutcomeKind::Timeout
                | SamplingToolOutcomeKind::RecoverableCancellation),
            ) => kind,
            _ => SamplingToolOutcomeKind::Failure,
        },
        ToolOutputOutcome::TimedOut => SamplingToolOutcomeKind::Timeout,
        ToolOutputOutcome::Yielded => SamplingToolOutcomeKind::Yielded,
        ToolOutputOutcome::Skipped => SamplingToolOutcomeKind::Skipped,
    }
}

fn is_plan_update(signal: &Value) -> bool {
    signal.get("kind").and_then(Value::as_str) == Some("plan_update")
}

pub(super) fn sampling_plan(signal: Option<&Value>) -> Option<UpdatePlanArgs> {
    signal
        .filter(|value| is_plan_update(value))
        .and_then(|value| value.get("plan"))
        .and_then(|value| serde_json::from_value::<UpdatePlanArgs>(value.clone()).ok())
}

/// Only these native sources carry byte coverage. Resume views and unknown
/// evidence still participate in observation identity, not extent merging.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum CoverageSource {
    ReadFile,
    Artifact,
}

impl CoverageSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::ReadFile => "read_file",
            Self::Artifact => "artifact",
        }
    }

    pub(super) fn from_evidence(evidence: &Value) -> Option<Self> {
        let source = evidence["source"].as_str()?;
        [Self::ReadFile, Self::Artifact]
            .into_iter()
            .find(|kind| kind.as_str() == source)
    }
}

fn sampling_source_evidence(signal: Option<&Value>) -> Option<Value> {
    let signal = signal?;
    let evidence = signal.get("semantic_evidence").filter(|value| !value.is_null())?;
    if let Some(digest) = signal["resume_progress_sha256"].as_str()
        && CoverageSource::from_evidence(evidence) == Some(CoverageSource::ReadFile)
        && evidence["scope"]["path"] == crate::session::resume_inventory::LOCATOR
        && evidence["scope"]["environment"] == "host-context"
    {
        // A status observation is not an immutable file extent. Use the same
        // view identity for progress and repeated-action detection.
        return Some(serde_json::json!({
            "source": "resume_state",
            "scope": evidence["scope"],
            "identity": digest,
        }));
    }
    Some(evidence.clone())
}

fn sampling_failure_is_terminal(signal: Option<&Value>) -> bool {
    signal.is_some_and(value_failure_is_terminal)
}

fn failure_recovery_from_value(value: &Value) -> Option<Value> {
    let failure = value.get("tool_failure")
        .or_else(|| value.get("semantic_evidence")?.get("tool_failure"))?;
    // Reuse the owner's typed recovery contract, never infer alternatives from
    // changed filenames or a failure category alone. Handles retain identities.
    let failure: codex_protocol::tool_failure::ToolFailure =
        serde_json::from_value(failure.clone()).ok()?;
    serde_json::to_value(failure).ok()
}

pub(super) fn unstructured_failure_recovery(text: &str) -> Value {
    serde_json::json!({
        "blocker": bounded_validation_detail(text),
        "supported_alternative": null,
        "recovery_evidence": NO_STRUCTURED_RECOVERY,
    })
}

pub(super) fn serialized_evidence_identity(value: &impl Serialize) -> Option<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), value).ok()?;
    Some(hex::encode(hasher.finalize()))
}

pub(super) fn response_evidence_identity(response: &ResponseInputItem) -> Option<String> {
    match response {
        ResponseInputItem::Message {
            role,
            content,
            phase,
        } => serialized_evidence_identity(&(role, content, phase)),
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            serialized_evidence_identity(output)
        }
        ResponseInputItem::McpToolCallOutput { output, .. } => serialized_evidence_identity(output),
        ResponseInputItem::ToolSearchOutput {
            status,
            execution,
            tools,
            omitted_result_count,
            ..
        } => serialized_evidence_identity(&(status, execution, tools, omitted_result_count)),
    }
}

pub(super) fn value_evidence_identity(value: &Value) -> Option<String> {
    serialized_evidence_identity(&canonicalize_json(value))
}

pub(super) fn validation_command_label(argv: &[Value]) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let program = std::path::Path::new(program.as_str()?).file_name()?.to_str()?;
    // Shell payloads can be multiline or encoded. Name the launcher without
    // copying the script, environment, or raw execution context into the notice.
    match program.to_ascii_lowercase().as_str() {
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => return Some("PowerShell command".into()),
        "cmd" | "cmd.exe" => return Some("Command Prompt command".into()),
        _ => {}
    }
    let mut label = program.to_string();
    for arg in args.iter().map_while(Value::as_str) {
        if arg == "--" || arg.contains(['\n', '\r']) || label.len() + arg.len() > 124 {
            label.push_str(" …");
            break;
        }
        label.push(' ');
        label.push_str(arg);
    }
    Some(label)
}

pub(super) fn bounded_validation_detail(text: &str) -> String {
    let mut end = text.len().min(1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut detail = text[..end].to_string();
    if end < text.len() {
        detail.push('…');
    }
    detail
}

pub(super) fn validation_failure_excerpt(value: &Value) -> Option<String> {
    let texts = ["stderr", "error", "output", "message"]
        .into_iter()
        .filter_map(|key| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .collect::<Vec<_>>();
    // Reuse the command owner's diagnostic classifier before bounding text;
    // dependency build chatter must not crowd out the primary failure.
    let diagnostic = texts.iter().find_map(|text| {
        let mut lines = text.lines();
        let primary = lines.find(|line| codex_command_analysis::shell_output_summary::is_critical_output_line(line))?;
        Some(std::iter::once(primary).chain(lines.take(3)).collect::<Vec<_>>().join("\n"))
    });
    let excerpt = diagnostic.as_deref().or_else(|| texts.first().copied()).map(bounded_validation_detail)
        .map(|text| match value.get("exit_code").and_then(Value::as_i64) {
            Some(code) => format!("exit {code}; {text}"),
            None => text,
        });
    // Name where the complete output is, so it is read rather than sought
    // through a guessed status tool (audit 2026-10-22 #29).
    let artifact = value
        .get("raw_output_artifact_id")
        .and_then(Value::as_str)
        .or_else(|| value.get("output_reference")?.get("artifact_id")?.as_str())
        .filter(|id| !id.is_empty())
        .map(|id| format!("full output: read_tool_output artifact_id {id}"));
    match (excerpt, artifact) {
        (Some(excerpt), Some(artifact)) => Some(format!("{excerpt}; {artifact}")),
        (excerpt, artifact) => excerpt.or(artifact),
    }
}

fn value_failure_is_terminal(value: &Value) -> bool {
    let Value::Object(fields) = value else {
        return false;
    };

    fields.get("retryable").and_then(Value::as_bool) == Some(false)
        || fields
            .get("failure")
            .and_then(Value::as_object)
            .and_then(|failure| failure.get("retryable"))
            .and_then(Value::as_bool)
            == Some(false)
}

fn canonical_response_body(response: &ResponseInputItem) -> Option<Value> {
    let mut value = serde_json::to_value(response).ok()?;
    if let Value::Object(object) = &mut value {
        object.remove("call_id");
    }
    Some(canonicalize_json(&value))
}

pub(super) fn canonical_authoritative_result(response: &ResponseInputItem) -> Option<Value> {
    response_output_text(response)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|value| canonicalize_json(&value))
        .or_else(|| canonical_response_body(response))
}

pub(super) fn response_output_text(response: &ResponseInputItem) -> Option<Cow<'_, str>> {
    let output = match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => output,
        _ => return None,
    };
    match &output.body {
        codex_protocol::models::FunctionCallOutputBody::Text(text) => Some(Cow::Borrowed(text)),
        codex_protocol::models::FunctionCallOutputBody::ContentItems(_) => {
            output.body.to_text().map(Cow::Owned)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SamplingToolOutcomeKind {
    Success,
    Yielded,
    Unknown,
    Failure,
    Blocked,
    Timeout,
    RecoverableCancellation,
    Skipped,
}

impl SamplingToolOutcomeKind {
    pub(crate) const fn from_control_success(success: bool) -> Self {
        if success { Self::Success } else { Self::Failure }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Yielded => "yielded",
            Self::Unknown => "unknown",
            Self::Failure => "failure",
            Self::Blocked => "blocked",
            Self::Timeout => "timeout",
            Self::RecoverableCancellation => "recoverable_cancellation",
            Self::Skipped => "skipped",
        }
    }

    // Only the transport can certify a yield. An unrecognized signal is not
    // equivalent to an absent signal on a successful transport.
    pub(crate) fn from_signal(value: &str) -> Self {
        [
            Self::Blocked,
            Self::Timeout,
            Self::RecoverableCancellation,
            Self::Failure,
            Self::Skipped,
            Self::Success,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
        .unwrap_or(Self::Unknown)
    }
}

#[derive(Clone, Debug)]
pub(super) struct SamplingToolOutcome {
    pub(super) ordinal: u64,
    pub(super) kind: SamplingToolOutcomeKind,
    skip_disposition: Option<ToolOutputSkipDisposition>,
    pub(super) compilation_evidence_reused: bool,
    pub(super) plan: Option<UpdatePlanArgs>,
    pub(super) plan_status_revision: Option<String>,
    pub(super) verification_gap: bool,
    pub(super) quiet_code_mode_result: bool,
    pub(super) source_evidence: Option<Value>,
    pub(super) source_artifact_id: Option<String>,
    pub(super) failure_fingerprint: Option<String>,
    pub(super) failure_recovery: Option<Value>,
    pub(super) failure_is_terminal: bool,
    pub(super) failure_diagnosis_reused: bool,
    /// Operation history proves an identical failure of the same operation
    /// and input against unchanged observed state; not new failure evidence.
    pub(super) failure_repeats_unchanged_attempt: bool,
    pub(super) canonical_artifact_required: bool,
    pub(super) nested_in_code_mode: bool,
    pub(super) scoped_artifact_recovery: bool,
    pub(super) scoped_wait_recovery: bool,
    pub(super) code_mode_cell_id: Option<String>,
    pub(super) wraps_nested_terminal: bool,
    pub(super) tests_executed: bool,
    pub(super) validation_failure_excerpt: Option<String>,
    pub(super) command_log_capture_incomplete: bool,
    pub(super) process_observation_progress: bool,
    /// Per-handle observations from a settled group, never proof of collection.
    pub(super) settled_process_wait: Vec<String>,
    pub(super) validation_mutation_revision: Option<u64>,
    pub(super) background_process_id: Option<u64>,
    pub(super) observed_process_id: Option<u64>,
    pub(super) collected_command_passed: Option<bool>,
    /// The authoritative wait owner reported its dependency already terminal.
    pub(super) owner_wait_terminal: bool,
}

/// Bind validation settlement to a command owner's definitive collection, never
/// to successful status/event subscriptions, input acknowledgements or stale handles.
pub(crate) fn validation_scope_signal(
    tool_name: &ToolName,
    payload: &ToolPayload,
    signal: Option<Value>,
    _dependencies: Option<&BTreeSet<SourceDependencyV1>>,
    _default_cwd: &std::path::Path,
    _environment_id: &str,
) -> Option<Value> {
    if !tool_name_matches(tool_name, "write_stdin") {
        return signal;
    }
    let mut signal = signal?;
    // A collection may carry the original command's public validation
    // metadata, but cannot register a fresh launch (even across turns).
    if let Some(fields) = signal.as_object_mut() {
        fields.remove("command_validation");
    }
    if signal["collected_command_passed"].is_boolean()
        && let Some(process_id) = canonical_tool_action(payload).value["session_id"].as_u64()
    {
        signal["observed_process_id"] = serde_json::json!(process_id);
    }
    Some(signal)
}
