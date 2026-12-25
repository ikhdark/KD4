//! The TrackEventRequest envelope, shared client/runtime metadata, thread initialization, hook and turn payloads.

mod compaction;
mod plugins;
mod reviews;
mod tool_items;

use crate::facts::AcceptedLineFingerprint;
use crate::facts::CodexErrKind;

use crate::facts::HookRunFact;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::ThreadInitializationMode;
use crate::facts::TrackEventsContext;
use crate::facts::TurnDeliveryFact;
use crate::facts::TurnStatus;
use crate::facts::TurnSteerRejectionReason;
use crate::facts::TurnSteerResult;
use crate::facts::TurnSubmissionType;
use codex_app_server_protocol_types::CodexErrorInfo;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnTiming;
use serde::Serialize;
pub(crate) use compaction::CodexCompactionEventRequest;
pub(crate) use compaction::codex_compaction_event_params;
pub(crate) use plugins::CodexPluginEventRequest;
pub(crate) use plugins::CodexPluginInstallFailedEventRequest;
pub(crate) use plugins::CodexPluginInstallFailedMetadata;
pub(crate) use plugins::CodexPluginInstallRequestedEventRequest;
pub(crate) use plugins::CodexPluginUsedEventRequest;
pub(crate) use plugins::codex_plugin_install_requested_metadata;
pub(crate) use plugins::codex_plugin_metadata;
pub(crate) use plugins::codex_plugin_used_metadata;
pub(crate) use plugins::plugin_state_event_type;
pub(crate) use reviews::CodexReviewEventParams;
pub(crate) use reviews::CodexReviewEventRequest;
pub(crate) use reviews::ReviewResolution;
pub(crate) use reviews::ReviewStatus;
pub(crate) use reviews::ReviewSubjectKind;
pub(crate) use reviews::ReviewTrigger;
pub(crate) use reviews::Reviewer;
pub(crate) use tool_items::CodexCollabAgentToolCallEventParams;
pub(crate) use tool_items::CodexCollabAgentToolCallEventRequest;
pub(crate) use tool_items::CodexCommandExecutionEventParams;
pub(crate) use tool_items::CodexCommandExecutionEventRequest;
pub(crate) use tool_items::CodexDynamicToolCallEventParams;
pub(crate) use tool_items::CodexDynamicToolCallEventRequest;
pub(crate) use tool_items::CodexFileChangeEventParams;
pub(crate) use tool_items::CodexFileChangeEventRequest;
pub(crate) use tool_items::CodexImageGenerationEventParams;
pub(crate) use tool_items::CodexImageGenerationEventRequest;
pub(crate) use tool_items::CodexMcpToolCallEventParams;
pub(crate) use tool_items::CodexMcpToolCallEventRequest;
pub(crate) use tool_items::CodexToolItemEventBase;
pub(crate) use tool_items::CodexWebSearchEventParams;
pub(crate) use tool_items::CodexWebSearchEventRequest;
pub(crate) use tool_items::FinalApprovalOutcome;
pub(crate) use tool_items::ToolItemFailureKind;
pub(crate) use tool_items::ToolItemTerminalStatus;
pub(crate) use tool_items::WebSearchActionKind;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppServerRpcTransport {
    Stdio,
    Websocket,
    InProcess,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum TrackEventRequest {
    ThreadInitialized(ThreadInitializedEvent),
    HookRun(CodexHookRunEventRequest),
    Compaction(Box<CodexCompactionEventRequest>),

    TurnEvent(Box<CodexTurnEventRequest>),
    TurnDelivery(Box<CodexTurnDeliveryEventRequest>),
    TurnSteer(CodexTurnSteerEventRequest),
    CommandExecution(CodexCommandExecutionEventRequest),
    FileChange(CodexFileChangeEventRequest),
    McpToolCall(CodexMcpToolCallEventRequest),
    DynamicToolCall(CodexDynamicToolCallEventRequest),
    CollabAgentToolCall(CodexCollabAgentToolCallEventRequest),
    WebSearch(CodexWebSearchEventRequest),
    ImageGeneration(CodexImageGenerationEventRequest),
    AcceptedLineFingerprints(Box<CodexAcceptedLineFingerprintsEventRequest>),
    ReviewEvent(CodexReviewEventRequest),
    PluginUsed(CodexPluginUsedEventRequest),
    PluginInstallRequested(CodexPluginInstallRequestedEventRequest),
    PluginStateChanged(CodexPluginEventRequest),
    PluginInstallFailed(CodexPluginInstallFailedEventRequest),
}

impl TrackEventRequest {
    pub(crate) fn should_send_in_isolated_request(&self) -> bool {
        matches!(self, Self::AcceptedLineFingerprints(_))
    }
}

#[derive(Serialize)]
pub(crate) struct CodexAcceptedLineFingerprintsEventParams {
    pub(crate) event_type: &'static str,
    pub(crate) turn_id: String,
    pub(crate) thread_id: String,
    pub(crate) product_surface: Option<String>,
    pub(crate) model_slug: Option<String>,
    pub(crate) completed_at: u64,
    pub(crate) repo_hash: Option<String>,
    pub(crate) accepted_added_lines: u64,
    pub(crate) accepted_deleted_lines: u64,
    pub(crate) line_fingerprints: Vec<AcceptedLineFingerprint>,
}

#[derive(Serialize)]
pub(crate) struct CodexAcceptedLineFingerprintsEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexAcceptedLineFingerprintsEventParams,
}

#[derive(Clone, Serialize)]
pub(crate) struct CodexAppServerClientMetadata {
    pub(crate) product_client_id: String,
    pub(crate) client_name: Option<String>,
    pub(crate) client_version: Option<String>,
    pub(crate) rpc_transport: AppServerRpcTransport,
    pub(crate) experimental_api_enabled: Option<bool>,
}

#[derive(Clone, Serialize)]
pub(crate) struct CodexRuntimeMetadata {
    pub(crate) codex_rs_version: String,
    pub(crate) runtime_os: String,
    pub(crate) runtime_os_version: String,
    pub(crate) runtime_arch: String,
}

#[derive(Serialize)]
pub(crate) struct ThreadInitializedEventParams {
    pub(crate) thread_id: String,
    pub(crate) session_id: String,
    pub(crate) app_server_client: CodexAppServerClientMetadata,
    pub(crate) runtime: CodexRuntimeMetadata,
    pub(crate) model: String,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) initialization_mode: ThreadInitializationMode,
    pub(crate) subagent_source: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) forked_from_thread_id: Option<String>,
    pub(crate) created_at: u64,
}

#[derive(Serialize)]
pub(crate) struct ThreadInitializedEvent {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: ThreadInitializedEventParams,
}

#[derive(Serialize)]
pub(crate) struct CodexHookRunMetadata {
    pub(crate) thread_id: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) product_client_id: Option<String>,
    pub(crate) model_slug: Option<String>,
    pub(crate) hook_name: Option<String>,
    pub(crate) hook_source: Option<&'static str>,
    pub(crate) status: Option<HookRunStatus>,
}

#[derive(Serialize)]
pub(crate) struct CodexHookRunEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexHookRunMetadata,
}

#[derive(Serialize)]
pub(crate) struct CodexTurnEventParams {
    pub(crate) thread_id: String,
    pub(crate) session_id: String,
    pub(crate) turn_id: String,
    pub(crate) submission_type: Option<TurnSubmissionType>,
    pub(crate) app_server_client: CodexAppServerClientMetadata,
    pub(crate) runtime: CodexRuntimeMetadata,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) initialization_mode: ThreadInitializationMode,
    pub(crate) subagent_source: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) model_provider: Option<String>,
    pub(crate) sandbox_policy: Option<&'static str>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) reasoning_summary: Option<String>,
    pub(crate) service_tier: Option<String>,
    pub(crate) approval_policy: Option<String>,
    pub(crate) sandbox_network_access: Option<bool>,
    pub(crate) personality: Option<String>,
    pub(crate) workspace_kind: Option<String>,
    pub(crate) num_input_images: Option<usize>,
    pub(crate) is_first_turn: Option<bool>,
    pub(crate) status: Option<TurnStatus>,
    pub(crate) turn_error: Option<CodexErrorInfo>,
    pub(crate) codex_error_kind: Option<CodexErrKind>,
    pub(crate) codex_error_http_status_code: Option<u16>,
    pub(crate) steer_count: Option<usize>,
    pub(crate) total_tool_call_count: Option<usize>,
    pub(crate) shell_command_count: Option<usize>,
    pub(crate) file_change_count: Option<usize>,
    pub(crate) mcp_tool_call_count: Option<usize>,
    pub(crate) dynamic_tool_call_count: Option<usize>,
    pub(crate) subagent_tool_call_count: Option<usize>,
    pub(crate) web_search_count: Option<usize>,
    pub(crate) image_generation_count: Option<usize>,
    /// These scalars are observed turn subtotals, qualified by receipt coverage.
    pub(crate) token_usage_scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token_usage_coverage: Option<codex_protocol::protocol::TokenUsageCoverage>,
    pub(crate) input_tokens: Option<i64>,
    pub(crate) cached_input_tokens: Option<i64>,
    pub(crate) output_tokens: Option<i64>,
    pub(crate) reasoning_output_tokens: Option<i64>,
    pub(crate) total_tokens: Option<i64>,
    pub(crate) before_first_sampling_ms: Option<u64>,
    pub(crate) sampling_ms: Option<u64>,
    pub(crate) between_sampling_overhead_ms: Option<u64>,
    pub(crate) tool_blocking_ms: Option<u64>,
    pub(crate) after_last_sampling_ms: Option<u64>,
    pub(crate) sampling_request_count: Option<u32>,
    pub(crate) sampling_retry_count: Option<u32>,
    pub(crate) compaction: Option<u32>,
    pub(crate) tool_result: Option<u32>,
    pub(crate) server_end_turn_false: Option<u32>,
    pub(crate) pending_input: Option<u32>,
    pub(crate) stop_hook: Option<u32>,
    pub(crate) invalid_image_recovery: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) timing: Option<TurnTiming>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) started_at: Option<u64>,
    pub(crate) completed_at: Option<u64>,
    /// Missing facts are unknown, never fabricated zero/default observations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing_facts: Vec<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct CodexTurnEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexTurnEventParams,
}

#[derive(Serialize)]
pub(crate) struct CodexTurnDeliveryEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: TurnDeliveryFact,
}

#[derive(Serialize)]
pub(crate) struct CodexTurnSteerEventParams {
    pub(crate) thread_id: String,
    pub(crate) session_id: String,
    pub(crate) expected_turn_id: Option<String>,
    pub(crate) accepted_turn_id: Option<String>,
    pub(crate) app_server_client: CodexAppServerClientMetadata,
    pub(crate) runtime: CodexRuntimeMetadata,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) subagent_source: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) num_input_images: usize,
    pub(crate) result: TurnSteerResult,
    pub(crate) rejection_reason: Option<TurnSteerRejectionReason>,
    pub(crate) created_at: u64,
}

#[derive(Serialize)]
pub(crate) struct CodexTurnSteerEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexTurnSteerEventParams,
}

pub(crate) fn codex_hook_run_metadata(
    tracking: &TrackEventsContext,
    hook: HookRunFact,
) -> CodexHookRunMetadata {
    CodexHookRunMetadata {
        thread_id: Some(tracking.thread_id.clone()),
        turn_id: Some(tracking.turn_id.clone()),
        product_client_id: Some(tracking.product_client_id.clone()),
        model_slug: Some(tracking.model_slug.clone()),
        hook_name: Some(hook.event_name.as_pascal_case_label().to_owned()),
        hook_source: Some(hook.hook_source.as_snake_case_label()),
        status: Some(analytics_hook_status(hook.status)),
    }
}

pub(crate) fn current_runtime_metadata() -> CodexRuntimeMetadata {
    let os_info = os_info::get();
    CodexRuntimeMetadata {
        codex_rs_version: env!("CARGO_PKG_VERSION").to_string(),
        runtime_os: std::env::consts::OS.to_string(),
        runtime_os_version: os_info.version().to_string(),
        runtime_arch: std::env::consts::ARCH.to_string(),
    }
}

pub(crate) fn subagent_thread_started_event_request(
    input: SubAgentThreadStartedInput,
) -> ThreadInitializedEvent {
    let event_params = ThreadInitializedEventParams {
        thread_id: input.thread_id,
        session_id: input.session_id,
        app_server_client: CodexAppServerClientMetadata {
            product_client_id: input.product_client_id,
            client_name: Some(input.client_name),
            client_version: Some(input.client_version),
            rpc_transport: AppServerRpcTransport::InProcess,
            experimental_api_enabled: None,
        },
        runtime: current_runtime_metadata(),
        model: input.model,
        thread_source: Some(ThreadSource::Subagent),
        initialization_mode: ThreadInitializationMode::New,
        subagent_source: Some(subagent_source_name(&input.subagent_source)),
        parent_thread_id: input.parent_thread_id,
        forked_from_thread_id: input.forked_from_thread_id,
        created_at: input.created_at,
    };
    ThreadInitializedEvent {
        event_type: "codex_thread_initialized",
        event_params,
    }
}

pub(crate) fn subagent_source_name(subagent_source: &SubAgentSource) -> String {
    subagent_source.kind().to_string()
}

fn analytics_hook_status(status: HookRunStatus) -> HookRunStatus {
    match status {
        // Running is unexpected here and normalized defensively.
        HookRunStatus::Running => HookRunStatus::Failed,
        other => other,
    }
}
