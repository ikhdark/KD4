//! The AnalyticsFact envelope with turn, thread and hook facts.

mod compaction;
mod error_kind;
mod plugins;
mod turn_steer;

use crate::events::AppServerRpcTransport;
use crate::events::CodexRuntimeMetadata;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerResponse;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTiming;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use serde::Serialize;
use std::path::PathBuf;
pub use compaction::CodexCompactionEvent;
pub use compaction::CompactionPhase;
pub use compaction::CompactionReason;
pub use compaction::CompactionStatus;
pub use compaction::CompactionTrigger;
pub use error_kind::CodexErrKind;
pub use error_kind::TurnCodexErrorFact;
pub use plugins::PluginInstallRequestSource;
pub use plugins::PluginInstallRequested;
pub use plugins::PluginInstallRequestedPlugin;
pub use plugins::PluginInstallSource;
pub use turn_steer::AnalyticsJsonRpcError;
pub use turn_steer::CodexTurnSteerEvent;
pub use turn_steer::InputError;
pub use turn_steer::TurnSteerRejectionReason;
pub use turn_steer::TurnSteerRequestError;
pub use turn_steer::TurnSteerResult;
pub(crate) use error_kind::TurnCodexError;
pub(crate) use plugins::PluginInstallFailedInput;
pub(crate) use plugins::PluginInstallRequestedInput;
pub(crate) use plugins::PluginState;
pub(crate) use plugins::PluginStateChangedInput;
pub(crate) use plugins::PluginUsedInput;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AcceptedLineFingerprint {
    pub path_hash: String,
    pub line_hash: String,
}

#[derive(Clone)]
pub struct TrackEventsContext {
    pub model_slug: String,
    pub thread_id: String,
    pub turn_id: String,
    pub product_client_id: String,
}

pub fn build_track_events_context(
    model_slug: String,
    thread_id: String,
    turn_id: String,
    product_client_id: String,
) -> TrackEventsContext {
    TrackEventsContext {
        model_slug,
        thread_id,
        turn_id,
        product_client_id,
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnSubmissionType {
    Default,
    Queued,
}

#[derive(Clone)]
pub struct TurnResolvedConfigFact {
    pub turn_id: String,
    pub thread_id: String,
    pub num_input_images: usize,
    pub submission_type: Option<TurnSubmissionType>,
    pub session_source: SessionSource,
    pub model: String,
    pub model_provider: String,
    pub permission_profile: PermissionProfile,
    pub permission_profile_cwd: PathBuf,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_summary: Option<ReasoningSummary>,
    pub service_tier: Option<ServiceTier>,
    pub approval_policy: AskForApproval,
    pub sandbox_network_access: bool,
    pub personality: Option<Personality>,
    pub workspace_kind: Option<String>,
    pub is_first_turn: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadInitializationMode {
    New,
    Forked,
    Resumed,
}

#[derive(Clone)]
pub struct TurnTokenUsageFact {
    pub turn_id: String,
    pub thread_id: String,
    pub token_usage: TokenUsage,
}

pub use codex_turn_timing::TurnProfile;

#[derive(Clone)]
pub struct TurnProfileFact {
    pub turn_id: String,
    pub profile: TurnProfile,
    pub timing: Option<TurnTiming>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnDeliveryStatus {
    NotTargeted,
    Filtered,
    Success,
    Failure,
    Timeout,
    ShutdownCancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TurnDeliveryFact {
    pub thread_id: String,
    pub turn_id: String,
    pub target_count: u32,
    pub success_count: u32,
    pub filtered_count: u32,
    pub failure_count: u32,
    pub timeout_count: u32,
    pub shutdown_cancelled_count: u32,
    pub origin_target_present: bool,
    pub origin_delivery_status: TurnDeliveryStatus,
    pub origin_successful_elapsed_ms: Option<u64>,
    pub first_successful_elapsed_ms: Option<u64>,
    pub last_successful_elapsed_ms: Option<u64>,
    pub first_post_core_delivery_latency_ms: Option<u64>,
    pub last_post_core_delivery_latency_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Failed,
    Interrupted,
}

#[derive(Clone)]
pub struct SubAgentThreadStartedInput {
    pub session_id: String,
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub forked_from_thread_id: Option<String>,
    pub product_client_id: String,
    pub client_name: String,
    pub client_version: String,
    pub model: String,
    pub subagent_source: SubAgentSource,
    pub created_at: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TurnRequestFact {
    Start { thread_id: String, num_input_images: usize },
    Steer { thread_id: String, expected_turn_id: String, num_input_images: usize },
}

pub(crate) enum AnalyticsFact {
    AuthBound { epoch: u64, fact: Box<AnalyticsFact> },
    ConnectionClosed {
        connection_id: u64,
    },
    Initialize {
        connection_id: u64,
        params: InitializeParams,
        product_client_id: String,
        runtime: CodexRuntimeMetadata,
        rpc_transport: AppServerRpcTransport,
    },
    TurnRequest {
        connection_id: u64,
        request_id: RequestId,
        request: TurnRequestFact,
    },
    ClientResponse {
        connection_id: u64,
        request_id: RequestId,
        response: Box<ClientResponsePayload>,
        thread_originator: Option<String>,
    },
    ErrorResponse {
        connection_id: u64,
        request_id: RequestId,
        error_type: Option<AnalyticsJsonRpcError>,
    },
    ServerRequest {
        request_id: RequestId,
        review: Box<crate::reducer::PendingReviewState>,
    },
    ServerResponse {
        completed_at_ms: u64,
        response: Box<ServerResponse>,
    },
    EffectivePermissionsApprovalResponse {
        completed_at_ms: u64,
        request_id: RequestId,
        response: Box<RequestPermissionsResponse>,
    },
    ServerRequestAborted {
        completed_at_ms: u64,
        request_id: RequestId,
    },
    Notification(Box<AnalyticsNotification>),
    // Facts that do not naturally exist on the app-server protocol surface, or
    // would require non-trivial protocol reshaping on this branch.
    Custom(CustomAnalyticsFact),
}

pub(crate) enum AnalyticsNotification {
    TurnStarted { thread_id: String, turn_id: String, started_at: Option<i64> },
    TurnCompleted {
        thread_id: String,
        turn_id: String,
        status: codex_app_server_protocol_types::TurnStatus,
        error: Option<codex_app_server_protocol_types::CodexErrorInfo>,
        started_at: Option<i64>,
        completed_at: Option<i64>,
        duration_ms: Option<i64>,
        timing: Option<Box<TurnTiming>>,
        timing_completed_at_ms: Option<i64>,
    },
    ToolStarted {
        thread_id: String,
        turn_id: String,
        started_at_ms: i64,
        item: crate::reducer::AnalyticsToolItem,
    },
    ToolCompleted {
        thread_id: String,
        turn_id: String,
        completed_at_ms: i64,
        item: crate::reducer::AnalyticsToolItem,
    },
    SubAgentActivityCompleted { turn_id: String },
    TurnDiffUpdated {
        thread_id: String,
        turn_id: String,
        counts: crate::accepted_lines::AcceptedLineCounts,
    },
    Protocol(Box<ServerNotification>),
}

pub(crate) enum CustomAnalyticsFact {
    SubAgentThreadStarted(SubAgentThreadStartedInput),
    Compaction(Box<CodexCompactionEvent>),

    TurnResolvedConfig(Box<TurnResolvedConfigFact>),
    TurnTokenUsage(Box<TurnTokenUsageFact>),
    TurnProfile(Box<TurnProfileFact>),
    TurnDelivery(Box<TurnDeliveryFact>),
    TurnCodexError(Box<TurnCodexErrorFact>),
    HookRun(HookRunInput),
    PluginUsed(PluginUsedInput),
    PluginInstallRequested(PluginInstallRequestedInput),
    PluginStateChanged(PluginStateChangedInput),
    PluginInstallFailed(PluginInstallFailedInput),
}

pub(crate) struct HookRunInput {
    pub tracking: TrackEventsContext,
    pub hook: HookRunFact,
}

pub struct HookRunFact {
    pub event_name: HookEventName,
    pub hook_source: HookSource,
    pub status: HookRunStatus,
}
