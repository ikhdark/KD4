use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::SandboxErr;
use codex_protocol::exec_output::ExecToolCallOutput;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::exec::ExecParams;
use crate::exec_policy::ExecApprovalRequest;
use crate::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::ShellType;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::command_output_artifact::capture::CapturedShellOutput;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::handlers::allows_inline_sandbox_approval;
use crate::tools::handlers::apply_granted_turn_permissions;
use crate::tools::handlers::apply_patch::intercept_apply_patch;
use crate::tools::handlers::command_not_started;
use crate::tools::handlers::command_permission_refusal;
use crate::tools::handlers::command_shape::CommandInvocation;
use crate::tools::handlers::command_shape::powershell_script_failure_advisory;
use crate::tools::handlers::implicit_granted_permissions;
use crate::tools::handlers::normalize_and_validate_additional_permissions;
use crate::tools::handlers::parse_arguments;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::prove_noprofile_powershell_direct_argv_async;
use crate::tools::runtimes::shell::ShellRequest;
use crate::tools::runtimes::shell::ShellRuntime;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;

use crate::tools::sandboxing::same_exec_authorization_envelope;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::protocol::ExecCommandSource;

use codex_tools::CanonicalToolResult;
use codex_tools::ToolName;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolOutputProjectionRange;
use codex_utils_path_uri::PathUri;

mod shell_command;

pub use shell_command::ShellCommandHandler;
pub(crate) use shell_command::ShellCommandHandlerOptions;
pub(crate) const VALIDATION_COMMAND_TIMEOUT_MS: u64 = 300_000;

impl crate::tools::handlers::command_shape::CommandShell for crate::shell::Shell {
    fn shell_type(&self) -> ShellType {
        self.shell_type
    }

    fn shell_path(&self) -> &std::path::Path {
        &self.shell_path
    }

    fn derive_exec_args(
        &self,
        command: &str,
        use_login_shell: bool,
    ) -> anyhow::Result<Vec<String>> {
        crate::shell::Shell::derive_exec_args(self, command, use_login_shell)
    }
}

#[derive(Debug, Deserialize)]
struct ShellCommandHookArgs {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    script_body: Option<String>,
}

fn parse_shell_command_hook_invocation(
    arguments: &str,
) -> Result<CommandInvocation, FunctionCallError> {
    let args: ShellCommandHookArgs = parse_arguments(arguments)?;
    CommandInvocation::from_parts(
        "shell_command",
        "command",
        args.command.as_deref(),
        args.kind.as_deref(),
        args.program.as_deref(),
        args.args.as_deref(),
        args.script_body.as_deref(),
    )
}

pub(super) struct RunExecLikeArgs {
    pub(super) max_output_tokens: Option<usize>,
    pub(super) quiet_on_success: bool,
    pub(super) validation: Option<crate::validation::CommandValidation>,
    pub(super) tool_name: ToolName,
    pub(super) exec_params: ExecParams,
    pub(super) stall_timeout_ms: Option<u64>,
    pub(super) cancellation_token: CancellationToken,
    pub(super) hook_command: String,
    pub(super) safety_command: Vec<String>,
    pub(super) shell_type: Option<ShellType>,
    pub(super) shell_wrapper_is_owned: bool,
    pub(super) is_powershell_script: bool,
    pub(super) additional_permissions: Option<AdditionalPermissionProfile>,
    pub(super) prefix_rule: Option<Vec<String>>,
    pub(super) session: Arc<crate::session::session::Session>,
    pub(super) turn: Arc<TurnContext>,
    pub(super) turn_environment: TurnEnvironment,
    pub(super) tracker: crate::tools::context::SharedTurnDiffTracker,
    pub(super) call_id: String,
    pub(super) tool_call_source: ToolCallSource,
    pub(super) attempt_key: Option<CommandAttemptKey>,
    pub(super) repair_notice: Option<String>,
    pub(super) command_repaired: bool,
    pub(super) force_fresh: bool,
    pub(super) validation_launch: bool,
}

pub(super) struct RunExecLikeResult {
    pub(super) output: FunctionToolOutput,
    pub(super) exit_code: Option<i32>,
    pub(super) validation_execution_outcome: ValidationExecutionOutcome,
    pub(super) canonical_output: Option<Vec<u8>>,
    pub(super) canonical_complete: bool,
    failure_excerpt: Option<FailureDiagnosticExcerpt>,
}

pub(super) fn shell_failure_sampling_signal(
    attempt_key: Option<&CommandAttemptKey>,
    command: &str,
    exit_code: Option<i32>,
    outcome: codex_tools::ToolOutputOutcome,
) -> Option<JsonValue> {
    if outcome == codex_tools::ToolOutputOutcome::Success {
        return None;
    }
    let action_fingerprint = attempt_key
        .map(CommandAttemptKey::fingerprint)
        .unwrap_or_else(|| hex::encode(Sha256::digest(command.as_bytes())));
    let outcome_fingerprint = match outcome {
        codex_tools::ToolOutputOutcome::TimedOut => "timeout".to_string(),
        _ => exit_code.map_or_else(|| "unknown-status".to_string(), |code| format!("exit-{code}")),
    };
    Some(json!({
        "outcome": "failure",
        "failure": {
            "fingerprint": format!(
                "shell.{action_fingerprint}.{outcome_fingerprint}"
            ),
        },
    }))
}

pub(super) fn shell_sampling_signal(
    attempt_key: Option<&CommandAttemptKey>,
    command: &str,
    exit_code: Option<i32>,
    canonical_output: Option<&[u8]>,
    outcome: codex_tools::ToolOutputOutcome,
) -> Option<JsonValue> {
    shell_failure_sampling_signal(attempt_key, command, exit_code, outcome).or_else(|| {
        (outcome == codex_tools::ToolOutputOutcome::Success).then(|| {
            let mut signal = crate::tools::context::semantic_evidence_sampling_signal(
                serde_json::json!(crate::tools::context::successful_command_evidence(
                    canonical_output.unwrap_or_default(),
                    Some(command),
                )),
            );
            signal["command_evidence"] = json!(true);
            signal["empty_output"] = json!(canonical_output.unwrap_or_default().is_empty());
            if let Some(lineage) = crate::tools::context::declared_lineage_evidence(
                canonical_output.unwrap_or_default(),
            ) {
                signal["declared_lineage"] = lineage;
            }
            signal
        })
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ValidationExecutionOutcome {
    ExecutedSuccess,
    ExecutedFailure,
    NotExecuted,
}

pub(super) struct LegacyShellToolOutput {
    pub(super) max_output_tokens: Option<usize>,
    pub(super) validation: Option<codex_protocol::validation::ValidationCommandContext>,
    pub(super) inner: FunctionToolOutput,
    pub(super) canonical_output: Option<Vec<u8>>,
    pub(super) canonical_complete: bool,
    failure_excerpt: Option<FailureDiagnosticExcerpt>,
    pub(super) exit_code: Option<i32>,
    pub(super) call_id: String,
    pub(super) validation_failure: bool,
}

impl ToolOutput for LegacyShellToolOutput {
    fn log_preview(&self) -> String {
        self.inner.log_preview()
    }

    fn success_for_logging(&self) -> bool {
        self.outcome_for_logging() == codex_tools::ToolOutputOutcome::Success
    }

    fn outcome_for_logging(&self) -> codex_tools::ToolOutputOutcome {
        self.inner.outcome_for_logging()
    }

    fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        let inner = self.inner.outcome_context();
        if inner.outcome != codex_tools::ToolOutputOutcome::Success {
            inner
        } else {
            codex_tools::ToolOutputOutcomeContext::new(self.outcome_for_logging())
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.inner.sampling_request_signal()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt> {
        self.inner.deterministic_continuation_receipts()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let mut canonical = self
            .canonical_output
            .clone()
            .map(CanonicalToolResult::bytes)
            .or_else(|| self.inner.canonical_result(payload))?;
        canonical.complete = self.canonical_complete;
        Some(canonical)
    }

    fn requires_canonical_artifact(&self) -> bool {
        !self.canonical_complete
            || self
                .canonical_output
                .as_deref()
                .is_some_and(|bytes| std::str::from_utf8(bytes).is_err())
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let mut metadata = self.inner.projection_metadata()?;
        metadata.requested_limit = self.max_output_tokens;
        let contextual_output = metadata.spillable_text.join("\n");
        metadata.fragments.insert(
            0,
            ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ProcessFinalStatus,
                format!("process final status: exit_code={:?}", self.exit_code),
            ),
        );
        if !contextual_output.is_empty() {
            metadata.fragments.push(ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ContextualSpillableText,
                contextual_output,
            ));
        }
        metadata.essential_inline["exit_code"] = serde_json::json!(self.exit_code);
        metadata.essential_inline["call_id"] = serde_json::json!(&self.call_id);
        metadata.essential_inline["capture_complete"] = serde_json::json!(self.canonical_complete);
        if let Some(validation) = self.validation.as_ref() {
            metadata.essential_inline["validation"] =
                crate::tools::context::declared_validation_metadata(validation);
        }
        if (self.validation_failure
            || matches!(
                self.outcome_for_logging(),
                codex_tools::ToolOutputOutcome::Failure | codex_tools::ToolOutputOutcome::TimedOut
            ))
            && let Some(excerpt) = &self.failure_excerpt
        {
            const VALIDATION_DIAGNOSTICS_ID: &str = "validation:diagnostics";
            metadata.fragments.insert(
                1,
                ToolOutputProjectionFragment::new(
                    if self.validation_failure {
                        ToolOutputProjectionFragmentKind::ValidationFailureOrFinalSummary
                    } else {
                        ToolOutputProjectionFragmentKind::ErrorOrDiagnostic
                    },
                    excerpt.text.clone(),
                )
                .with_id(VALIDATION_DIAGNOSTICS_ID),
            );
            if let Some(range) = excerpt.diagnostic_range.clone() {
                metadata.predetermined_ranges.push(range);
            }
        }
        Some(metadata)
    }

    fn to_response_item(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> codex_protocol::models::ResponseInputItem {
        self.inner.to_response_item(call_id, payload)
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<JsonValue> {
        self.inner.post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        let mut result = self.inner.code_mode_result(payload);
        let controls: serde_json::Map<String, JsonValue> =
            ["output_reference", "environment_receipt"]
                .into_iter()
                .filter_map(|key| {
                    self.inner
                        .essential_inline
                        .get(key)
                        .map(|value| (key.into(), value.clone()))
                })
                .collect();
        if !controls.is_empty() {
            if let Some(text) = result.as_str() {
                // Keep the legacy string API while carrying the same control
                // facts as direct projection, including cancelled settlements.
                result = JsonValue::String(format!("{text}\n{}", JsonValue::Object(controls)));
            } else if let Some(object) = result.as_object_mut() {
                object.extend(controls);
            }
        }
        if let (Some(validation), Some(object)) = (self.validation.as_ref(), result.as_object_mut())
        {
            object.insert(
                "validation".to_string(),
                crate::tools::context::declared_validation_metadata(validation),
            );
        }
        result
    }
}

pub(super) async fn run_exec_like(
    args: RunExecLikeArgs,
) -> Result<LegacyShellToolOutput, FunctionCallError> {
    let call_id = args.call_id.clone();
    let mut command_validation = args.validation.clone();
    if let Some(validation) = command_validation.as_mut() {
        validation.execution_context = Some(crate::validation::ValidationExecutionContext {
            environment_id: args.turn_environment.environment_id.clone(),
            command: args.exec_params.command.clone(),
            environment_fingerprint: validation_environment_hash(&args.exec_params.env),
            cwd: if args.turn_environment.environment.is_remote() {
                None
            } else {
                Some(args.exec_params.cwd.as_path().to_path_buf())
            },
        });
    }
    let validation = command_validation
        .as_ref()
        .and_then(|validation| validation.declared.clone());
    let validation_output_owned = args.validation_launch;
    let max_output_tokens = args.max_output_tokens;
    let mut result = run_exec_like_with_exit_code(args).await?;
    if let Some(observation) =
        codex_utils_pty::process_observation::ProcessObservationContext::current()
    {
        result.output.essential_inline.insert(
            "environment_receipt".into(),
            serde_json::json!(observation.snapshot()),
        );
    }
    if let Some(signal) = result.output.sampling_request_signal.as_mut() {
        crate::tools::context::attach_command_validation(
            signal,
            result.canonical_output.as_deref().unwrap_or_default(),
            command_validation.as_ref(),
            result.exit_code,
            result.validation_execution_outcome != ValidationExecutionOutcome::NotExecuted,
        );
    }
    if let Some(validation) = validation.as_ref() {
        let metadata = crate::tools::context::declared_validation_metadata(validation);
        result.output.body.push(
            codex_protocol::models::FunctionCallOutputContentItem::InputText {
                text: format!("Declared validation attribution (coverage unverified): {metadata}"),
            },
        );
    }
    let validation_failure = validation_output_owned
        && result.validation_execution_outcome == ValidationExecutionOutcome::ExecutedFailure;
    Ok(LegacyShellToolOutput {
        max_output_tokens,
        validation,
        inner: result.output,
        canonical_output: result.canonical_output,
        canonical_complete: result.canonical_complete,
        failure_excerpt: result.failure_excerpt,
        exit_code: result.exit_code,
        call_id,
        validation_failure,
    })
}

const MAX_FAILURE_DIAGNOSTIC_BYTES: usize = 12 * 1024;
const MAX_FAILURE_DIAGNOSTIC_LINES: usize = 200;

struct DiagnosticWindow {
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
    line_count: usize,
    critical: Option<(usize, usize)>,
}

impl DiagnosticWindow {
    fn range(&self, id: &str) -> Option<ToolOutputProjectionRange> {
        (!id.is_empty() && self.end > self.start).then(|| ToolOutputProjectionRange {
            id: id.to_string(),
            start_line: self.start_line,
            end_line: self.end_line,
        })
    }
}

fn diagnostic_window(text: &str) -> DiagnosticWindow {
    use std::collections::VecDeque;
    let mut tail = VecDeque::new();
    let mut offset = 0;
    let mut line_count = 0;
    let mut critical = None;
    let (mut start, mut end, mut start_line, mut end_line) = (0, 0, 1, 0);
    for line in text.split_inclusive('\n') {
        line_count += 1;
        let next = offset + line.len();
        if critical.is_none() {
            tail.push_back((offset, line_count));
            while tail.front().is_some_and(|&(first, number)| {
                next - first > MAX_FAILURE_DIAGNOSTIC_BYTES
                    || line_count - number >= MAX_FAILURE_DIAGNOSTIC_LINES
            }) {
                tail.pop_front();
            }
            if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                critical = Some((offset, line_count));
                start = offset;
                end = start;
                start_line = line_count;
                end_line = line_count - 1;
            }
        }
        if critical.is_some() && end == offset
            && next - start <= MAX_FAILURE_DIAGNOSTIC_BYTES
            && line_count - start_line < MAX_FAILURE_DIAGNOSTIC_LINES
        {
            end = next;
            end_line = line_count;
        }
        offset = next;
    }
    if text.len() <= MAX_FAILURE_DIAGNOSTIC_BYTES && line_count <= MAX_FAILURE_DIAGNOSTIC_LINES {
        (start, end, start_line, end_line) = (0, text.len(), 1, line_count);
    } else if critical.is_none() {
        (start, start_line) = tail.front().copied().unwrap_or((text.len(), line_count + 1));
        (end, end_line) = (text.len(), line_count);
    }
    DiagnosticWindow { start, end, start_line, end_line, line_count, critical }
}

pub(crate) fn validation_diagnostic_range(
    id: &str,
    canonical_output: &[u8],
) -> Option<ToolOutputProjectionRange> {
    if id.is_empty() || canonical_output.is_empty() {
        return None;
    }
    diagnostic_window(std::str::from_utf8(canonical_output).ok()?).range(id)
}

struct FailureDiagnosticExcerpt {
    text: String,
    diagnostic_range: Option<ToolOutputProjectionRange>,
    first_omitted_line_range: Option<(usize, usize)>,
}

/// Keep the payload bounded even when a single diagnostic cannot fit as a line.
/// Byte coordinates address the unchanged canonical log, including CRLF/Unicode.
fn failure_diagnostic_excerpt(id: &str, text: &str) -> FailureDiagnosticExcerpt {
    let window = diagnostic_window(text);
    let range = window.range(id);
    let (start, end, start_line) = if range.is_some() {
        (window.start, window.end, window.start_line)
    } else if let Some((start, line)) = window.critical {
        (start, text.floor_char_boundary(start.saturating_add(MAX_FAILURE_DIAGNOSTIC_BYTES).min(text.len())), line)
    } else {
        let start = text.ceil_char_boundary(text.len().saturating_sub(MAX_FAILURE_DIAGNOSTIC_BYTES));
        let line = window.line_count - text[start..].lines().count() + 1;
        (start, text.len(), line)
    };
    let excerpt = &text[start..end];
    let end_line = start_line
        + excerpt.bytes().filter(|&byte| byte == b'\n').count()
        - usize::from(excerpt.ends_with('\n'));
    let selection = if window.critical.is_some() {
        "diagnostic_match"
    } else {
        "bounded_tail_fallback (no diagnostic match)"
    };
    let first_omitted_line_range = if start > 0 {
        Some((1, start_line - usize::from(text.as_bytes()[start - 1] == b'\n')))
    } else if end < text.len() {
        Some((
            end_line + usize::from(excerpt.ends_with('\n')),
            window.line_count,
        ))
    } else {
        None
    };
    FailureDiagnosticExcerpt {
        text: format!(
            "Failure excerpt: canonical log bytes {start}..{end} (zero-based, end-exclusive); lines {start_line}..{end_line} (one-based, inclusive; boundary lines may be partial); selection={selection}\n{excerpt}"
        ),
        diagnostic_range: range,
        first_omitted_line_range,
    }
}

pub(super) async fn run_exec_like_with_exit_code(
    args: RunExecLikeArgs,
) -> Result<RunExecLikeResult, FunctionCallError> {
    if args
        .exec_params
        .sandbox_permissions
        .requests_sandbox_override()
        && !allows_inline_sandbox_approval(args.turn.approval_policy.value())
    {
        let effective_permissions = apply_granted_turn_permissions(
            args.session.as_ref(),
            args.turn_environment.environment.approval_scope_id(),
            args.exec_params.cwd.as_path(),
            args.exec_params.sandbox_permissions,
            args.additional_permissions.clone(),
        )
        .await;
        if !effective_permissions.permissions_preapproved {
            let approval_policy = args.turn.approval_policy.value();
            return Err(command_permission_refusal(format!(
                "approval policy is {approval_policy:?}; reject command — you should not ask for escalated permissions if the approval policy is {approval_policy:?}"
            )));
        }
    }

    let is_validation = args.validation_launch;
    run_exec_like_with_exit_code_inner(args, is_validation).await
}

pub(crate) fn validation_environment_hash(env: &HashMap<String, String>) -> String {
    let mut entries = env.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(name, _)| *name);
    let mut digest = Sha256::new();
    for (name, value) in entries {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(value.as_bytes());
        digest.update([0xff]);
    }
    hex::encode(digest.finalize())
}

async fn run_exec_like_with_exit_code_inner(
    args: RunExecLikeArgs,
    is_validation: bool,
) -> Result<RunExecLikeResult, FunctionCallError> {
    let RunExecLikeArgs {
        max_output_tokens,
        quiet_on_success,
        validation: _,
        tool_name,
        exec_params,
        stall_timeout_ms,
        cancellation_token,
        hook_command,
        safety_command,
        shell_type,
        shell_wrapper_is_owned,
        is_powershell_script,
        additional_permissions,
        prefix_rule,
        session,
        turn,
        turn_environment,
        tracker,
        call_id,
        tool_call_source,
        attempt_key,
        repair_notice,
        command_repaired,
        force_fresh,
        validation_launch,
    } = args;

    let fs = turn_environment.environment.get_filesystem();

    let explicit_env_overrides = turn
        .config
        .permissions
        .shell_environment_policy
        .r#set
        .clone();
    let exec_permission_approvals_enabled =
        session.features().enabled(Feature::ExecPermissionApprovals);
    let requested_additional_permissions = additional_permissions.clone();
    let effective_additional_permissions = apply_granted_turn_permissions(
        session.as_ref(),
        turn_environment.environment.approval_scope_id(),
        exec_params.cwd.as_path(),
        exec_params.sandbox_permissions,
        additional_permissions,
    )
    .await;
    let additional_permissions_allowed = exec_permission_approvals_enabled
        || (session.features().enabled(Feature::RequestPermissionsTool)
            && effective_additional_permissions.permissions_preapproved);
    let normalized_additional_permissions = implicit_granted_permissions(
        exec_params.sandbox_permissions,
        requested_additional_permissions.as_ref(),
        &effective_additional_permissions,
    )
    .map_or_else(
        || {
            normalize_and_validate_additional_permissions(
                additional_permissions_allowed,
                turn.approval_policy.value(),
                effective_additional_permissions.sandbox_permissions,
                effective_additional_permissions
                    .additional_permissions
                    .clone(),
                effective_additional_permissions.permissions_preapproved,
            )
        },
        |permissions| Ok(Some(permissions)),
    )?;

    let effective_permission_context = format!(
        "sandbox={:?};additional={:?};preapproved={};normalized={:?}",
        effective_additional_permissions.sandbox_permissions,
        effective_additional_permissions.additional_permissions,
        effective_additional_permissions.permissions_preapproved,
        normalized_additional_permissions,
    );
    let attempt_key =
        attempt_key.map(|key| key.with_permission_context(&effective_permission_context));

    // Fresh inline overrides require a policy that allows sandbox approval.
    // Sticky turn permissions have already been approved, so they should
    // continue through the normal exec approval flow for the command.
    if effective_additional_permissions
        .sandbox_permissions
        .requests_sandbox_override()
        && !effective_additional_permissions.permissions_preapproved
        && !allows_inline_sandbox_approval(turn.approval_policy.value())
    {
        let approval_policy = turn.approval_policy.value();
        return Err(command_permission_refusal(format!(
            "approval policy is {approval_policy:?}; reject command — you should not ask for escalated permissions if the approval policy is {approval_policy:?}"
        )));
    }

    if let Some(attempt_key) = attempt_key.as_ref()
        && let Err(blocked) = session
            .services
            .command_execution
            .begin_attempt_with_freshness(attempt_key, command_repaired, force_fresh)
            .await
    {
        return Err(command_not_started(
            blocked.render_for_model(),
        ));
    }

    // Intercept apply_patch if present.
    let apply_patch_cwd = PathUri::from_abs_path(&exec_params.cwd);
    let intercepted = intercept_apply_patch(
        validation_launch,
        &exec_params.command,
        &apply_patch_cwd,
        fs.as_ref(),
        turn_environment.clone(),
        session.clone(),
        turn.clone(),
        Some(&tracker),
        &call_id,
        tool_name.name.as_str(),
        cancellation_token.clone(),
    )
    .await;
    let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
    session
        .services
        .command_execution
        .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
        .await;
    let intercepted = match intercepted {
        Ok(intercepted) => intercepted,
        Err(err) => {
            if let Some(attempt_key) = attempt_key.as_ref() {
                err.record_attempt_failure(&session.services.command_execution, attempt_key)
                    .await;
            }
            return Err(err.into_error());
        }
    };
    if let Some(output) = intercepted {
        if let Some(attempt_key) = attempt_key.as_ref() {
            session
                .services
                .command_execution
                .record_exit(attempt_key, 0)
                .await;
        }
        return Ok(RunExecLikeResult {
            output,
            exit_code: Some(0),
            validation_execution_outcome: ValidationExecutionOutcome::ExecutedSuccess,
            canonical_output: None,
            canonical_complete: false,
            failure_excerpt: None,
        });
    }

    let source = ExecCommandSource::Agent;
    let emitter = ToolEmitter::shell(
        safety_command.clone(),
        exec_params.cwd.clone(),
        source,
    )
    .with_model_command_text(hook_command.clone())
    .with_captured_environment(&turn_environment)
    .with_max_output_tokens(max_output_tokens);
    let shell_events = ShellEventPublication {
        session: Arc::clone(&session),
        turn: Arc::clone(&turn),
        tracker: tracker.clone(),
        call_id: call_id.clone(),
        call_source: tool_call_source.clone(),
        execution_id: crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .map(|timing| timing.execution_id().0.clone()),
        emitter: Some(emitter),
        started: false,
        runtime: tokio::runtime::Handle::current(),
    }
    .begin()
    .await?;

    // This is a preliminary resolution used only for the policy compatibility check. The runtime
    // re-proves the inspectable safety projection against its final cwd and child environment
    // immediately before constructing the sandbox request.

    let proven_direct_argv = if is_powershell_script && !turn_environment.environment.is_remote() {
        prove_noprofile_powershell_direct_argv_async(
            &safety_command,
            exec_params.cwd.as_path(),
            &exec_params.env,
        )
        .await
    } else {
        None
    };

    let canonical_exec_approval_requirement = if let Some(proof) = proven_direct_argv.as_ref() {
        Some(
            session
                .services
                .exec_policy
                .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                    command: proof.command_for_policy(),
                    command_for_safety: None,
                    execution_context: (!turn_environment.environment.is_remote()).then_some((exec_params.cwd.as_path(), &exec_params.env)),
                    approval_policy: turn.approval_policy.value(),
                    permission_profile: crate::tools::sandboxing::command_permission_profile(&turn),
                    windows_sandbox_level: crate::tools::sandboxing::command_windows_sandbox_level(&turn),
                    sandbox_permissions: if effective_additional_permissions.permissions_preapproved
                    {
                        codex_protocol::models::SandboxPermissions::UseDefault
                    } else {
                        effective_additional_permissions.sandbox_permissions
                    },
                    prefix_rule: None,
                })
                .await,
        )
    } else {
        None
    };

    let exec_approval_request = ExecApprovalRequest {
        command: &exec_params.command,
        command_for_safety: Some(&safety_command),
        execution_context: (!turn_environment.environment.is_remote()).then_some((exec_params.cwd.as_path(), &exec_params.env)),
        approval_policy: turn.approval_policy.value(),
        permission_profile: crate::tools::sandboxing::command_permission_profile(&turn),
        windows_sandbox_level: crate::tools::sandboxing::command_windows_sandbox_level(&turn),
        sandbox_permissions: if effective_additional_permissions.permissions_preapproved {
            codex_protocol::models::SandboxPermissions::UseDefault
        } else {
            effective_additional_permissions.sandbox_permissions
        },
        prefix_rule,
    };
    let exec_approval_requirement = if shell_wrapper_is_owned {
        session
            .services
            .exec_policy
            .create_exec_approval_requirement_for_command(exec_approval_request)
            .await
    } else {
        session
            .services
            .exec_policy
            .create_exec_approval_requirement_for_direct_argv(exec_approval_request)
            .await
    };

    let approved_powershell_direct_argv = if let (Some(proof), Some(canonical_requirement)) =
        (proven_direct_argv, canonical_exec_approval_requirement)
        && same_exec_authorization_envelope(&exec_approval_requirement, &canonical_requirement)
        && let Some(command) = proof.into_command_for_state(
            &safety_command,
            exec_params.cwd.as_path(),
            &exec_params.env,
        ) {
        Some(command)
    } else {
        None
    };

    let req = ShellRequest {
        command: exec_params.command.clone(),
        command_for_approval: safety_command,
        shell_wrapper_is_owned,

        approved_powershell_direct_argv,
        turn_environment: turn_environment.clone(),
        shell_type,
        hook_command,
        cwd: exec_params.cwd.clone(),
        timeout_ms: exec_params.expiration.timeout_ms(),
        stall_timeout_ms,
        cancellation_token,
        env: exec_params.env.clone(),
        explicit_env_overrides,
        sandbox_permissions: effective_additional_permissions.sandbox_permissions,
        additional_permissions: normalized_additional_permissions,
        justification: exec_params.justification.clone(),
        exec_approval_requirement,
        validation_launch,
    };
    let mut orchestrator = ToolOrchestrator::new();
    let mut runtime = ShellRuntime::for_shell_command();
    let tool_ctx = ToolCtx {
        session: session.clone(),
        turn: turn.clone(),
        call_id: call_id.clone(),
        tool_name,
    };
    let validation_execution_wall_started_at = is_validation.then(Instant::now);
    let out = orchestrator
        .run(
            &mut runtime,
            &req,
            &tool_ctx,
            &turn,
            turn.approval_policy.value(),
        )
        .await
        .map(|result| result.output);
    let raw_capture = runtime.take_raw_output();
    let runtime_validation_attempt_started = runtime.take_last_validation_attempt_started();
    let validation_attempt_started = is_validation
        && (runtime_validation_attempt_started || shell_execution_output(&out).is_some());
    if validation_attempt_started {
        let duration = shell_execution_output(&out)
            .map(|output| output.duration)
            .unwrap_or_else(|| {
                validation_execution_wall_started_at
                    .map(|started_at| started_at.elapsed())
                    .unwrap_or_default()
            });
        turn.turn_timing_state
            .record_executed_validation_duration(duration);
    }
    shell_events
        .spawn_completion(ShellExecutionCompletion {
            out,
            raw_capture,
            max_output_tokens,
            quiet_on_success,
            attempt_key,
            hook_command: req.hook_command,
            shell_type,
            is_powershell_script,
            repair_notice,
        })
        .await
        .map_err(|error| FunctionCallError::Fatal(error.to_string()))?
}

struct ShellExecutionCompletion {
    out: Result<ExecToolCallOutput, ToolError>,
    raw_capture: Option<CapturedShellOutput>,
    max_output_tokens: Option<usize>,
    quiet_on_success: bool,
    attempt_key: Option<CommandAttemptKey>,
    hook_command: String,
    shell_type: Option<ShellType>,
    is_powershell_script: bool,
    repair_notice: Option<String>,
}

async fn finish_shell_execution(
    completion: ShellExecutionCompletion,
    publication: &ShellEventPublication,
    emitter: ToolEmitter,
) -> Result<RunExecLikeResult, FunctionCallError> {
    let ShellExecutionCompletion {
        out,
        raw_capture,
        max_output_tokens,
        quiet_on_success,
        attempt_key,
        hook_command,
        shell_type,
        is_powershell_script,
        repair_notice,
    } = completion;
    let session = &publication.session;
    let turn = &publication.turn;
    let tracker = &publication.tracker;
    let source_capture_truncated = match &out {
        Ok(output) => output.aggregated_output.truncated,
        Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Timeout { output })))
        | Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { output, .. }))) => {
            output.aggregated_output.truncated
        }
        Err(_) => false,
    };
    let exit_code = shell_execution_output(&out).map(|output| output.exit_code);
    let search_no_match = out.as_ref().ok().is_some_and(|output| {
        attempt_key
            .as_ref()
            .is_some_and(|key| key.is_search_no_match(exit_code))
            && !output.timed_out
            && output.stderr.text.is_empty()
            && !output.stdout.truncated
            && !output.stderr.truncated
            && !output.aggregated_output.truncated
    });
    let retry_exit_code = retry_exit_code(&out);
    if let (Some(attempt_key), Some(retry_exit_code)) = (attempt_key.as_ref(), retry_exit_code) {
        session
            .services
            .command_execution
            .record_exit(attempt_key, retry_exit_code)
            .await;
    }
    let execution_output = shell_execution_output(&out);
    let model_projection = execution_output.map(|output| {
        crate::tools::project_exec_output_text_with_budget(
            output,
            turn.model_info.truncation_policy.into(),
            max_output_tokens,
            Some(hook_command.as_str()),
        )
    });
    let post_tool_use_response = model_projection
        .as_ref()
        .map(|projection| JsonValue::String(projection.text.clone()));
    let advisory = execution_output.and_then(|output| {
        powershell_script_failure_advisory(
            shell_type,
            Some(output.exit_code),
            is_powershell_script,
            &output.aggregated_output.text,
        )
    });
    let canonical_complete = raw_capture
        .as_ref()
        .and_then(|capture| capture.canonical.as_ref())
        .is_some_and(|canonical| canonical.complete);
    let (canonical_output, captured_artifact) = match raw_capture {
        Some(capture) => (capture.canonical.map(|canonical| canonical.bytes), Some(capture.artifact)),
        None => (None, None),
    };
    // Metadata priorities alone do not affect an already-small model summary.
    // Render the same bounded, coordinate-labelled excerpt on that path too.
    let failure_excerpt = (!search_no_match
        && shell_tool_outcome(&out) != codex_tools::ToolOutputOutcome::Success)
        .then(|| std::str::from_utf8(canonical_output.as_deref()?).ok())
        .flatten()
        .filter(|text| !text.is_empty())
        .map(|text| failure_diagnostic_excerpt("validation:diagnostics", text));
    let failure_content = execution_output
        .zip(failure_excerpt.as_ref())
        .map(|(output, excerpt)| {
            let duration = (output.duration.as_secs_f32() * 10.0).round() / 10.0;
            let timeout = if output.timed_out {
                format!(
                    "\ncommand timed out after {} milliseconds",
                    output.duration.as_millis()
                )
            } else {
                String::new()
            };
            (
                format!(
                    "Exit code: {}\nWall time: {duration} seconds{timeout}\nOutput:\n{}",
                    output.exit_code, excerpt.text
                ),
                excerpt.first_omitted_line_range,
            )
        });
    let quiet_success_candidate = quiet_on_success && canonical_complete
        && out.as_ref().is_ok_and(|output| output.exit_code == 0 && !output.timed_out);
    let needs_recovery = canonical_complete
        && (quiet_success_candidate
            || model_projection.as_ref().is_some_and(|projection| projection.reduced)
            || failure_content.as_ref().is_some_and(|(_, range)| range.is_some()));
    let raw_output_artifact = match captured_artifact {
        Some(artifact) if !artifact.is_pending()
            && (!needs_recovery || !matches!(artifact, RawOutputArtifact::Empty)) => Some(artifact),
        _ if needs_recovery => match canonical_output.as_deref() {
            Some(bytes) => Some(crate::tools::command_output_artifact::create_raw_output_artifact(
                turn.config.codex_home.as_path(),
                &session.thread_id.to_string(),
                bytes,
            ).await),
            None => None,
        },
        _ => None,
    };
    let reduction_notice = raw_output_artifact.as_ref().and_then(|artifact| {
        let canonical = std::str::from_utf8(canonical_output.as_deref()?).ok()?;
        if !canonical_complete {
            return None;
        }
        let first_omitted_lines = if let Some((_, range)) = &failure_content {
            *range
        } else {
            // Equal lengths alone do not identify the retained source. A
            // reduced or decoded display may not share canonical coordinates.
            let source = &execution_output?.aggregated_output.text;
            if source != canonical {
                return None;
            }
            model_projection.as_ref()?.first_omitted_lines
        };
        artifact.reduction_notice(canonical, first_omitted_lines)
    });
    let quiet_success = quiet_success_candidate
        && raw_output_artifact.as_ref().is_some_and(
            crate::tools::command_output_artifact::RawOutputArtifact::capture_finalized_complete,
        );
    let output_bearing_result = shell_result_has_execution_output(&out);
    let tool_outcome = if search_no_match {
        codex_tools::ToolOutputOutcome::Success
    } else {
        shell_tool_outcome(&out)
    };
    let finish_result = emitter
        .finish(
            publication
                .context()
                .with_legacy_shell_search_no_match(search_no_match),
            out,
            /*applied_patch_delta*/ None,
        )
        .await;
    let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
    session
        .services
        .command_execution
        .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
        .await;
    let mut content = recover_output_bearing_shell_content(finish_result, output_bearing_result)
        .map_err(|error| {
            let reference =
                crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
                    raw_output_artifact.as_ref(),
                );
            // Fatal persistence errors must remain fatal, with their evidence.
            if let FunctionCallError::Fatal(message) = error {
                return FunctionCallError::Fatal(format!("{message}\nOutput reference: {reference}"));
            }
            let mut failure = error.failure();
            failure.details.get_or_insert_with(|| json!({}))["output_reference"] = reference;
            FunctionCallError::structured(failure)
        })?;
    if let Some((failure_content, _)) = failure_content {
        content = failure_content;
    }
    if quiet_success {
        content = crate::tools::context::QUIET_SUCCESS_SUMMARY.to_string();
    }
    if let Some(advisory) = advisory {
        content.push_str("\n\n");
        content.push_str(advisory);
    }
    if let Some(repair_notice) = repair_notice {
        content.push_str("\n\n");
        content.push_str(&repair_notice);
    }
    let mut essential_inline = serde_json::Map::new();
    essential_inline.insert(
        "output_reference".into(),
        crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
            raw_output_artifact.as_ref(),
        ),
    );
    if quiet_success {
        essential_inline.insert("quiet_success".into(), true.into());
        essential_inline.insert("success".into(), true.into());
        essential_inline.insert("exit_code".into(), 0.into());
        essential_inline.insert("process_exited".into(), true.into());
        essential_inline.insert("execution_state".into(), "exited".into());
        essential_inline.insert("retained_artifact_complete".into(), true.into());
        if let Some(artifact) = &raw_output_artifact
            && let (Some(id), Some(bytes), _) = artifact.model_projection()
            && bytes > 0
        {
            essential_inline.insert(
                "recovery".into(),
                json!({
                    "tool":"read_tool_output", "arguments":{
                        "artifact_id":id.to_string(),
                        "selectors":[{"kind":"bytes","start":0,"end":bytes}]
                    }
                }),
            );
        }
    }
    if let Some(raw_output_artifact) = raw_output_artifact {
        if let Some(id) = raw_output_artifact.model_projection().0 {
            essential_inline.insert("raw_output_artifact_id".to_string(), json!(id.to_string()));
        }
        insert_metadata_before_output(&mut content, &raw_output_artifact.render_for_model());
        if !quiet_success && let Some(notice) = reduction_notice {
            content.push('\n');
            content.push_str(&notice);
        }
    }
    if !canonical_complete {
        content.push_str("\n\n[original-byte capture incomplete or unavailable; recovery does not certify all producer output]");
    } else if source_capture_truncated {
        content
            .push_str("\n\n[display capture reduced; original bytes retained for exact recovery]");
    }
    let validation_execution_outcome = match exit_code {
        Some(0) => ValidationExecutionOutcome::ExecutedSuccess,
        Some(_) | None => ValidationExecutionOutcome::ExecutedFailure,
    };
    let output = FunctionToolOutput {
        essential_inline,
        body: vec![
            codex_protocol::models::FunctionCallOutputContentItem::InputText { text: content },
        ],
        canonical_body: None,
        success: Some(tool_outcome == codex_tools::ToolOutputOutcome::Success),
        outcome: Some(tool_outcome),
        post_tool_use_response,
        sampling_request_signal: shell_sampling_signal(
            attempt_key.as_ref(),
            hook_command.as_str(),
            if search_no_match { Some(0) } else { exit_code },
            canonical_output.as_deref(),
            tool_outcome,
        ),
        deterministic_continuation_receipts: Vec::new(),
        deterministic_continuation_owner_key: None,
        skip_disposition: None,
    };
    Ok(RunExecLikeResult {
        output,
        exit_code,
        validation_execution_outcome,
        canonical_output,
        canonical_complete,
        failure_excerpt,
    })
}

// Own the item separately from the abortable shell handler. Native process
// custody stays with its existing owner until the orchestration result returns.
struct ShellEventPublication {
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: crate::tools::context::SharedTurnDiffTracker,
    call_id: String,
    call_source: ToolCallSource,
    execution_id: Option<String>,
    emitter: Option<ToolEmitter>,
    started: bool,
    runtime: tokio::runtime::Handle,
}

impl ShellEventPublication {
    fn context(&self) -> ToolEventCtx<'_> {
        let mut ctx = ToolEventCtx::new(
            &self.session,
            &self.turn,
            &self.call_id,
            Some(&self.tracker),
        )
        .with_call_source(&self.call_source);
        ctx.execution_id = self.execution_id.as_deref();
        ctx
    }

    async fn begin(mut self) -> Result<Self, FunctionCallError> {
        let in_flight = crate::session::DurableHistoryCommitInFlight::begin(&self.session);
        let runtime = self.runtime.clone();
        let (delivery, receipt) = tokio::sync::oneshot::channel();
        runtime.spawn(async move {
            let _in_flight = in_flight;
            let result = self.emitter.as_ref().expect("unstarted shell emitter")
                .begin(self.context()).await;
            self.started = result.is_ok();
            let result = result
                .map(|()| self)
                .map_err(|error| FunctionCallError::Fatal(error.to_string()));
            // If cancellation already won, dropping the returned owner here
            // settles the started item before the original barrier is released.
            drop(delivery.send(result));
        });
        receipt.await.map_err(|error| FunctionCallError::Fatal(error.to_string()))?
    }

    fn spawn_completion(
        mut self,
        completion: ShellExecutionCompletion,
    ) -> tokio::task::JoinHandle<Result<RunExecLikeResult, FunctionCallError>> {
        let emitter = self.emitter.take().expect("started shell emitter");
        let in_flight = crate::session::DurableHistoryCommitInFlight::begin(&self.session);
        let runtime = self.runtime.clone();
        // Transfer the confirmed result before any accounting or artifact await.
        // Dropping the handler's join detaches this sole terminal publisher.
        runtime.spawn(async move {
            let _in_flight = in_flight;
            finish_shell_execution(completion, &self, emitter).await
        })
    }
}

impl Drop for ShellEventPublication {
    fn drop(&mut self) {
        if !self.started {
            return;
        }
        let Some(emitter) = self.emitter.take() else {
            return;
        };
        let in_flight = crate::session::DurableHistoryCommitInFlight::begin(&self.session);
        let retired = Self {
            session: Arc::clone(&self.session),
            turn: Arc::clone(&self.turn),
            tracker: self.tracker.clone(),
            call_id: self.call_id.clone(),
            call_source: self.call_source.clone(),
            execution_id: self.execution_id.clone(),
            emitter: None,
            started: false,
            runtime: self.runtime.clone(),
        };
        // No exit code, process state, or canonical output is inferred here.
        self.runtime.spawn(async move {
            let _in_flight = in_flight;
            if let Err(error) = emitter.emit(
                retired.context(),
                crate::tools::events::ToolEventStage::Failure(
                    crate::tools::events::ToolEventFailure::Message(
                        "Command handling was interrupted before the execution outcome was confirmed.".to_string(),
                    ),
                ),
            ).await {
                tracing::warn!(call_id = %retired.call_id, %error, "interrupted shell item publication failed");
            }
        });
    }
}

fn recover_output_bearing_shell_content(
    finish_result: Result<String, FunctionCallError>,
    output_bearing_result: bool,
) -> Result<String, FunctionCallError> {
    match finish_result {
        Err(FunctionCallError::RespondToModel(content)) if output_bearing_result => Ok(content),
        other => other,
    }
}

fn shell_result_has_execution_output(out: &Result<ExecToolCallOutput, ToolError>) -> bool {
    matches!(
        out,
        Ok(_)
            | Err(ToolError::Codex(CodexErr::Sandbox(
                SandboxErr::Timeout { .. }
            )))
            | Err(ToolError::Codex(CodexErr::Sandbox(
                SandboxErr::Denied { .. }
            )))
    )
}

fn shell_tool_outcome(
    out: &Result<ExecToolCallOutput, ToolError>,
) -> codex_tools::ToolOutputOutcome {
    match out {
        Ok(output) if output.timed_out => codex_tools::ToolOutputOutcome::TimedOut,
        Ok(output) if output.exit_code == 0 => codex_tools::ToolOutputOutcome::Success,
        Ok(_) | Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { .. }))) => {
            codex_tools::ToolOutputOutcome::Failure
        }
        Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Timeout { .. }))) => {
            codex_tools::ToolOutputOutcome::TimedOut
        }
        Err(_) => codex_tools::ToolOutputOutcome::Failure,
    }
}

fn retry_exit_code(out: &Result<ExecToolCallOutput, ToolError>) -> Option<i32> {
    match out {
        Ok(output) => Some(output.exit_code),
        Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Timeout { output })))
        | Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { output, .. }))) => {
            Some(output.exit_code)
        }
        Err(ToolError::Codex(_)) => Some(-1),
        Err(ToolError::Denied(_) | ToolError::ApprovalRefused(_)) => None,
        Err(ToolError::Rejected(_)) => Some(-1),
    }
}

fn shell_execution_output(
    out: &Result<ExecToolCallOutput, ToolError>,
) -> Option<&ExecToolCallOutput> {
    match out {
        Ok(output) => Some(output),
        Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Timeout { output })))
        | Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { output, .. }))) => {
            Some(output.as_ref())
        }
        Err(_) => None,
    }
}

fn insert_metadata_before_output(content: &mut String, metadata: &str) {
    const OUTPUT_SECTION: &str = "\nOutput:\n";

    if let Some(output_index) = content.find(OUTPUT_SECTION) {
        content.insert_str(output_index, &format!("\n{metadata}"));
    } else {
        content.push_str("\n\n");
        content.push_str(metadata);
    }
}
