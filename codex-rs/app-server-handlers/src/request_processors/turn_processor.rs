use super::config_errors::ConfigLoadResultExt;
use tracing::Instrument;
use super::AbsolutePathBuf;
use super::AdditionalContextEntry;
use super::AdditionalContextKind;
use super::AnalyticsEventsClient;
use super::AnalyticsJsonRpcError;
use super::Arc;
use super::AuthManager;
use super::BugCreateParams;
use super::BugCreateResponse;
use super::CancellationToken;
use super::ClientResponsePayload;
use super::CodexErr;
use super::CodexErrorInfo;
use super::CodexResult;
use super::CodexThread;
use super::CodexThreadSettingsOverrides;
use super::CollaborationMode;
use super::Config;
use super::ConfigManager;
use super::ConfigOverrides;
use super::ConnectionRequestId;
use super::CoreInputItem;
use super::INPUT_TOO_LARGE_ERROR_CODE;
use super::InputError;
use super::JSONRPCErrorError;
use super::LOCAL_ENVIRONMENT_ID;
use super::MAX_USER_INPUT_TEXT_CHARS;
use super::Op;
use super::OutgoingMessageSender;
use super::Personality;
use super::ReasoningEffort;
use super::ReasoningSummary;
use super::ResponseItem;
use super::Result;
use super::SteerInputError;
use super::TaskTracker;
use super::ThreadInjectItemsParams;
use super::ThreadInjectItemsResponse;
use super::ThreadManager;
use super::ThreadSettingsUpdateParams;
use super::ThreadSettingsUpdateResponse;
use super::ThreadStateManager;
use super::Turn;
use super::TurnEnvironmentSelection;
use super::TurnEnvironmentSelections;
use super::TurnError;
use super::TurnInterruptParams;
use super::TurnInterruptResponse;
use super::TurnItemsView;
use super::TurnStartParams;
use super::TurnStartResponse;
use super::TurnStatus;
use super::TurnSteerParams;
use super::TurnSteerRequestError;
use super::TurnSteerResponse;
use super::V2UserInput;
use super::builtin_collaboration_mode_presets;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::resolve_request_cwd;
use super::resolve_runtime_workspace_roots;
use super::resolve_turn_environment_selections;
use crate::thread_state::DirectTurnStartRegistration;
use crate::thread_state::PendingDirectTurnStart;
use codex_app_server_protocol_types::BugCreateStatus;
use codex_core::CodexResponsesMetadata;
use codex_core::ModelClient;
use codex_core::Prompt;
use codex_core::ResponseEvent;
use codex_features::Feature;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider_info::ModelProviderInfo;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind as CoreAdditionalContextKind;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::Submission;
use codex_state::BugAttemptReceipt;
use codex_state::BugClaim;
use codex_state::BugClassification;
use codex_state::BugCreateParams as StateBugCreateParams;
use codex_state::BugFailureCategory;
use codex_state::BugStore;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;

use crate::image_url::image_url_error;

const DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR: &str =
    "direct app-server input is not allowed for multi-agent v2 sub-agents";
const MAX_ADDITIONAL_CONTEXT_ENTRIES: usize = 64;
const MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES: usize = 256;
const MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES: usize = 128 * 1_024;
const MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES: usize = 128 * 1_024;
// Bound only the start request's observation, never the original terminal owner.
const TURN_START_FINALIZATION_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// Bound a re-sent start's wait for the start it repeats to reach core.
const TURN_START_RESEND_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
// Context fragments cap each escaped value at approximately 4,000 tokens.
const MAX_ADDITIONAL_CONTEXT_VALUE_RENDERED_BYTES: usize = 16 * 1_024;
const ESTIMATED_ADDITIONAL_CONTEXT_WRAPPER_BYTES: usize = 96;

pub(super) fn task_wall_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Observations are not independent acceptance proof or client acknowledgements.
/// Wall time joins persisted/external evidence; elapsed time is same-process only.
pub(super) fn observe_task_boundary(
    thread_id: ThreadId,
    task_id: &str,
    turn_id: Option<&str>,
    phase: &str,
    at_unix_ms: u64,
    elapsed_ms: Option<u64>,
) {
    tracing::info!(target: "codex_task_observation", schema_version = 1,
        %thread_id, task_id, turn_id, phase, at_unix_ms, elapsed_ms,
        clock = "unix_wall_ms", "task boundary observation");
}

fn validate_turn_interrupt_target(
    latest_turn: Option<(&str, &TurnStatus)>,
    is_running: bool,
    requested_turn_id: &str,
) -> Result<(), JSONRPCErrorError> {
    if let Some((latest_turn_id, status)) = latest_turn {
        if *status != TurnStatus::InProgress {
            return Err(invalid_request("no active turn to interrupt"));
        }
        if latest_turn_id != requested_turn_id {
            return Err(invalid_request(format!(
                "expected active turn id {requested_turn_id} but found {latest_turn_id}"
            )));
        }
    } else if !is_running {
        return Err(invalid_request("no active turn to interrupt"));
    }
    Ok(())
}

fn active_turn_in_progress_error(turn_id: Option<&str>) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "thread already has an active turn; use turn/steer to add input to that turn",
    );
    let mut data = serde_json::json!({ "reason": "activeTurnInProgress" });
    if let (Some(turn_id), Value::Object(data)) = (turn_id, &mut data) {
        data.insert("turnId".to_string(), Value::String(turn_id.to_string()));
    }
    error.data = Some(data);
    error
}

fn validate_turn_start_target(active_turn_id: Option<&str>) -> Result<(), JSONRPCErrorError> {
    if active_turn_id.is_some() {
        return Err(active_turn_in_progress_error(active_turn_id));
    }
    Ok(())
}

fn canonicalize_task_fingerprint_json(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                canonicalize_task_fingerprint_json(value);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                canonicalize_task_fingerprint_json(value);
            }
            let mut entries = std::mem::take(values).into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            values.extend(entries);
        }
        _ => {}
    }
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        Digest::update(&mut self.0, buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
fn task_fingerprint_envelope(
    request: Value,
    workspace_identity: &str,
    settings_identity: &str,
) -> Value {
    // json!(request) serializes &Value into a second full tree. Preserve both
    // ownership and the existing envelope key order instead.
    Value::Object(serde_json::Map::from_iter([
        ("request".to_string(), request),
        ("workspace".to_string(), Value::String(workspace_identity.to_string())),
        ("settings".to_string(), Value::String(settings_identity.to_string())),
    ]))
}

async fn environment_fallback_cwd(
    selections: &[TurnEnvironmentSelection],
    fallback: impl std::future::Future<Output = AbsolutePathBuf>,
) -> AbsolutePathBuf {
    match selections
        .iter()
        .find(|selection| selection.environment_id == LOCAL_ENVIRONMENT_ID)
        .and_then(|selection| selection.cwd.to_abs_path().ok())
    {
        Some(cwd) => cwd,
        None => fallback.await,
    }
}

/// The request as sent, without the per-send clientUserMessageId.
fn canonical_turn_request(params: &TurnStartParams) -> Value {
    let mut request = serde_json::to_value(params).unwrap_or(Value::Null);
    if let Value::Object(request) = &mut request {
        request.remove("clientUserMessageId");
    }
    canonicalize_task_fingerprint_json(&mut request);
    request
}

fn sha256_json(value: &Value) -> Option<String> {
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(hex::encode(writer.0.finalize()))
}

/// What one turn/start asked for on its thread: the request and its mapped
/// additional context, without thread settings, so a re-send still matches
/// after the first start has changed those settings.
fn turn_request_identity(
    request_sha256: &str,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Option<String> {
    let context = serde_json::to_value(additional_context).ok()?;
    Some(format!("{request_sha256}.{}", sha256_json(&context)?))
}

/// Returns (task fingerprint, sha256 of the request alone).
fn normalized_task_fingerprint(
    params: &TurnStartParams,
    workspace_identity: &str,
    settings_identity: &str,
) -> Option<(String, String)> {
    let request = canonical_turn_request(params);
    normalized_task_fingerprint_pair(&request, workspace_identity, settings_identity)
}

fn normalized_task_fingerprint_pair(
    request: &Value,
    workspace: &str,
    settings: &str,
) -> Option<(String, String)> {
    use std::io::Write;

    struct Both<'a> {
        request: Sha256,
        envelope: &'a mut Sha256Writer,
    }
    impl Write for Both<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Digest::update(&mut self.request, bytes);
            self.envelope.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut envelope = Sha256Writer(Sha256::new());
    // This order is part of the existing task fingerprint encoding.
    envelope.write_all(b"{\"request\":").ok()?;
    let mut both = Both {
        request: Sha256::new(),
        envelope: &mut envelope,
    };
    serde_json::to_writer(&mut both, request).ok()?;
    let request_hash = both.request.finalize();
    envelope.write_all(b",\"workspace\":").ok()?;
    serde_json::to_writer(&mut envelope, workspace).ok()?;
    envelope.write_all(b",\"settings\":").ok()?;
    serde_json::to_writer(&mut envelope, settings).ok()?;
    envelope.write_all(b"}").ok()?;
    Some((hex::encode(envelope.0.finalize()), hex::encode(request_hash)))
}

#[cfg(test)]
mod fingerprint_audit_tests {
    use super::*;

    #[test]
    fn turn_fingerprint_tee_matches_legacy_request_and_envelope_bytes() {
        let workspace = "C:\\test\\workspace\n☃";
        let settings = "settings\t\0";
        for request in [
            Value::Null,
            serde_json::json!({"threadId": "a", "input": [{"text": "ordinary"}]}),
            serde_json::json!({"input": [{"text": "literal \0 and Unicode 🦀"}],
                "outputSchema": {"properties": {"z": {"type": "number"}, "a": {"type": "object"}}}}),
        ] {
            let request_hash = sha256_json(&request).unwrap();
            let task_hash = sha256_json(&task_fingerprint_envelope(
                request.clone(), workspace, settings,
            )).unwrap();
            assert_eq!(
                normalized_task_fingerprint_pair(&request, workspace, settings),
                Some((task_hash, request_hash)),
            );
        }
    }
}

fn task_workspace_identity(
    params: &TurnStartParams,
    fallback_cwd: &AbsolutePathBuf,
    fallback_roots: &[AbsolutePathBuf],
) -> String {
    let effective_cwd = params
        .cwd
        .as_ref()
        .and_then(|cwd| AbsolutePathBuf::from_absolute_path(cwd).ok())
        .map(|cwd| format!("{cwd:?}"))
        .unwrap_or_else(|| format!("{fallback_cwd:?}"));
    let effective_roots = params
        .runtime_workspace_roots
        .as_deref()
        .unwrap_or(fallback_roots);
    format!("cwd={effective_cwd};roots={effective_roots:?}")
}

fn identical_task_in_flight_error(
    existing: &crate::thread_state::InFlightTaskReference,
) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "an identical task is already running; attach to the existing task or wait for it to finish",
    );
    error.data = Some(serde_json::json!({
        "reason": "identicalTaskInFlight",
        "threadId": existing.thread_id.to_string(),
        "turnId": existing.turn_id,
    }));
    error
}

fn in_flight_task_capacity_error() -> JSONRPCErrorError {
    codex_app_server_protocol_types::overloaded_error(
        codex_app_server_protocol_types::OverloadReason::InFlightTaskCapacity,
        "too many distinct tasks are already running; retry after an active task completes",
    )
}

struct TurnStartPreparationGuard {
    manager: ThreadStateManager,
    background_tasks: TaskTracker,
    thread_id: ThreadId,
    turn_id: String,
    armed: bool,
}

impl TurnStartPreparationGuard {
    fn disarm(&mut self) { self.armed = false; }
}

impl Drop for TurnStartPreparationGuard {
    fn drop(&mut self) {
        if self.armed {
            let manager = self.manager.clone();
            let thread_id = self.thread_id;
            let turn_id = self.turn_id.clone();
            self.background_tasks.spawn(async move {
                manager.release_turn_start(thread_id, &turn_id).await;
            });
        }
    }
}

enum TurnStartAdmission {
    Claimed(TurnStartPreparationGuard),
    Replay(String),
}

async fn claim_turn_start_before_connection_updates<F, Fut>(
    thread_state_manager: &ThreadStateManager,
    background_tasks: &TaskTracker,
    task_fingerprint: Option<&str>,
    thread_id: ThreadId,
    turn_id: &str,
    client_submission: Option<(&str, &str)>,
    request_identity: Option<&str>,
    pending_direct: Option<&PendingDirectTurnStart>,
    apply_connection_updates: F,
) -> Result<TurnStartAdmission, JSONRPCErrorError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), JSONRPCErrorError>>,
{
    match thread_state_manager
        .claim_turn_start(task_fingerprint, thread_id, turn_id, client_submission, request_identity, pending_direct)
        .await
    {
        crate::thread_state::TurnStartClaim::Claimed => {}
        crate::thread_state::TurnStartClaim::Cancelled => return Err(direct_turn_start_cancelled_error()),
        crate::thread_state::TurnStartClaim::Replay(original) => return Ok(TurnStartAdmission::Replay(original)),
        crate::thread_state::TurnStartClaim::SubmissionConflict => {
            return Err(invalid_request("clientUserMessageId was already used with different turn/start contents"));
        }
        crate::thread_state::TurnStartClaim::IdenticalTask(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, existing_thread_id = %existing.thread_id,
                existing_turn_id = %existing.turn_id, "turn/start rejected: identical task in flight");
            return Err(identical_task_in_flight_error(&existing));
        }
        crate::thread_state::TurnStartClaim::ActiveTurn(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, active_turn_id = %existing.turn_id,
                "turn/start rejected: thread has a turn start in flight");
            return Err(active_turn_in_progress_error(Some(&existing.turn_id)));
        }
        crate::thread_state::TurnStartClaim::CapacityExceeded => {
            return Err(in_flight_task_capacity_error());
        }
    }

    // Until submission begins, a panic or dropped future owns no core turn.
    // Release only that preparation claim, on the existing shutdown tracker.
    let mut preparation = TurnStartPreparationGuard {
        manager: thread_state_manager.clone(), background_tasks: background_tasks.clone(),
        thread_id, turn_id: turn_id.to_owned(), armed: true,
    };
    if let Err(error) = apply_connection_updates().await {
        preparation.disarm();
        thread_state_manager
            .release_turn_start(thread_id, turn_id)
            .await;
        return Err(error);
    }

    Ok(TurnStartAdmission::Claimed(preparation))
}

fn direct_turn_start_cancelled_error() -> JSONRPCErrorError {
    let mut error = invalid_request("turn start was cancelled before dispatch");
    error.data = Some(serde_json::json!({"reason": "turnStartCancelled"}));
    error
}

pub(super) enum QueuedTurnStartError {
    Refused(JSONRPCErrorError),
    OutcomeUnknown(JSONRPCErrorError),
}

impl QueuedTurnStartError {
    fn into_rpc_error(self) -> JSONRPCErrorError {
        match self {
            Self::Refused(error) | Self::OutcomeUnknown(error) => error,
        }
    }
}

// Fallible preparation steps before calling core can only refuse this start.
impl From<JSONRPCErrorError> for QueuedTurnStartError {
    fn from(error: JSONRPCErrorError) -> Self {
        Self::Refused(error)
    }
}

async fn release_turn_start_after_submission_error(
    thread_state_manager: &ThreadStateManager,
    thread_id: ThreadId,
    turn_id: &str,
    err: CodexErr,
) -> JSONRPCErrorError {
    thread_state_manager
        .release_turn_start(thread_id, turn_id)
        .await;
    match err {
        CodexErr::InvalidRequest(message) => invalid_request(message),
        err => internal_error(format!("failed to start turn: {err}")),
    }
}

fn validate_user_input_image_urls(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    if let Some(error) = input.iter().find_map(|item| match item {
        V2UserInput::Image { url, .. } => image_url_error(url),
        _ => None,
    }) {
        return Err(invalid_request(error));
    }
    Ok(())
}

fn validate_response_item_image_urls(items: &[ResponseItem]) -> Result<(), JSONRPCErrorError> {
    if let Some(error) = items.iter().find_map(|item| match item {
        ResponseItem::Message { content, .. } => content.iter().find_map(|item| match item {
            ContentItem::InputImage { image_url, .. } => image_url_error(image_url),
            _ => None,
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().and_then(|content| {
                content.iter().find_map(|item| match item {
                    FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                        image_url_error(image_url)
                    }
                    _ => None,
                })
            })
        }
        ResponseItem::Reasoning { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::ContextCompaction { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::Other => None,
    }) {
        return Err(invalid_request(error));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct TurnRequestProcessor {
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config: Arc<Config>,
    config_manager: ConfigManager,
    thread_state_manager: ThreadStateManager,
    bug_worker_shutdown: CancellationToken,
    bug_dispatch: Arc<BugDispatch>,
    background_tasks: TaskTracker,
}

fn steer_input_error(err: SteerInputError) -> (JSONRPCErrorError, Option<AnalyticsJsonRpcError>) {
    let (message, data, error_type) = match err {
        SteerInputError::ReceiptUnavailable { message } => return (internal_error(message), None),
        SteerInputError::IdempotencyConflict => return (
            invalid_request("clientUserMessageId was already used with different steering contents"), None,
        ),
        SteerInputError::AdditionalContextUnavailable { message } => {
            return (internal_error(message), None);
        }
        SteerInputError::NoActiveTurn(_) => (
            "no active turn to steer".to_string(),
            Some(serde_json::json!({"reason": "noActiveTurn"})),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::NoActiveTurn,
            )),
        ),
        SteerInputError::ExpectedTurnMismatch { expected, actual } => (
            format!("expected active turn id `{expected}` but found `{actual}`"),
            Some(serde_json::json!({
                "reason": "expectedTurnMismatch",
                "expectedTurnId": expected,
                "actualTurnId": actual,
            })),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::ExpectedTurnMismatch,
            )),
        ),
        SteerInputError::ActiveTurnNotSteerable { turn_kind } => {
            let (message, turn_steer_error) = match turn_kind {
                codex_protocol::protocol::NonSteerableTurnKind::Review => (
                    "cannot steer a review turn".to_string(),
                    TurnSteerRequestError::NonSteerableReview,
                ),
                codex_protocol::protocol::NonSteerableTurnKind::Compact => (
                    "cannot steer a compact turn".to_string(),
                    TurnSteerRequestError::NonSteerableCompact,
                ),
            };
            let error = TurnError {
                message: message.clone(),
                codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                    turn_kind: turn_kind.into(),
                }),
                additional_details: None,
            };
            let data = match serde_json::to_value(error) {
                Ok(data) => Some(data),
                Err(error) => {
                    tracing::error!(
                        ?error,
                        "failed to serialize active-turn-not-steerable turn error"
                    );
                    None
                }
            };
            (
                message,
                data,
                Some(AnalyticsJsonRpcError::TurnSteer(turn_steer_error)),
            )
        }
        SteerInputError::EmptyInput => (
            "input must not be empty".to_string(),
            Some(serde_json::json!({"reason": "emptyInput"})),
            Some(AnalyticsJsonRpcError::Input(InputError::Empty)),
        ),
        SteerInputError::PendingInputLimitExceeded {
            max_items,
            max_bytes,
        } => (
            format!(
                "pending input limit exceeded (maximum {max_items} items or {max_bytes} bytes)"
            ),
            Some(serde_json::json!({
                "reason": "pendingInputLimitExceeded",
                "maxItems": max_items,
                "maxBytes": max_bytes,
            })),
            None,
        ),
    };
    let mut error = invalid_request(message);
    error.data = data;
    (error, error_type)
}

fn map_additional_context(
    additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
) -> Result<IndexMap<String, CoreAdditionalContextEntry>, JSONRPCErrorError> {
    let additional_context = additional_context.unwrap_or_default();
    if additional_context.len() > MAX_ADDITIONAL_CONTEXT_ENTRIES {
        return Err(invalid_request(format!(
            "additionalContext may contain at most {MAX_ADDITIONAL_CONTEXT_ENTRIES} entries (received {})",
            additional_context.len()
        )));
    }

    let longest_source_bytes = additional_context
        .keys()
        .map(String::len)
        .max()
        .unwrap_or_default();
    if longest_source_bytes > MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES {
        return Err(invalid_request(format!(
            "additionalContext source identifiers may contain at most {MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES} bytes (longest was {longest_source_bytes} bytes)"
        )));
    }

    let raw_bytes = additional_context
        .iter()
        .fold(0usize, |total, (source, entry)| {
            total
                .saturating_add(source.len())
                .saturating_add(entry.value.len())
        });
    if raw_bytes > MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES {
        let mut error = invalid_request(format!(
            "additionalContext may contain at most {MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES} raw bytes (received {raw_bytes} bytes)"
        ));
        error.data = Some(serde_json::json!({
            "reason": "additionalContextTooLarge",
            "maxBytes": MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES,
            "actualBytes": raw_bytes,
        }));
        return Err(error);
    }

    let estimated_rendered_bytes = additional_context
        .iter()
        .map(|(source, entry)| estimated_additional_context_rendered_bytes(source, entry))
        .fold(0usize, usize::saturating_add);
    if estimated_rendered_bytes > MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES {
        return Err(invalid_request(format!(
            "additionalContext may render to at most {MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES} bytes (estimated {estimated_rendered_bytes} bytes)"
        )));
    }

    Ok(additional_context
        .into_iter()
        .map(|(key, entry)| {
            (
                key,
                CoreAdditionalContextEntry {
                    value: entry.value,
                    kind: match entry.kind {
                        AdditionalContextKind::Untrusted => CoreAdditionalContextKind::Untrusted,
                        AdditionalContextKind::Application => {
                            CoreAdditionalContextKind::Application
                        }
                    },
                },
            )
        })
        .collect())
}

fn estimated_additional_context_rendered_bytes(
    source: &str,
    entry: &AdditionalContextEntry,
) -> usize {
    let source_bytes = source.chars().fold(0usize, |total, ch| {
        let escaped = match ch {
            '&' => "&amp;".len(),
            '<' => "&lt;".len(),
            '>' => "&gt;".len(),
            '"' => "&quot;".len(),
            '\'' => "&#39;".len(),
            _ => ch.len_utf8(),
        };
        total.saturating_add(escaped)
    });
    let mut value_bytes = 0usize;
    for ch in entry.value.chars() {
        let escaped = match ch {
            '&' => "&amp;".len(),
            '<' => "&lt;".len(),
            '>' => "&gt;".len(),
            _ => ch.len_utf8(),
        };
        value_bytes += escaped;
        if value_bytes >= MAX_ADDITIONAL_CONTEXT_VALUE_RENDERED_BYTES {
            break;
        }
    }

    source_bytes
        .saturating_add(value_bytes.min(MAX_ADDITIONAL_CONTEXT_VALUE_RENDERED_BYTES))
        .saturating_add(ESTIMATED_ADDITIONAL_CONTEXT_WRAPPER_BYTES)
}

struct ThreadSettingsBuildParams {
    method: &'static str,
    environments: Option<TurnEnvironmentSelections>,
    runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    approval_policy: Option<codex_app_server_protocol_types::AskForApproval>,
    sandbox_policy: Option<codex_app_server_protocol_types::SandboxPolicy>,
    permission_profile: Option<PermissionProfile>,
    permissions: Option<String>,
    model: Option<String>,
    service_tier: Option<Option<String>>,
    effort: Option<ReasoningEffort>,
    summary: Option<ReasoningSummary>,
    collaboration_mode: Option<CollaborationMode>,
    personality: Option<Personality>,
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_start_cancellation(
        &self,
        thread_id: &str,
    ) -> Result<CancellationToken, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        self.thread_manager.get_thread(thread_id).await
            .map_err(|err| invalid_request(format!("thread not loaded: {err}")))?;
        Ok(self.thread_state_manager.turn_start_cancellation(thread_id).await)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_state_manager: ThreadStateManager,
        bug_worker_shutdown: CancellationToken,
        background_tasks: TaskTracker,
    ) -> Self {
        Self {
            thread_manager,
            outgoing,
            analytics_events_client,
            config,
            config_manager,
            thread_state_manager,
            bug_worker_shutdown,
            bug_dispatch: Arc::new(BugDispatch {
                store: tokio::sync::OnceCell::new(),
                started: std::sync::Once::new(),
                wake: tokio::sync::watch::channel(()).0,
                owner: uuid::Uuid::new_v4().to_string(),
                accepted_routes: tokio::sync::Mutex::default(),
            }),
            background_tasks,
        }
    }

    pub(crate) async fn turn_start(
        &self,
        request_id: ConnectionRequestId,
        mut params: TurnStartParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        cancellation: Option<CancellationToken>,
        direct_start: DirectTurnStartRegistration,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        // The original queue/handler retains the registration. Only a winning
        // exact cancellation can wake this branch; it cannot win after claim.
        let result = tokio::select! {
            biased;
            _ = direct_start.pending.cancelled() => Err(direct_turn_start_cancelled_error()),
            result = async {
                if params.output_schema.as_ref().is_some_and(|schema| !schema.is_object()) {
                    return Err(invalid_request("outputSchema must be a JSON Schema object"));
                }
                validate_user_input_image_urls(&params.input)?;
                let additional_context = map_additional_context(params.additional_context.take())?;
                self.turn_start_inner(
                    request_id,
                    params,
                    additional_context,
                    (app_server_client_name, app_server_client_version),
                    supports_openai_form_elicitation,
                    /*reserved_turn_id*/ None,
                    cancellation,
                    Some(Arc::clone(&direct_start.pending)),
                )
                .await
                .map(|response| Some(response.into()))
                .map_err(QueuedTurnStartError::into_rpc_error)
            } => result,
        };
        if !direct_start.pending.finish_without_cancellation() {
            return Err(direct_turn_start_cancelled_error());
        }
        result
    }

    pub(super) fn validate_queue_input(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
        if input.is_empty() {
            return Err(invalid_params("queued input must not be empty"));
        }
        validate_user_input_image_urls(input)?;
        Self::validate_v2_input_limit(input)
    }

    pub(super) async fn start_queued_turn(
        &self,
        request_id: ConnectionRequestId,
        mut params: TurnStartParams,
        client_name: Option<String>,
        client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        turn_id: String,
        cancellation: Option<CancellationToken>,
    ) -> Result<TurnStartResponse, QueuedTurnStartError> {
        Self::validate_queue_input(&params.input)?;
        let additional_context = map_additional_context(params.additional_context.take())?;
        self.turn_start_inner(
            request_id,
            params,
            additional_context,
            (client_name, client_version),
            supports_openai_form_elicitation,
            Some(turn_id),
            cancellation,
            /*pending_direct*/ None,
        )
        .await
    }

    pub(crate) async fn turn_steer(
        &self,
        request_id: &ConnectionRequestId,
        mut params: TurnSteerParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        validate_user_input_image_urls(&params.input).inspect_err(|_| {
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        let additional_context = map_additional_context(params.additional_context.take())
            .inspect_err(|_| {
                self.track_error_response(request_id, /*error_type*/ None);
            })?;
        self.turn_steer_inner(request_id, params, additional_context)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn bug_create(
        &self,
        params: BugCreateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.raw_text.trim().is_empty() {
            return Err(invalid_request("bug report text must not be empty"));
        }
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        let (snapshot, config, auth_manager) = thread.config_snapshot_with_runtime_config().await;
        let selected_environment = snapshot.environment_selections().first();
        let local_cwd = match selected_environment {
            Some(selection) => self.thread_manager.environment_manager()
                .get_environment(&selection.environment_id)
                .filter(|environment| !environment.is_remote())
                .and_then(|_| selection.cwd.to_abs_path().ok()),
            None => Some(snapshot.cwd().clone()),
        };
        let cwd = local_cwd.as_ref()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .or_else(|| selected_environment.map(|selection| selection.cwd.to_string()))
            .unwrap_or_else(|| snapshot.cwd().to_string_lossy().into_owned());
        let git_enrichment_cwd = local_cwd
            .as_ref()
            .map(|cwd| PathUri::from_abs_path(cwd).to_string());
        // Capture identity, not the current credentials. A later login/logout
        // cannot authorize an already accepted report, but token refresh for
        // that same managed identity remains the provider owner's decision.
        let managed_auth_epoch = if provider_uses_first_party_auth_path(&config.model_provider) {
            Some(auth_manager.policy_auth_snapshot()
                .map_err(|_| internal_error("could not snapshot classifier authentication"))?.0)
        } else {
            None
        };
        let route = BugClassifierRoute {
            config,
            auth_manager,
            managed_auth_epoch,
            requested_model: snapshot.model,
            session_source: snapshot.session_source,
            originator: snapshot.originator,
        };
        drop(thread);

        let store = self
            .bug_dispatch
            .store
            .get_or_try_init(|| BugStore::open(self.config.sqlite_home.as_path()))
            .await
            .map_err(|_| internal_error("failed to persist bug report"))?;
        // Register the route before the raw row can become visible. A caller
        // dropping the SQLite await cannot leave a committed row bound to a
        // different route. Only independently generated opaque IDs reach disk.
        let mut routes = self.bug_dispatch.accepted_routes.lock().await;
        let route_id = routes.record(thread_id, route);
        let created = store
            .create_for_classifier(StateBugCreateParams {
                raw_text: &params.raw_text,
                thread_id: &params.thread_id,
                cwd: Some(&cwd),
                git_enrichment_cwd: git_enrichment_cwd.as_deref(),
                repository_root: None,
                git_commit: None,
            }, &self.bug_dispatch.owner, &route_id)
            .await
            .map_err(|_| internal_error("failed to persist bug report"))?;
        drop(routes);
        self.wake_bug_workers(store);

        let response = BugCreateResponse {
            id: created.id,
            display_id: created.display_id,
            status: BugCreateStatus::Pending,
            durable_save_result: true,
        };
        Ok(Some(response.into()))
    }

    pub(crate) fn resume_durable_bug_dispatch(&self) {
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            let home = processor.config.sqlite_home.as_path();
            let restore = async {
                if !tokio::fs::try_exists(home.join(codex_state::BUGS_DB_FILENAME)).await? {
                    return Ok::<_, anyhow::Error>(None);
                }
                processor.bug_dispatch.store.get_or_try_init(|| BugStore::open(home))
                    .await.map(Some)
            };
            tokio::select! {
                biased;
                () = processor.bug_worker_shutdown.cancelled() => {}
                result = restore => match result {
                    Ok(Some(store)) => processor.wake_bug_workers(store),
                    Ok(None) => {},
                    Err(error) => tracing::warn!(%error, "could not resume durable bug dispatch"),
                }
            }
        });
    }

    fn wake_bug_workers(&self, store: &BugStore) {
        if self.bug_worker_shutdown.is_cancelled() {
            return;
        }
        self.bug_dispatch.started.call_once(|| {
            for _ in 0..MAX_CONCURRENT_BUG_CLASSIFIERS {
                let processor = self.clone();
                let wake = self.bug_dispatch.wake.subscribe();
                let store = store.clone();
                self.background_tasks.spawn(async move {
                    processor.run_bug_classifier(store, wake).await;
                });
            }

            // Git discovery is optional and never competes for classifier slots.
            let wake = self.bug_dispatch.wake.subscribe();
            let store = store.clone();
            let shutdown = self.bug_worker_shutdown.clone();
            self.background_tasks.spawn(async move {
                run_bug_git_enrichment(store, shutdown, wake).await;
            });
        });
        // Wake idle workers without buffering IDs or thread handles. A
        // change racing an empty queue read is still observed.
        self.bug_dispatch.wake.send_replace(());
    }

    async fn run_bug_classifier(
        &self,
        store: BugStore,
        mut wake: tokio::sync::watch::Receiver<()>,
    ) {
        let shutdown = &self.bug_worker_shutdown;
        let owner = &self.bug_dispatch.owner;
        let mut cursor = 0;
        while !shutdown.is_cancelled() {
            let (id, route_id) = match store.next_unattempted_for(owner, cursor).await {
                Ok(Some(candidate)) => candidate,
                Ok(None) => {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        update = wake.changed() => {
                            if update.is_err() {
                                return;
                            }
                        }
                    }
                    cursor = 0;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read durable bug classifier queue");
                    wait_for_bug_store_retry(shutdown).await;
                    continue;
                }
            };
            let claim = match store.claim_unattempted_for(owner, id).await {
                Ok(claim) => claim,
                Err(error) => {
                    tracing::warn!(bug_id = id, %error, "could not claim durable bug report");
                    wait_for_bug_store_retry(shutdown).await;
                    continue;
                }
            };
            cursor = id;
            let Some(claim) = claim else { continue };
            self.classify_on_accepted_route(&store, claim, &route_id).await;

            if shutdown.is_cancelled() {
                return;
            }
            match store.claim_next_older_for(owner, id).await {
                Ok(Some((claim, route_id))) => {
                    self.classify_on_accepted_route(&store, claim, &route_id).await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(bug_id = id, %error, "could not claim older bug report");
                }
            }
        }
    }

    async fn classify_on_accepted_route(&self, store: &BugStore, claim: BugClaim, route_id: &str) {
        let route = self.bug_dispatch.accepted_routes.lock().await.get(route_id);
        classify_bug_claim(store, &self.bug_worker_shutdown, claim, async {
            let route = route.ok_or(BugClassificationFailure::ProviderContextUnavailable)?;
            if let Some(epoch) = route.managed_auth_epoch {
                route.auth_manager.check_auth_load()
                    .and_then(|()| route.auth_manager.with_policy_auth_epoch(epoch, || ()))
                    .map_err(|_| BugClassificationFailure::ProviderContextUnavailable)?;
            }
            let context = self.bug_classifier_context(&route).await;
            Ok(context)
        }).await;

        // Keep the exact route for the existing bounded older-retry policy.
        // Serialize retirement with accepted-route reuse and the raw insert.
        let mut routes = self.bug_dispatch.accepted_routes.lock().await;
        match store.has_pending_classifier_route(&self.bug_dispatch.owner, route_id).await {
            Ok(false) => routes.remove(route_id),
            Ok(true) => {}
            Err(error) => tracing::warn!(%error, "could not retire classifier route"),
        }
    }

    async fn bug_classifier_context(&self, route: &BugClassifierRoute) -> BugClassifierContext {
        let config = Arc::clone(&route.config);
        let provider = config.model_provider.clone();
        let provider_id = config.model_provider_id.clone();
        let manager = if provider_id == self.config.model_provider_id
            && provider == self.config.model_provider
            && Arc::ptr_eq(&route.auth_manager, &self.thread_manager.auth_manager())
            && config.model_catalog == self.config.model_catalog
            && config.codex_home == self.config.codex_home
        {
            self.thread_manager.get_models_manager()
        } else {
            codex_core::build_models_manager(&config, Arc::clone(&route.auth_manager))
        };
        let model_info = manager
            .get_model_info(route.requested_model.as_str(), &config.to_models_manager_config())
            .await;
        BugClassifierContext {
            auth_manager: Arc::clone(&route.auth_manager),
            managed_auth_epoch: route.managed_auth_epoch,
            config,
            provider,
            provider_id,
            requested_model: route.requested_model.clone(),
            model_info,
            session_source: route.session_source.clone(),
            originator: route.originator.clone(),
            shutdown: self.bug_worker_shutdown.clone(),
        }
    }

    fn track_error_response(
        &self,
        request_id: &ConnectionRequestId,
        error_type: Option<AnalyticsJsonRpcError>,
    ) {
        self.analytics_events_client.track_error_response(
            request_id.connection_id.0,
            request_id.request_id.clone(),
            error_type,
        );
    }

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        // Resolve the core conversation handle from a v2 thread id string.
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
    }

    async fn ensure_direct_input_allowed(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
    ) -> Result<(), JSONRPCErrorError> {
        if !thread
            .config_snapshot()
            .await
            .session_source
            .accepts_direct_user_input(thread.multi_agent_version())
        {
            let error = invalid_request(DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR);
            self.track_error_response(request_id, /*error_type*/ None);
            return Err(error);
        }

        Ok(())
    }

    fn normalize_collaboration_mode(
        &self,
        mut collaboration_mode: CollaborationMode,
    ) -> CollaborationMode {
        if collaboration_mode.settings.developer_instructions.is_none()
            && let Some(instructions) = builtin_collaboration_mode_presets()
                .into_iter()
                .find(|preset| preset.mode == Some(collaboration_mode.mode))
                .and_then(|preset| preset.developer_instructions.flatten())
                .filter(|instructions| !instructions.is_empty())
        {
            collaboration_mode.settings.developer_instructions = Some(instructions);
        }

        collaboration_mode
    }

    async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<codex_protocol::protocol::W3cTraceContext> {
        self.outgoing.request_trace_context(request_id).await
    }

    async fn submit_core_op(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
        op: Op,
    ) -> CodexResult<String> {
        thread
            .submit_with_trace(op, self.request_trace_context(request_id).await)
            .await
    }

    fn input_too_large_error(actual_chars: usize) -> JSONRPCErrorError {
        let mut error = invalid_params(format!(
            "Input exceeds the maximum length of {MAX_USER_INPUT_TEXT_CHARS} characters."
        ));
        error.data = Some(serde_json::json!({
            "input_error_code": INPUT_TOO_LARGE_ERROR_CODE,
            "max_chars": MAX_USER_INPUT_TEXT_CHARS,
            "actual_chars": actual_chars,
        }));
        error
    }

    fn validate_v2_input_limit(items: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
        let actual_chars: usize = items.iter().map(V2UserInput::text_char_count).sum();
        if actual_chars > MAX_USER_INPUT_TEXT_CHARS {
            return Err(Self::input_too_large_error(actual_chars));
        }
        Ok(())
    }

    async fn turn_task_fingerprint(
        params: &TurnStartParams,
        thread: &CodexThread,
        additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
    ) -> Option<(String, String)> {
        let snapshot = thread.config_snapshot().await;
        let workspace_identity =
            task_workspace_identity(params, snapshot.cwd(), &snapshot.workspace_roots);
        let settings_identity = serde_json::json!({
            "additionalContext": additional_context.iter().map(|(source, entry)| {
                (source, &entry.value, format!("{:?}", entry.kind))
            }).collect::<Vec<_>>(),
            "developerInstructions": snapshot.developer_instructions,
            "model": snapshot.model,
            "modelProviderId": snapshot.model_provider_id,
            "serviceTier": snapshot.service_tier,
            "approvalPolicy": format!("{:?}", snapshot.approval_policy),
            "permissionProfile": format!("{:?}", snapshot.permission_profile),
            "activePermissionProfile": format!("{:?}", snapshot.active_permission_profile),
            "windowsSandboxLevel": format!("{:?}", snapshot.windows_sandbox_level),
            "environments": format!("{:?}", snapshot.environments),
            "ephemeral": snapshot.ephemeral,
            "reasoningEffort": format!("{:?}", snapshot.reasoning_effort),
            "reasoningSummary": format!("{:?}", snapshot.reasoning_summary),
            "personality": format!("{:?}", snapshot.personality),
            "collaborationMode": format!("{:?}", snapshot.collaboration_mode),
            "historyMode": format!("{:?}", snapshot.history_mode),
        })
        .to_string();
        let (task, request) =
            normalized_task_fingerprint(params, &workspace_identity, &settings_identity)?;
        Some((task, turn_request_identity(&request, additional_context)?))
    }

    pub(super) async fn replay_turn_start(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.replay_turn_start_with_alias(request_id, thread_id, thread, turn_id, None)
            .await
    }

    async fn replay_turn_start_with_alias(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
        client_submission: Option<(&str, &str)>,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.thread_state_manager
            .wait_turn_start_answered(thread_id, &turn_id, TURN_START_RESEND_WAIT_TIMEOUT)
            .await;
        let turn = self.reconcile_turn_start(thread_id, thread, &turn_id).await?;
        if let Some((client_id, fingerprint)) = client_submission {
            thread.bind_start_input_replay_alias(client_id, fingerprint, &turn_id).await
                .map_err(|error| match error {
                    CodexErr::InvalidRequest(message) => invalid_request(message),
                    error => internal_error(format!("failed to bind turn/start replay alias: {error}")),
                })?;
        }
        self.outgoing.record_turn_start_scope(request_id, thread_id, &turn_id).await;
        Ok(TurnStartResponse { turn })
    }

    async fn reconcile_turn_start(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: &str,
    ) -> Result<Turn, JSONRPCErrorError> {
        let terminal = thread.turn_terminal_event(turn_id).await
            .map_err(|error| internal_error(format!("failed to reconcile original turn: {error}")))?;
        let active = {
            let state = self.thread_state_manager.thread_state(thread_id).await;
            state.lock().await.indexed_turn_snapshot(turn_id)
        };
        let mut turn = Turn { id: turn_id.to_owned(), items: vec![], items_view: TurnItemsView::NotLoaded,
            error: None, status: TurnStatus::InProgress, started_at: None, completed_at: None,
            duration_ms: None, timing: None, surfaced_result: None };
        if terminal.is_none() && let Some(snapshot) = active.as_ref()
            && snapshot.status != TurnStatus::InProgress
        {
            return Ok(snapshot.clone());
        }
        match terminal {
            Some(codex_protocol::protocol::EventMsg::TurnComplete(event)) => {
                turn.status = if event.error.is_some() { TurnStatus::Failed } else { TurnStatus::Completed };
                turn.error = event.error.map(|error| TurnError { message: error.message,
                    codex_error_info: error.codex_error_info.map(Into::into), additional_details: None });
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
                turn.surfaced_result = event.surfaced_result;
            }
            Some(codex_protocol::protocol::EventMsg::TurnAborted(event)) => {
                turn.status = codex_app_server_protocol_projection::turn_abort_status(&event.reason);
                if turn.status == TurnStatus::Failed {
                    turn.error = active.as_ref().and_then(|snapshot| snapshot.error.clone());
                    if turn.error.is_none() && thread.rollout_path().is_some() {
                        // A cold retry may not have a listener projection. The
                        // terminal event itself does not carry the earlier Error.
                        match thread.load_history(/*include_archived*/ false).await {
                            Ok(history) => {
                                turn.error = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
                                    &history.items, TurnItemsView::NotLoaded,
                                ).into_iter().find(|snapshot| snapshot.id == turn_id)
                                    .and_then(|snapshot| snapshot.error);
                            }
                            Err(error) => tracing::debug!(%error, %turn_id, "could not recover aborted turn error detail"),
                        }
                    }
                }
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
            }
            _ if active.is_some() || thread.active_turn_id().await.as_deref() == Some(turn_id) => {}
            _ => {
                let mut error = invalid_request("the original submission outcome is uncertain; it was not executed again");
                error.data = Some(serde_json::json!({"reason": "submissionOutcomeUnknown", "turnId": turn_id}));
                return Err(error);
            }
        }
        Ok(turn)
    }

    #[allow(clippy::too_many_arguments)]
    async fn turn_start_inner(
        &self,
        request_id: ConnectionRequestId,
        params: TurnStartParams,
        additional_context: IndexMap<String, CoreAdditionalContextEntry>,
        app_server_client_info: (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        reserved_turn_id: Option<String>,
        cancellation: Option<CancellationToken>,
        pending_direct: Option<Arc<PendingDirectTurnStart>>,
    ) -> Result<TurnStartResponse, QueuedTurnStartError> {
        let cancellation = match cancellation {
            Some(token) => token,
            None => self.turn_start_cancellation(&params.thread_id).await?,
        };
        if cancellation.is_cancelled() {
            return Err(invalid_request("turn start was cancelled by startup interrupt").into());
        }
        let (app_server_client_name, app_server_client_version) = app_server_client_info;
        let received_at = std::time::Instant::now();
        let (thread_id, thread) = self.load_thread(&params.thread_id).await.inspect_err(|_| {
            self.track_error_response(&request_id, /*error_type*/ None);
        })?;
        self.ensure_direct_input_allowed(&request_id, thread.as_ref())
            .await?;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                &request_id,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error.into());
        }
        let submission_fingerprint = if params.client_user_message_id.is_some() {
            let mut value = serde_json::to_value((&params, &additional_context))
                .map_err(|error| internal_error(format!("failed to fingerprint input: {error}")))?;
            canonicalize_task_fingerprint_json(&mut value);
            let mut writer = Sha256Writer(Sha256::new());
            serde_json::to_writer(&mut writer, &value).map_err(|error| internal_error(error.to_string()))?;
            Some(hex::encode(writer.0.finalize()))
        } else { None };
        if let (Some(client_id), Some(fingerprint)) = (&params.client_user_message_id, &submission_fingerprint)
            && let Some(original) = thread.find_start_input_receipt(client_id, fingerprint).await
                .map_err(|error| match error { CodexErr::InvalidRequest(message) => invalid_request(message), error => internal_error(error.to_string()) })?
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            return self.replay_turn_start(&request_id, thread_id, thread.as_ref(), original)
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        if let (Some(client_id), Some(fingerprint)) = (&params.client_user_message_id, &submission_fingerprint)
            && let Some(original) = self.thread_state_manager.pending_client_submission(thread_id, client_id, fingerprint).await
                .map_err(|()| invalid_request("clientUserMessageId was already used with different turn/start contents"))?
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            return self.replay_turn_start(&request_id, thread_id, thread.as_ref(), original)
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        let queued = reserved_turn_id.is_some();
        // A client that stopped waiting for a slow start sends the same request
        // again under a new clientUserMessageId. Attach it to the turn it
        // repeats: rejecting it reports a failure for input that is running.
        if !queued
            && let Some((identity, original)) =
                self.thread_state_manager.resendable_turn_start(thread_id).await
            && sha256_json(&canonical_turn_request(&params))
                .and_then(|request| turn_request_identity(&request, &additional_context))
                .as_deref()
                == Some(identity.as_str())
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            tracing::info!(target: "codex_task_observation", %thread_id, turn_id = %original,
                has_client_user_message_id = params.client_user_message_id.is_some(),
                "turn/start repeats the in-flight start; attached to its turn");
            return self.replay_turn_start_with_alias(
                &request_id,
                thread_id,
                thread.as_ref(),
                original,
                params.client_user_message_id.as_deref().zip(submission_fingerprint.as_deref()),
            )
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        // A finalizing turn is no longer steerable, but still fences its writes.
        // Wait for that owner rather than bouncing the client between a rejected
        // steer and a rejected start using the listener's lagging projection.
        let finalized_turn_id = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(invalid_request("turn start was cancelled by startup interrupt").into());
            }
            result = thread.wait_for_turn_finalization(TURN_START_FINALIZATION_WAIT_TIMEOUT) => result,
        }
        .map_err(|pending| {
            self.track_error_response(&request_id, /*error_type*/ None);
            let mut error = internal_error(format!(
                "timed out waiting for turn {}; terminal persistence is not confirmed. No new turn was started; retry after the turn settles",
                pending.turn_id,
            ));
            error.data = Some(serde_json::json!({
                "reason": "turnFinalizationPending",
                "turnId": pending.turn_id,
            }));
            error
        })?;
        let active_turn_id = thread.active_turn_id().await;
        validate_turn_start_target(active_turn_id.as_deref()).inspect_err(|_| {
            tracing::info!(target: "codex_task_observation", %thread_id, ?active_turn_id, queued,
                has_client_user_message_id = params.client_user_message_id.is_some(),
                "turn/start rejected: thread has an active turn");
            self.track_error_response(&request_id, /*error_type*/ None);
        })?;
        // Core can release interaction before the listener consumes its terminal
        // event. Retire only a claim proven terminal, never a pending preparation.
        if let Some(previous) = self
            .thread_state_manager
            .pending_turn_start_id(thread_id)
            .await
            && (finalized_turn_id.as_deref() == Some(previous.as_str())
                || thread
                    .turn_terminal_event(&previous)
                    .await
                    .map_err(|error| {
                        internal_error(format!("failed to reconcile previous turn: {error}"))
                    })?
                    .is_some())
        {
            self.thread_state_manager
                .release_turn_start(thread_id, &previous)
                .await;
        }
        let turn_id = reserved_turn_id.unwrap_or_else(|| thread.reserve_turn_id());
        // Direct intake accepts responsibility before configuration/preparation
        // or execution admission can wait. Rejections remain censored attempts.
        // Queued work already has a durable, idempotent acceptance identity.
        if !queued {
            observe_task_boundary(
                thread_id,
                &turn_id,
                Some(&turn_id),
                "direct_accepted",
                task_wall_time_ms(),
                Some(
                    received_at
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX),
                ),
            );
        }
        let (task_fingerprint, request_identity) =
            match Self::turn_task_fingerprint(&params, thread.as_ref(), &additional_context).await {
                Some((task, request)) => (Some(task), (!queued).then_some(request)),
                None => (None, None),
            };
        let environment_selections =
            resolve_turn_environment_selections(self.thread_manager.as_ref(), params.environments)?;

        // Map v2 input items to core input items.
        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let client_user_message_id = params.client_user_message_id;
        let cwd = resolve_request_cwd(params.cwd)?;
        let environments = self
            .build_environment_override(thread.as_ref(), cwd, environment_selections)
            .await;
        let thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                ThreadSettingsBuildParams {
                    method: "turn/start",
                    environments,
                    runtime_workspace_roots: params.runtime_workspace_roots,
                    approval_policy: params.approval_policy,
                    sandbox_policy: params.sandbox_policy,
                    permission_profile: params.permission_profile,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    collaboration_mode: params.collaboration_mode,
                    personality: params.personality,
                },
            )
            .await?;

        // Start the turn by submitting the user input. Return its submission id as turn_id.
        let turn_op = Op::UserInput {
            items: mapped_items,
            final_output_json_schema: params.output_schema,
            allow_no_prose: params.allow_no_prose.unwrap_or(false),
            responsesapi_client_metadata: params.responsesapi_client_metadata,
            additional_context,
            thread_settings,
        };

        // The RPC handler is cancelled on disconnect. Own admission through core
        // submission together so a dropped caller cannot strand a claimed turn.
        // Reuse the thread lifecycle tracker so shutdown drains this work too.
        let processor = self.clone();
        let submission_thread = Arc::clone(&thread);
        let submission_turn_id = turn_id.clone();
        let requested_turn_id = turn_id.clone();
        let replay_alias = client_user_message_id.clone().zip(submission_fingerprint.clone());
        let submission_request_id = request_id.clone();
        let turn_id = self.background_tasks
            .spawn(
                async move {
                    let thread = submission_thread;
                    let turn_id = submission_turn_id;
                    let request_id = submission_request_id;
                    if cancellation.is_cancelled() {
                        return Err(invalid_request("turn start was cancelled by startup interrupt").into());
                    }
                    // Admission must precede connection capability mutations. Duplicate or overloaded turns
                    // are rejected without changing shared thread or MCP state, and a failed capability update
                    // releases the claim so the request can be retried.
                    let admission = claim_turn_start_before_connection_updates(
                        &processor.thread_state_manager,
                        &processor.background_tasks,
                        task_fingerprint.as_deref(),
                        thread_id,
                        &turn_id,
                        client_user_message_id.as_deref().zip(submission_fingerprint.as_deref()),
                        request_identity.as_deref(),
                        pending_direct.as_deref(),
                        || async {
                            Self::set_app_server_client_info(
                                thread.as_ref(),
                                app_server_client_name,
                                app_server_client_version,
                            )
                            .await?;
                            thread
                                .set_openai_form_elicitation_support(
                                    supports_openai_form_elicitation,
                                )
                                .await
                                .map_err(|err| {
                                    internal_error(format!(
                                        "failed to update OpenAI form elicitation support: {err}"
                                    ))
                                })?;
                            Ok(())
                        },
                    )
                    .await
                    .inspect_err(|_| {
                        processor.track_error_response(&request_id, /*error_type*/ None);
                    })?;
                    let mut preparation = match admission {
                        TurnStartAdmission::Replay(original) => return Ok(original),
                        TurnStartAdmission::Claimed(preparation) => preparation,
                    };
                    if let (Some(client_id), Some(fingerprint)) = (&client_user_message_id, &submission_fingerprint) {
                        let original = match thread.reserve_start_input_receipt(client_id, fingerprint, &turn_id).await {
                            Ok(original) => original,
                            Err(error) => {
                                preparation.disarm();
                                return Err(release_turn_start_after_submission_error(
                                    &processor.thread_state_manager, thread_id, &turn_id, error,
                                ).await.into());
                            }
                        };
                        if original != turn_id {
                            preparation.disarm();
                            processor.thread_state_manager.release_turn_start(thread_id, &turn_id).await;
                            return Ok(original);
                        }
                    }
                    let turn_origin_tracker = {
                        let thread_state =
                            processor.thread_state_manager.thread_state(thread_id).await;
                        thread_state.lock().await.turn_origin_tracker()
                    };
                    let origin_reservation =
                        turn_origin_tracker.reserve(turn_id.clone(), request_id.connection_id);
                    observe_task_boundary(
                        thread_id,
                        &turn_id,
                        Some(&turn_id),
                        "execution_admitted",
                        task_wall_time_ms(),
                        Some(
                            received_at
                                .elapsed()
                                .as_millis()
                                .try_into()
                                .unwrap_or(u64::MAX),
                        ),
                    );
                    let request_trace_context = processor.request_trace_context(&request_id).await;
                    // From this point core may own input even if its acknowledgement
                    // is lost. Never let panic cleanup release an uncertain execution.
                    preparation.disarm();
                    if let Err(err) = thread
                        .submit_user_input_with_reserved_turn_id_and_cancellation(
                            turn_id.clone(),
                            turn_op,
                            request_trace_context,
                            client_user_message_id,
                            cancellation,
                        )
                        .await
                    {
                        let error = release_turn_start_after_submission_error(
                            &processor.thread_state_manager,
                            thread_id,
                            &turn_id,
                            err,
                        )
                        .await;
                        processor.track_error_response(&request_id, /*error_type*/ None);
                        return Err(QueuedTurnStartError::OutcomeUnknown(error));
                    }
                    origin_reservation.commit();
                    observe_task_boundary(
                        thread_id,
                        &turn_id,
                        Some(&turn_id),
                        "core_submission_acknowledged",
                        task_wall_time_ms(),
                        Some(
                            received_at
                                .elapsed()
                                .as_millis()
                                .try_into()
                                .unwrap_or(u64::MAX),
                        ),
                    );
                    processor.thread_state_manager.turn_start_answered(thread_id, &turn_id).await;
                    Ok::<String, QueuedTurnStartError>(turn_id)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| {
                // Preparation-only claims have an owned drop cleanup. Once
                // submission begins, a lost acknowledgement is not proof that
                // core rejected input; preserve its admission fence and identity.
                let mut rpc = internal_error(format!("turn submission task failed; execution outcome may be unknown: {error}"));
                rpc.data = Some(serde_json::json!({
                    "reason": "submissionOutcomeUnknown", "turnId": requested_turn_id,
                }));
                QueuedTurnStartError::OutcomeUnknown(rpc)
            })??;

        if turn_id != requested_turn_id {
            return self.replay_turn_start_with_alias(
                &request_id,
                thread_id,
                thread.as_ref(),
                turn_id,
                replay_alias.as_ref().map(|(client_id, fingerprint)| (client_id.as_str(), fingerprint.as_str())),
            )
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }

        self.outgoing
            .record_turn_start_scope(&request_id, thread_id, &turn_id)
            .await;
        let turn = Turn {
            id: turn_id,
            items: vec![],
            items_view: TurnItemsView::NotLoaded,
            error: None,
            status: TurnStatus::InProgress,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            timing: None,
            surfaced_result: None,
        };

        Ok(TurnStartResponse { turn })
    }

    async fn build_environment_override(
        &self,
        thread: &CodexThread,
        cwd: Option<AbsolutePathBuf>,
        environment_selections: Option<Vec<TurnEnvironmentSelection>>,
    ) -> Option<TurnEnvironmentSelections> {
        match (cwd, environment_selections) {
            (None, None) => None,
            (Some(cwd), None) => {
                // A legacy host cwd updates local paths, not the selected identities.
                let mut environment_selections =
                    thread.config_snapshot().await.environments.environments;
                for selection in &mut environment_selections {
                    if selection.environment_id == LOCAL_ENVIRONMENT_ID {
                        selection.cwd = codex_utils_path_uri::PathUri::from_abs_path(&cwd);
                    }
                }
                Some(TurnEnvironmentSelections::new(cwd, environment_selections))
            }
            (cwd, Some(environment_selections)) => {
                let legacy_fallback_cwd = match cwd {
                    Some(cwd) => cwd,
                    None => environment_fallback_cwd(&environment_selections, async {
                        thread.config_snapshot().await.cwd().clone()
                    }).await,
                };
                Some(TurnEnvironmentSelections::new(
                    legacy_fallback_cwd,
                    environment_selections,
                ))
            }
        }
    }

    async fn build_thread_settings_overrides(
        &self,
        thread: &CodexThread,
        params: ThreadSettingsBuildParams,
    ) -> Result<codex_protocol::protocol::ThreadSettingsOverrides, JSONRPCErrorError> {
        let ThreadSettingsBuildParams {
            method,
            environments,
            runtime_workspace_roots,
            approval_policy,
            sandbox_policy,
            permission_profile: inline_permission_profile,
            permissions,
            model,
            service_tier,
            effort,
            summary,
            collaboration_mode,
            personality,
        } = params;

        if permissions.is_some()
            && (sandbox_policy.is_some() || inline_permission_profile.is_some())
        {
            return Err(invalid_request(
                "`permissions` cannot be combined with `sandboxPolicy` or `permissionProfile`",
            ));
        }

        let collaboration_mode =
            collaboration_mode.map(|mode| self.normalize_collaboration_mode(mode));
        let runtime_workspace_roots_request = runtime_workspace_roots;
        let has_environment_override = environments.is_some();
        // `thread/settings/update` only acknowledges that the update was queued.
        // Clients that send dependent partial updates should wait for
        // `thread/settings/updated` or combine the fields in one request.
        let snapshot = if permissions.is_some() {
            Some(thread.config_snapshot().await)
        } else {
            None
        };

        let has_any_overrides = has_environment_override
            || runtime_workspace_roots_request.is_some()
            || approval_policy.is_some()
            || sandbox_policy.is_some()
            || inline_permission_profile.is_some()
            || permissions.is_some()
            || model.is_some()
            || service_tier.is_some()
            || effort.is_some()
            || summary.is_some()
            || collaboration_mode.is_some()
            || personality.is_some();

        let runtime_workspace_roots =
            runtime_workspace_roots_request.map(resolve_runtime_workspace_roots);
        let approval_policy =
            approval_policy.map(codex_app_server_protocol_types::AskForApproval::to_core);
        let sandbox_policy = if inline_permission_profile.is_some() {
            None
        } else {
            sandbox_policy.map(|policy| policy.to_core())
        };
        let (permission_profile, active_permission_profile, profile_workspace_roots) =
            if let Some(permissions) = permissions {
                let Some(snapshot) = snapshot.as_ref() else {
                    return Err(internal_error(format!(
                        "{method} permission selection missing thread snapshot"
                    )));
                };
                let overrides = ConfigOverrides {
                    cwd: environments
                        .as_ref()
                        .map(|environments| environments.legacy_fallback_cwd.to_path_buf()),
                    workspace_roots: Some(
                        runtime_workspace_roots
                            .clone()
                            .unwrap_or_else(|| snapshot.workspace_roots.clone()),
                    ),
                    default_permissions: Some(permissions),
                    ..Default::default()
                };
                let config = self
                    .config_manager
                    .load_for_cwd(
                        /*request_overrides*/ None,
                        overrides,
                        Some(snapshot.cwd().to_path_buf()),
                    )
                    .await
                    .map_config_load_error()?;
                // Startup config is allowed to fall back when requirements
                // disallow a configured profile. An explicit settings update
                // is different: reject it before accepting the request.
                if let Some(warning) = config.startup_warnings.iter().find(|warning| {
                    warning.contains("Configured value for `permission_profile` is disallowed")
                }) {
                    return Err(invalid_request(format!(
                        "invalid thread settings override: {warning}"
                    )));
                }
                (
                    Some(config.permissions.permission_profile().clone()),
                    config.permissions.active_permission_profile(),
                    Some(config.permissions.profile_workspace_roots().to_vec()),
                )
            } else if let Some(permission_profile) = inline_permission_profile {
                (Some(permission_profile), None, Some(Vec::new()))
            } else {
                (None, None, None)
            };
        let effort = effort.map(Some);

        if has_any_overrides {
            thread
                .preview_thread_settings_overrides(CodexThreadSettingsOverrides {
                    environments: environments.clone(),
                    workspace_roots: runtime_workspace_roots.clone(),
                    approval_policy,
                    sandbox_policy: sandbox_policy.clone(),
                    permission_profile: permission_profile.clone(),
                    active_permission_profile: active_permission_profile.clone(),
                    profile_workspace_roots: profile_workspace_roots.clone(),
                    windows_sandbox_level: None,
                    model: model.clone(),
                    effort: effort.clone(),
                    summary,
                    service_tier: service_tier.clone(),
                    collaboration_mode: collaboration_mode.clone(),
                    personality,
                })
                .await
                .map_err(|err| {
                    invalid_request(format!("invalid thread settings override: {err}"))
                })?;
        }

        Ok(codex_protocol::protocol::ThreadSettingsOverrides {
            environments,
            workspace_roots: runtime_workspace_roots,
            profile_workspace_roots,
            approval_policy,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level: None,
            model,
            effort,
            summary,
            service_tier,
            collaboration_mode,
            personality,
        })
    }

    pub(crate) async fn thread_settings_update(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadSettingsUpdateParams,
    ) -> Result<ThreadSettingsUpdateResponse, JSONRPCErrorError> {
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        let cwd = resolve_request_cwd(params.cwd)?;
        let environments = self
            .build_environment_override(thread.as_ref(), cwd, /*environment_selections*/ None)
            .await;
        let thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                ThreadSettingsBuildParams {
                    method: "thread/settings/update",
                    environments,
                    runtime_workspace_roots: None,
                    approval_policy: params.approval_policy,
                    sandbox_policy: params.sandbox_policy,
                    permission_profile: params.permission_profile,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    collaboration_mode: params.collaboration_mode,
                    personality: params.personality,
                },
            )
            .await?;
        let has_settings =
            thread_settings != codex_protocol::protocol::ThreadSettingsOverrides::default();
        if let Some(update_id) = params.update_id {
            if update_id.trim().is_empty() || update_id.len() > 128 {
                return Err(invalid_request(
                    "updateId must be nonempty and at most 128 bytes",
                ));
            }
            if !has_settings {
                return Err(invalid_request("a correlated update must specify settings"));
            }
            let (_, experimental_subscribers) =
                self.thread_state_manager.connection_ids_for_thread(thread_id).await;
            if !experimental_subscribers.contains(&request_id.connection_id) {
                return Err(invalid_request(
                    "correlated thread settings updates require a thread subscription",
                ));
            }
            let state = self
                .thread_state_manager
                .existing_thread_state(thread_id)
                .await
                .ok_or_else(|| invalid_request("thread settings listener is unavailable"))?;
            let trace = self.request_trace_context(request_id).await;
            let submission_id = thread.reserve_turn_id();
            {
                let mut state = state.lock().await;
                if !state.listener_matches(&thread) {
                    return Err(invalid_request("thread settings listener is unavailable"));
                }
                state
                    .reserve_thread_settings_update(
                        submission_id.clone(),
                        request_id.connection_id,
                        update_id,
                    )
                    .map_err(invalid_request)?;
            }
            // Core can send the application event before the enqueue response.
            let result = thread
                .submit_with_id(Submission {
                    id: submission_id.clone(),
                    op: Op::ThreadSettings { thread_settings },
                    client_user_message_id: None,
                    trace,
                })
                .await;
            if let Err(err) = result {
                state
                    .lock()
                    .await
                    .take_thread_settings_update(&submission_id);
                return Err(internal_error(format!(
                    "failed to update thread settings: {err}"
                )));
            }
        } else if has_settings {
            self.submit_core_op(
                request_id,
                thread.as_ref(),
                Op::ThreadSettings { thread_settings },
            )
            .await
            .map_err(|err| internal_error(format!("failed to update thread settings: {err}")))?;
        }

        Ok(ThreadSettingsUpdateResponse {})
    }

    pub(crate) async fn thread_inject_items(
        &self,
        params: ThreadInjectItemsParams,
    ) -> Result<ThreadInjectItemsResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;

        if !thread
            .config_snapshot()
            .await
            .session_source
            .accepts_direct_user_input(thread.multi_agent_version())
        {
            return Err(invalid_request(DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR));
        }

        let mut items = params
            .items
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                let Some(item_type) = value.get("type").and_then(serde_json::Value::as_str) else {
                    return Err(format!(
                        "items[{index}] must be an object with a string type"
                    ));
                };
                let explicit_other = item_type == "other";
                let item = serde_json::from_value::<ResponseItem>(value)
                    .map_err(|err| format!("items[{index}] is not a valid response item: {err}"))?;
                // ResponseItem's forward-compatible fallback is useful on read,
                // but appending it would silently discard an unknown item's data.
                if matches!(item, ResponseItem::Other) && !explicit_other {
                    return Err(format!(
                        "items[{index}] has an unsupported response item type"
                    ));
                }
                Ok(item)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(invalid_request)?;
        validate_response_item_image_urls(&items)?;

        for item in &mut items {
            if let ResponseItem::Message { role, .. } | ResponseItem::AdditionalTools { role, .. } = item
                && (role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer"))
            {
                return Err(invalid_request(
                    "externally injected items cannot have system or developer authority",
                ));
            }
            // Core allocates ordinary IDs when recording these items. A client
            // must never mint runtime-owned provenance such as msg_sctx_*.
            item.set_id(None);
        }

        thread
            .inject_response_items(items)
            .await
            .map_err(|err| match err {
                CodexErr::InvalidRequest(message) => invalid_request(message),
                err => internal_error(format!("failed to inject response items: {err}")),
            })?;
        Ok(ThreadInjectItemsResponse {})
    }

    async fn set_app_server_client_info(
        thread: &CodexThread,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<(), JSONRPCErrorError> {
        thread
            .set_app_server_client_info(
                app_server_client_name,
                app_server_client_version,
                MCP_ELICITATIONS_AUTO_DENY,
            )
            .await
            .map_err(|err| internal_error(format!("failed to set app server client info: {err}")))
    }

    async fn turn_steer_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        additional_context: IndexMap<String, CoreAdditionalContextEntry>,
    ) -> Result<TurnSteerResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await.inspect_err(|_| {
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;

        if params.expected_turn_id.is_empty() {
            self.track_error_response(request_id, /*error_type*/ None);
            return Err(invalid_request("expectedTurnId must not be empty"));
        }
        self.outgoing
            .record_request_turn_id(request_id, &params.expected_turn_id)
            .await;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                request_id,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error);
        }

        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let turn_id = thread
            .steer_input(
                mapped_items,
                additional_context,
                Some(&params.expected_turn_id),
                params.client_user_message_id,
                params.responsesapi_client_metadata,
            )
            .await
            .map_err(|err| {
                let (error, error_type) = steer_input_error(err);
                self.track_error_response(request_id, error_type);
                error
            })?;
        Ok(TurnSteerResponse { turn_id })
    }

    pub(crate) async fn turn_interrupt(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnInterruptParams,
        queue: &super::ThreadQueueRequestProcessor,
    ) -> Result<Option<TurnInterruptResponse>, JSONRPCErrorError> {
        let TurnInterruptParams { thread_id, turn_id } = params;
        let is_startup_interrupt = turn_id.is_empty();

        let (thread_uuid, thread) = self.load_thread(&thread_id).await?;

        if is_startup_interrupt {
            let thread_state_manager = self.thread_state_manager.clone();
            let request_id = request_id.clone();
            let queue = queue.clone();
            // Own revocation and queue settlement together. Disconnect can
            // drop the ACK waiter, but must not interrupt an accepted Stop.
            return self
                .background_tasks
                .spawn(
                    async move {
                        let observation = codex_protocol::timing::observations::Span::start_queued(
                            "cancel_startup", &thread_id, "", &request_id.request_id.to_string(),
                            serde_json::json!({"connection_id":request_id.connection_id.0,
                                "boundary":"startup_installation_fence_not_unbounded_cleanup"}));
                        let active_turn = {
                            let state = thread_state_manager.thread_state(thread_uuid).await;
                            state.lock().await.in_progress_turn_id().map(str::to_owned)
                        };
                        let pending_turn = thread_state_manager.cancel_pending_turn_starts(thread_uuid).await;
                        let (_, claimed_compact) = thread.cancel_pending_manual_compacts(None);
                        // A stale app-server startup claim must not hide a
                        // different turn already installed in core.
                        let target = thread.active_turn_id().await.or_else(|| pending_turn.clone()).or(active_turn);
                        for revoked in pending_turn.as_deref().into_iter().chain(
                            target.as_deref().filter(|id| Some(*id) != pending_turn.as_deref()),
                        ) {
                            // Co-record revocation before reporting Stop. Recovery must not
                            // resurrect accepted initial input from either cancelled owner.
                            thread.cancel_start_input_receipts(revoked).await.map_err(|error| {
                                internal_error(format!("failed to persist startup cancellation: {error}"))
                            })?;
                        }
                        // Wait only for the installation fence, not for unbounded cleanup.
                        // Older preparations carry the revoked token even if not yet in core.
                        thread.wait_for_startup_cancellation().await.map_err(|error| {
                            internal_error(format!("failed to fence startup interrupt: {error}"))
                        })?;
                        // A compaction that claimed dispatch could have been
                        // replacing the earlier active turn at the first snapshot.
                        // Recheck only this previously identified successor.
                        let target = if let Some(claimed) = claimed_compact
                            && thread.active_turn_id().await.as_deref() == Some(claimed.as_str())
                        {
                            Some(claimed)
                        } else {
                            target
                        };
                        if let Some(target) = target {
                            let interrupted = thread.interrupt_turn_if_active(&target).await.map_err(|error| {
                                internal_error(format!("failed to interrupt startup turn: {error}"))
                            })?;
                            if !interrupted && thread.active_turn_id().await.is_none() {
                                thread
                                    .interrupt_agents_left_running_by_failed_turn(Some(&target))
                                    .await;
                            }
                        } else {
                            // No turn to stop: Stop still reaches agents that a turn which
                            // ended on an error left running.
                            thread.interrupt_agents_left_running_by_failed_turn(None).await;
                        }
                        queue.pause_with_result(thread_uuid).await?;
                        observation.finish("fenced_and_queue_paused", serde_json::Value::Null);
                        Ok(Some(TurnInterruptResponse {}))
                    }
                    .in_current_span(),
                )
                .await
                .map_err(|error| internal_error(format!("startup interrupt task failed: {error}")))?;
        }

        let (cancelled_compact, claimed_compact) = thread.cancel_pending_manual_compacts(Some(&turn_id));
        if cancelled_compact {
            // Once revocation wins, its queue pause belongs to the runtime,
            // even if the connection drops before request bookkeeping or ACK.
            let pause = queue.pause_with_result(thread_uuid);
            self.outgoing.record_request_turn_id(request_id, &turn_id).await;
            pause.await?;
            return Ok(Some(TurnInterruptResponse {}));
        }
        if claimed_compact.is_some() {
            thread.wait_for_startup_cancellation().await.map_err(|error| {
                internal_error(format!("compaction dispatch is still pending: {error}"))
            })?;
        }

        // Record active-turn interrupts so we can reply when the terminal event arrives.
        let interrupt_reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_uuid).await;
            let core_turn_id = thread.active_turn_id().await;
            // An idle Stop may retry the exact failed turn, but must never target
            // a different remembered turn or bypass the active-turn ID check.
            if core_turn_id.is_none()
                && thread
                    .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
                    .await
            {
                return Ok(Some(TurnInterruptResponse {}));
            }
            let reservation = {
                let mut thread_state = thread_state.lock().await;
                validate_turn_interrupt_target(
                    core_turn_id.as_deref().map(|id| (id, &TurnStatus::InProgress)),
                    core_turn_id.is_some(),
                    &turn_id,
                )?;
                thread_state.reserve_interrupt(request_id.clone(), turn_id.clone())
            };

            self.outgoing
                .record_request_turn_id(request_id, &turn_id)
                .await;
            reservation
        };
        // Core checks identity while claiming terminal ownership. A completed
        // target must never turn this request into an interrupt of its successor.
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "cancel_turn", &thread_id, &turn_id, &request_id.request_id.to_string(),
            serde_json::json!({"connection_id":request_id.connection_id.0,
                "boundary":"core_interrupt_owner_not_client_ack"}));
        let interrupted = match thread.interrupt_turn_if_active(&turn_id).await {
            Ok(interrupted) => interrupted,
            Err(error) => {
                let state = self.thread_state_manager.thread_state(thread_uuid).await;
                let needs_response = state.lock().await.finish_interrupt(request_id);
                drop(interrupt_reservation);
                return if needs_response {
                    Err(internal_error(error.to_string()))
                } else {
                    Ok(None)
                };
            }
        };
        observation.finish(if interrupted { "interrupt_claimed" } else { "target_no_longer_active" },
            serde_json::Value::Null);
        if interrupted {
            // Let the listener acknowledge after terminal side effects (including
            // pausing queued prompts) have been persisted.
            interrupt_reservation.disarm();
            return Ok(None);
        }
        let state = self.thread_state_manager.thread_state(thread_uuid).await;
        let needs_response = state.lock().await.finish_interrupt(request_id);
        drop(interrupt_reservation);
        // The exact target may have failed between validation and core's
        // interrupt claim. Do not turn this into a Stop for its successor.
        if needs_response && thread.active_turn_id().await.is_none() {
            thread
                .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
                .await;
        }
        Ok(needs_response.then_some(TurnInterruptResponse {}))
    }
}

// Limit auxiliary provider work independently of regular turns. The durable store
// separately enforces one writer and a bounded attempt budget per report.
const MAX_CONCURRENT_BUG_CLASSIFIERS: usize = 4;
const BUG_CLASSIFIER_SCHEMA_VERSION: &str = "bug-classification-v2";
const BUG_CLASSIFIER_PROMPT_VERSION: &str = "bug-classifier-prompt-v3";
const BUG_CLASSIFIER_INSTRUCTIONS: &str = "Classify the supplied bug report. Return only the requested JSON object. The summary may be abstractive. For every other populated field, copy the fact exactly as a quote from the report. If the quote occurs once, set occurrence to null. If it occurs more than once, specify the 1-based occurrence from left to right, including overlapping occurrences. For severity, quote only a stated critical, high, medium, or low label in its original case, or use null if no supported severity is stated. Do not infer facts that are not stated in the report.";

struct BugDispatch {
    store: tokio::sync::OnceCell<BugStore>,
    started: std::sync::Once,
    wake: tokio::sync::watch::Sender<()>,
    /// A new process cannot infer the authorization behind another queue.
    owner: String,
    accepted_routes: tokio::sync::Mutex<BugClassifierRoutes>,
}

// Store one immutable route per contiguous settings/identity epoch, not one
// CodexThread, task, report, or credential snapshot per row.
#[derive(Default)]
struct BugClassifierRoutes {
    latest: HashMap<ThreadId, String>,
    routes: HashMap<String, (ThreadId, Arc<BugClassifierRoute>)>,
}

impl BugClassifierRoutes {
    fn record(&mut self, thread_id: ThreadId, route: BugClassifierRoute) -> String {
        if let Some(id) = self.latest.get(&thread_id)
            && let Some((_, existing)) = self.routes.get(id)
            && existing.same_as(&route)
        {
            return id.clone();
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.latest.insert(thread_id, id.clone());
        self.routes.insert(id.clone(), (thread_id, Arc::new(route)));
        id
    }

    fn get(&self, id: &str) -> Option<Arc<BugClassifierRoute>> {
        self.routes.get(id).map(|(_, route)| Arc::clone(route))
    }

    fn remove(&mut self, id: &str) {
        if let Some((thread_id, _)) = self.routes.remove(id)
            && self.latest.get(&thread_id).is_some_and(|latest| latest == id)
        {
            self.latest.remove(&thread_id);
        }
    }
}

struct BugClassifierRoute {
    config: Arc<Config>,
    auth_manager: Arc<AuthManager>,
    managed_auth_epoch: Option<u64>,
    requested_model: String,
    session_source: SessionSource,
    originator: String,
}

impl BugClassifierRoute {
    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.config, &other.config)
            && Arc::ptr_eq(&self.auth_manager, &other.auth_manager)
            && self.managed_auth_epoch == other.managed_auth_epoch
            && self.requested_model == other.requested_model
            && self.session_source == other.session_source
            && self.originator == other.originator
    }
}

async fn wait_for_bug_store_retry(shutdown: &CancellationToken) {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
    }
}

async fn run_bug_git_enrichment(
    store: BugStore,
    shutdown: CancellationToken,
    mut wake: tokio::sync::watch::Receiver<()>,
) {
    while !shutdown.is_cancelled() {
        let (cwd, token) = match store.claim_git_enrichment().await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                let delay = match store.git_lease_retry_delay().await {
                    Ok(delay) => delay,
                    Err(error) => {
                        tracing::warn!(%error, "could not read bug Git enrichment leases");
                        wait_for_bug_store_retry(&shutdown).await;
                        continue;
                    }
                };
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    update = wake.changed() => {
                        if update.is_err() {
                            return;
                        }
                    }
                    _ = async {
                        match delay {
                            Some(delay) => tokio::time::sleep(delay).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                }
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "could not claim durable bug Git enrichment");
                wait_for_bug_store_retry(&shutdown).await;
                continue;
            }
        };

        let evidence = if shutdown.is_cancelled() {
            None
        } else if let Some(path) = cwd.parse::<PathUri>().ok().and_then(|uri| uri.to_abs_path().ok()) {
            let discovery = discover_bug_git(&shutdown, path);
            tokio::pin!(discovery);
            loop {
                tokio::select! {
                    biased;
                    evidence = &mut discovery => break evidence,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                        if let Err(error) = store.renew_git_enrichment(&cwd, &token).await {
                            tracing::warn!(%error, "could not renew bug Git enrichment lease");
                        }
                    }
                }
            }
        } else {
            // Never fall back to the display cwd (for example, if the database
            // has been moved across hosts).
            tracing::warn!("bug Git enrichment cwd is not a native path");
            Some((None, None))
        };

        if let Some((repository_root, git_commit)) = evidence {
            let captured_at = chrono::Utc::now().timestamp();
            match store
                .finish_git_enrichment(
                    &cwd,
                    &token,
                    repository_root.as_deref(),
                    git_commit.as_deref(),
                    captured_at,
                )
                .await
            {
                Ok(()) => continue,
                Err(error) => tracing::warn!(%error, "could not enrich durable bug reports"),
            }
        }
        if let Err(error) = store.release_git_enrichment(&cwd, &token).await {
            tracing::warn!(%error, "could not release bug Git enrichment lease");
        }
        wait_for_bug_store_retry(&shutdown).await;
    }
}

async fn discover_bug_git(
    shutdown: &CancellationToken,
    cwd: AbsolutePathBuf,
) -> Option<(Option<String>, Option<String>)> {
    let root_cwd = cwd.clone();
    let mut root_task = tokio::task::spawn_blocking(move || {
        codex_git_utils::get_git_repo_root(root_cwd.as_path())
            .map(|path| path.to_string_lossy().into_owned())
    });
    let root = async {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                // Abort only if blocking work has not started. Still join it
                // so admission lasts until the lookup actually stops.
                root_task.abort();
                root_task.await
            }
            result = &mut root_task => result,
        }
    };
    let head = async {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => None,
            head = codex_git_utils::get_head_commit_hash(cwd.as_path()) => head.map(|sha| sha.0),
        }
    };
    let (repository_root, git_commit) = tokio::join!(root, head);
    if shutdown.is_cancelled() {
        return None;
    }
    let repository_root = repository_root.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not discover bug report Git root");
        None
    });
    Some((repository_root, git_commit))
}

#[derive(Clone)]
struct BugClassifierContext {
    auth_manager: Arc<AuthManager>,
    managed_auth_epoch: Option<u64>,
    config: Arc<Config>,
    provider: ModelProviderInfo,
    provider_id: String,
    requested_model: String,
    model_info: ModelInfo,
    session_source: SessionSource,
    originator: String,
    shutdown: CancellationToken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BugClassifierResult {
    summary: String,
    severity: Option<CitedFact>,
    failure_mechanism: Option<CitedFact>,
    affected_components: Vec<CitedFact>,
    stated_cause: Option<CitedFact>,
    required_repair: Option<CitedFact>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CitedFact {
    quote: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    occurrence: Option<usize>,
}

struct ValidatedBugClassification {
    summary: String,
    severity: Option<String>,
    failure_mechanism: Option<String>,
    affected_components_json: String,
    stated_cause: Option<String>,
    required_repair: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum BugClassificationFailure {
    Cancelled,
    DeadlineExceeded,
    InputTooLarge,
    Provider,
    ProviderContextUnavailable,
    MalformedOutput,
    Schema,
    Grounding,
}

impl BugClassificationFailure {
    fn category(self) -> BugFailureCategory {
        match self {
            Self::Cancelled => BugFailureCategory::Cancelled,
            // Keep the persisted coarse category compatible with the existing
            // schema; the immutable attempt receipt records the exact outcome.
            Self::DeadlineExceeded => BugFailureCategory::Provider,
            Self::InputTooLarge => BugFailureCategory::Schema,
            Self::Provider | Self::ProviderContextUnavailable => BugFailureCategory::Provider,
            Self::MalformedOutput => BugFailureCategory::MalformedOutput,
            Self::Schema => BugFailureCategory::Schema,
            Self::Grounding => BugFailureCategory::Grounding,
        }
    }
}

async fn classify_bug_claim(
    store: &BugStore,
    shutdown: &CancellationToken,
    claim: BugClaim,
    load_context: impl std::future::Future<
        Output = Result<BugClassifierContext, BugClassificationFailure>,
    >,
) {
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::from_std(claim.work_deadline);
    let mut receipt = BugAttemptReceipt {
        dispatched: Some(false),
        ..Default::default()
    };
    let result = async {
        // Both initial and retry claims cover context discovery with the same
        // budget as provider work. Setup cancellation is proven pre-dispatch.
        let context = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(BugClassificationFailure::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(BugClassificationFailure::DeadlineExceeded),
            context = load_context => context,
        }?;
        receipt.requested_model = context.requested_model.clone();
        receipt.resolved_model = context.model_info.slug.clone();
        tokio::time::timeout_at(deadline, classify_bug_report(&context, &claim, &mut receipt))
            .await
            .unwrap_or(Err(BugClassificationFailure::DeadlineExceeded))
            .map(|classification| (classification, context))
    }
    .await;
    receipt.duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    receipt.outcome = match &result {
        Ok(_) => "classified",
        Err(BugClassificationFailure::Cancelled) => "cancelled",
        Err(BugClassificationFailure::DeadlineExceeded) => "deadline_exceeded",
        Err(BugClassificationFailure::InputTooLarge) => "input_too_large",
        Err(BugClassificationFailure::Provider) => "provider_error",
        Err(BugClassificationFailure::ProviderContextUnavailable) => "provider_context_unavailable",
        Err(BugClassificationFailure::MalformedOutput) => "malformed_output",
        Err(BugClassificationFailure::Schema) => "schema_error",
        Err(BugClassificationFailure::Grounding) => "grounding_error",
    }
    .into();
    let normalized = result
        .as_ref()
        .map(|(classification, context)| BugClassification {
            summary: &classification.summary,
            severity: classification.severity.as_deref(),
            failure_mechanism: classification.failure_mechanism.as_deref(),
            affected_components_json: &classification.affected_components_json,
            stated_cause: classification.stated_cause.as_deref(),
            required_repair: classification.required_repair.as_deref(),
            classifier_provider_id: &context.provider_id,
            classifier_requested_model: &context.requested_model,
            classifier_resolved_model: Some(context.model_info.slug.as_str()),
            classifier_reasoning_effort: "low",
            classifier_schema_version: BUG_CLASSIFIER_SCHEMA_VERSION,
            classifier_prompt_version: BUG_CLASSIFIER_PROMPT_VERSION,
        })
        .map_err(|failure| failure.category());
    settle_bug_attempt(store, &claim, &receipt, shutdown, normalized).await;
}

async fn settle_bug_attempt(
    store: &BugStore,
    claim: &BugClaim,
    receipt: &BugAttemptReceipt,
    shutdown: &CancellationToken,
    result: Result<BugClassification<'_>, BugFailureCategory>,
) {
    // Keep the paid result in this worker while retrying its local writes, never
    // dispatching another provider attempt. Receipt accounting must be durable
    // before any write clears the claim, including after semantic failure.
    if !retry_bug_store_write(claim, shutdown, "attempt receipt", || {
        store.record_attempt_receipt(claim, receipt)
    })
    .await
    {
        return;
    }
    match result {
        Ok(classification) => {
            retry_bug_store_write(claim, shutdown, "classification", || {
                store.commit_classification(claim.id, &claim.claim_token, classification.clone())
            })
            .await;
        }
        Err(category) => {
            retry_bug_store_write(claim, shutdown, "failure release", || {
                store.release_failure(claim.id, &claim.claim_token, category)
            })
            .await;
        }
    }
}

async fn retry_bug_store_write<Fut>(
    claim: &BugClaim,
    shutdown: &CancellationToken,
    phase: &str,
    mut write: impl FnMut() -> Fut,
) -> bool
where
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let mut delays = [100, 500, 2_000].into_iter().map(std::time::Duration::from_millis);
    loop {
        match write().await {
            Ok(true) => return true,
            Ok(false) => {
                tracing::warn!(bug_id = claim.id, attempt_id = %claim.attempt_id, phase,
                    "bug classifier write found no matching receipt or writer");
                return false;
            }
            Err(error) => {
                // Always try the initial write, even at shutdown or after a
                // provider deadline. Only retries consume the bounded backoff.
                if let Some(delay) = delays.next()
                    && claim.work_deadline.saturating_duration_since(std::time::Instant::now()) > delay
                {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => {}
                        _ = tokio::time::sleep(delay) => continue,
                    }
                }
                tracing::warn!(bug_id = claim.id, attempt_id = %claim.attempt_id, phase, %error,
                    "could not persist bug classifier outcome");
                return false;
            }
        }
    }
}

async fn classify_bug_report(
    context: &BugClassifierContext,
    claim: &BugClaim,
    receipt: &mut BugAttemptReceipt,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let raw_text = &claim.raw_text;
    if std::time::Instant::now() >= claim.work_deadline {
        return Err(BugClassificationFailure::DeadlineExceeded);
    }
    // Bytes conservatively upper-bound text tokens; reserve at least half of
    // the known context for instructions/schema/output. Never excerpt raw
    // evidence: grounded offsets continue to address the unchanged report.
    let input_budget = context.model_info.context_window
        .and_then(|window| usize::try_from(window).ok())
        .map(|window| window / 2).unwrap_or(4096).min(128 * 1024);
    if raw_text.len() > input_budget {
        return Err(BugClassificationFailure::InputTooLarge);
    }
    let classifier_thread_id =
        ThreadId::from_string(&claim.attempt_id).map_err(|_| BugClassificationFailure::Provider)?;
    let agent_identity_policy = if context.config.features.enabled(Feature::UseAgentIdentity) {
        AgentIdentityAuthPolicy::ChatGptAuth
    } else {
        AgentIdentityAuthPolicy::JwtOnly
    };
    let model_client = ModelClient::new(
        Some(Arc::clone(&context.auth_manager)),
        agent_identity_policy,
        classifier_thread_id,
        context.provider.clone(),
        context.session_source.clone(),
        context.originator.clone(),
        context.config.model_verbosity,
        context
            .config
            .features
            .enabled(Feature::EnableRequestCompression),
        None,
        None,
        context.config.http_client_factory(),
    ).with_expected_managed_auth_epoch(context.managed_auth_epoch);

    let mut prompt = Prompt::default();
    prompt.input = vec![ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: raw_text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }]
    .into();
    prompt.base_instructions = Arc::from(BUG_CLASSIFIER_INSTRUCTIONS);
    prompt.set_output_schema(Some(bug_classifier_schema()));

    let telemetry = SessionTelemetry::new(
        classifier_thread_id,
        context.requested_model.as_str(),
        context.model_info.slug.as_str(),
        None,
        None,
        None,
        "bug-classifier".to_string(),
        false,
        "bug-classifier".to_string(),
        context.session_source.clone(),
    );
    let responses_metadata =
        CodexResponsesMetadata::for_bug_classifier(&claim.attempt_id, &claim.thread_id, claim.id);
    let mut session = model_client.new_session();
    if context.shutdown.is_cancelled() {
        return Err(BugClassificationFailure::Cancelled);
    }
    // Stream setup may fail after send; absence of a response is not evidence
    // of no dispatch or no provider spend.
    receipt.dispatched = None;
    let mut stream = tokio::select! {
        _ = context.shutdown.cancelled() => return Err(BugClassificationFailure::Cancelled),
        result = session.stream(
            &prompt,
            &context.model_info,
            &telemetry,
            Some(ReasoningEffort::Low),
            ReasoningSummary::None,
            None,
            &responses_metadata,
        ) => result.map_err(|_| BugClassificationFailure::Provider)?,
    };

    consume_bug_classification_stream(&mut stream, &context.shutdown, raw_text, receipt).await
}

async fn consume_bug_classification_stream(
    stream: &mut (impl futures::Stream<Item = Result<ResponseEvent, CodexErr>> + Unpin),
    shutdown: &CancellationToken,
    raw_text: &str,
    receipt: &mut BugAttemptReceipt,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let mut completed = false;
    let mut output_count = 0usize;
    let mut output = None;
    loop {
        let event = tokio::select! {
            _ = shutdown.cancelled() => return Err(BugClassificationFailure::Cancelled),
            event = stream.next() => event,
        };
        let Some(event) = event else {
            break;
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                if let Some(usage) = error.terminal_usage() {
                    receipt.token_usage = usage.clone();
                    receipt.terminal_observed = true;
                    receipt.dispatched = Some(true);
                }
                if let Some(response_id) = error.terminal_response_id() {
                    receipt.response_id = Some(response_id.to_owned());
                    receipt.terminal_observed = true;
                    receipt.dispatched = Some(true);
                }
                return Err(BugClassificationFailure::Provider);
            }
        };
        match event {
            ResponseEvent::Created => {
                // Provider acknowledgement proves dispatch, not completion.
                receipt.dispatched = Some(true);
            }
            ResponseEvent::OutputItemDone(item) => {
                receipt.dispatched = Some(true);
                if matches!(item, ResponseItem::Reasoning { .. }) {
                    continue;
                }
                output_count += 1;
                if let ResponseItem::Message { role, content, .. } = item
                    && role == "assistant"
                    && let [ContentItem::OutputText { text }] = content.as_slice()
                {
                    output = Some(text.clone());
                }
            }
            ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            } => {
                receipt.response_id = Some(response_id);
                receipt.token_usage = token_usage;
                receipt.dispatched = Some(true);
                receipt.terminal_observed = true;
                completed = true;
                break;
            }
            progress if progress.advances_model_response() => {
                // Fresh streams can report output before a Created event. This
                // establishes dispatch without counting a completed item.
                receipt.dispatched = Some(true);
            }
            _ => {}
        }
    }

    if !completed || output_count != 1 {
        return Err(BugClassificationFailure::MalformedOutput);
    }
    let output = output.ok_or(BugClassificationFailure::MalformedOutput)?;
    parse_bug_classification(&output, raw_text)
}

fn parse_bug_classification(
    output: &str,
    raw_text: &str,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let value: Value =
        serde_json::from_str(output).map_err(|_| BugClassificationFailure::MalformedOutput)?;
    let object = value.as_object().ok_or(BugClassificationFailure::Schema)?;
    let expected = [
        "summary",
        "severity",
        "failureMechanism",
        "affectedComponents",
        "statedCause",
        "requiredRepair",
    ];
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(BugClassificationFailure::Schema);
    }
    let result: BugClassifierResult =
        serde_json::from_value(value).map_err(|_| BugClassificationFailure::Schema)?;
    if result.summary.trim().is_empty() {
        return Err(BugClassificationFailure::Schema);
    }

    let severity = result
        .severity
        .map(|fact| normalize_severity(&fact, raw_text))
        .transpose()?;
    let failure_mechanism = result
        .failure_mechanism
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let affected_components = result
        .affected_components
        .iter()
        .map(|fact| validate_free_text_fact(fact, raw_text))
        .collect::<Result<Vec<_>, _>>()?;
    let stated_cause = result
        .stated_cause
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let required_repair = result
        .required_repair
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let affected_components_json = serde_json::to_string(&affected_components)
        .map_err(|_| BugClassificationFailure::Schema)?;

    Ok(ValidatedBugClassification {
        summary: result.summary,
        severity,
        failure_mechanism,
        affected_components_json,
        stated_cause,
        required_repair,
    })
}

fn validate_free_text_fact(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<String, BugClassificationFailure> {
    Ok(raw_text[grounded_quote_span(fact, raw_text)?].to_owned())
}

fn normalize_severity(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<String, BugClassificationFailure> {
    let span = grounded_quote_span(fact, raw_text)?;
    let quote = &raw_text[span.clone()];
    let trimmed_start = quote.trim_start();
    let start = span.start + (quote.len() - trimmed_start.len());
    let label = trimmed_start.trim_end();
    let end = start + label.len();
    let normalized = label.to_ascii_lowercase();
    let word_char = |ch: char| ch.is_alphanumeric() || ch == '_';
    if !matches!(normalized.as_str(), "critical" | "high" | "medium" | "low")
        || raw_text[..start].chars().next_back().is_some_and(word_char)
        || raw_text[end..].chars().next().is_some_and(word_char)
    {
        return Err(BugClassificationFailure::Grounding);
    }

    // A standalone label or an explicit severity field/phrase provides
    // evidence. A whole word in ordinary prose ("high latency") does not.
    let before = raw_text[..start].rsplit('\n').next().unwrap_or_default();
    let after = raw_text[end..].split('\n').next().unwrap_or_default();
    let heading_markup = [' ', '\t', '\r', '*', '_', '`', '#', '[', ']'];
    let before = before.trim_end_matches(heading_markup).to_ascii_lowercase();
    let after = after.trim_start_matches(heading_markup).to_ascii_lowercase();
    let field = ["severity:", "severity=", "severity is", "severity level:"]
        .iter()
        .any(|suffix| {
            before.strip_suffix(suffix)
                .is_some_and(|prefix| !prefix.chars().next_back().is_some_and(word_char))
        });
    let field_with_space = before.trim_end_matches([':', '=']).trim_end();
    let field_with_space = field_with_space != before
        && field_with_space.strip_suffix("severity")
            .is_some_and(|prefix| !prefix.chars().next_back().is_some_and(word_char));
    let phrase = after.strip_prefix("severity")
        .is_some_and(|suffix| !suffix.chars().next().is_some_and(word_char));
    let standalone = before.trim_matches(heading_markup).is_empty()
        && after.trim_matches(heading_markup).is_empty();
    if !(field || field_with_space || phrase || standalone) {
        return Err(BugClassificationFailure::Grounding);
    }
    Ok(normalized)
}

fn grounded_quote_span(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<std::ops::Range<usize>, BugClassificationFailure> {
    let quote = fact.quote.as_str();
    let Some(first) = quote.chars().next() else {
        return Err(BugClassificationFailure::Grounding);
    };
    let step = first.len_utf8();
    let first_start = raw_text
        .find(quote)
        .ok_or(BugClassificationFailure::Grounding)?;
    let start = match fact.occurrence {
        Some(0) => return Err(BugClassificationFailure::Grounding),
        Some(1) => first_start,
        Some(occurrence) => overlapping_quote_start(quote, raw_text, occurrence)
            .ok_or(BugClassificationFailure::Grounding)?,
        None if raw_text[first_start + step..].contains(quote) => {
            return Err(BugClassificationFailure::Grounding);
        }
        None => first_start,
    };
    // An exact byte match of a nonempty UTF-8 string starts and ends on scalar boundaries.
    Ok(start..start + quote.len())
}

// Prefix fallback (KMP) counts overlapping occurrences in linear time even
// when a long quote repeats at nearly every byte of the source.
fn overlapping_quote_start(quote: &str, raw_text: &str, mut occurrence: usize) -> Option<usize> {
    let needle = quote.as_bytes();
    let mut prefix = vec![0; needle.len()];
    let advance = |mut matched: usize, byte: u8, prefix: &[usize]| {
        while matched != 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched + usize::from(byte == needle[matched])
    };
    for index in 1..needle.len() {
        prefix[index] = advance(prefix[index - 1], needle[index], &prefix);
    }
    let mut matched = 0;
    for (index, byte) in raw_text.bytes().enumerate() {
        matched = advance(matched, byte, &prefix);
        if matched == needle.len() {
            occurrence -= 1;
            if occurrence == 0 {
                return Some(index + 1 - needle.len());
            }
            matched = prefix[matched - 1];
        }
    }
    None
}

fn bug_classifier_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "severity", "failureMechanism", "affectedComponents", "statedCause", "requiredRepair"],
        "properties": {
            "summary": { "type": "string" },
            "severity": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "failureMechanism": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "affectedComponents": { "type": "array", "items": cited_fact_schema() },
            "statedCause": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "requiredRepair": { "anyOf": [{ "type": "null" }, cited_fact_schema()] }
        }
    })
}

fn cited_fact_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["quote", "occurrence"],
        "properties": {
            "quote": { "type": "string" },
            "occurrence": { "anyOf": [{ "type": "null" }, { "type": "integer", "minimum": 1 }] }
        }
    })
}


const MCP_ELICITATIONS_AUTO_DENY: bool = false;
