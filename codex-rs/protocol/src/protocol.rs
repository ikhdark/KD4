//! Defines the protocol for a Codex session between a client and an agent.
//!
//! Uses a SQ (Submission Queue) / EQ (Event Queue) pattern to asynchronously communicate
//! between user and agent.

use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use strum_macros::Display;
use ts_rs::TS;

use crate::approvals::ElicitationRequestEvent;
use crate::plan_tool::UpdatePlanArgs;
use crate::request_permissions::RequestPermissionsEvent;

mod agent_status;
mod context_markers;
mod error_events;
mod item_events;
mod model_notices;
mod notices;
mod product;
mod rollout;
mod session;
mod submission;
mod tool_events;
mod turn;
mod usage;

pub use rollout::{
    AcceptedAttemptProvenance, CURRENT_ROLLOUT_FORMAT_VERSION, CompactedItem, CompactionOperation,
    CompactionProvenance, CompactionSummarySource, CompactionTurnRange, ContextFragmentDigest,
    ReasoningGenerationItem, RolloutItem, RolloutLine, SamplingBoundaryItem,
    SamplingTimingCheckpoint, SessionDiagnosticsItem, ToolManifestDeltaEntry,
    ToolManifestDeltaRemoval, ToolManifestItem, TruncationPolicy, TurnContextItem,
    TurnContextNetworkItem, TurnContextProvenance, ValidationAttempt, WorldStateItem,
};
pub use session::{
    DiagnosticOrigin, DiagnosticOrigins, GitInfo, GitSha, InitialHistory, ResumedHistory,
    SessionBuildInfo, SessionConfiguredEvent, SessionContextWindow, SessionMeta, SessionMetaLine,
    SessionSource, SessionTokenMeasurement, SubAgentSource, ThreadSource,
};
pub use submission::{
    AdditionalContextEntry, AdditionalContextKind, AgentProgressSnapshot, AskForApproval,
    GranularApprovalConfig, InterAgentCommunication, Op, SortDirection,
    Submission, ThreadRelationFilter, ThreadSettingsAppliedEvent, ThreadSettingsOverrides,
    ThreadSettingsSnapshot, ThreadSortKey, W3cTraceContext,
};
pub use tool_events::{
    Chunk, ExecCommandOutputDeltaEvent, ExecCommandSource, ExecCommandStatus, ExecOutputStream,
    FileChange, HookCompletedEvent, HookEventName, HookExecutionMode, HookHandlerType,
    HookOutputEntry, HookOutputEntryKind, HookRunStatus, HookRunSummary, HookScope, HookSource,
    HookStartedEvent, HookTrustStatus, McpInvocation, McpStartupCompleteEvent, McpStartupFailure,
    McpStartupStatus, McpStartupUpdateEvent, McpToolCallProgressEvent, PatchApplyStatus,
    PatchApplyUpdatedEvent, ReviewCodeLocation, ReviewDecision, ReviewFinding, ReviewLineRange,
    ReviewOutputEvent, ReviewTarget, TerminalInteractionEvent, TurnDiffEvent,
    new_mcp_startup_attempt_id,
};
pub use turn::{
    AcceptedFinalMessage, AcceptedFinalMessageOrigin, HarnessPhase, SurfacedToolResult,
    TurnAbortReason, TurnAbortedEvent, TurnCompleteEvent, TurnCompletionAssessment,
    TurnExecutionStopCause, TurnFinalAnswer, TurnFinalRenderAck, TurnFinalTail,
    TurnPhaseChangedEvent, TurnRequiredEvidenceFrontier, TurnStartedEvent, TurnTaskDisposition,
    TurnValidationUncertainty,
};
pub use usage::{
    CreditsSnapshot, FinalOutput, RateLimitReachedType, RateLimitSnapshot, RateLimitWindow,
    SamplingAttemptUsageReceipt, SpendControlLimitSnapshot, TokenCountEvent, TokenUsage,
    TokenUsageCoverage, TokenUsageInfo, TokenUsageIntervalCoverage,
};
pub use agent_status::AgentStatus;
pub use agent_status::CollabAgentRef;
pub use agent_status::SubAgentActivityKind;
pub use context_markers::APPS_INSTRUCTIONS_CLOSE_TAG;
pub use context_markers::APPS_INSTRUCTIONS_OPEN_TAG;
pub use context_markers::ENVIRONMENT_CONTEXT_CLOSE_TAG;
pub use context_markers::ENVIRONMENT_CONTEXT_OPEN_TAG;
pub use context_markers::MULTI_AGENT_MODE_CLOSE_TAG;
pub use context_markers::MULTI_AGENT_MODE_OPEN_TAG;
pub use context_markers::PLUGINS_INSTRUCTIONS_CLOSE_TAG;
pub use context_markers::PLUGINS_INSTRUCTIONS_OPEN_TAG;
pub use context_markers::USER_MESSAGE_BEGIN;
pub use context_markers::strip_user_message_prefix;
pub use error_events::CodexErrorInfo;
pub use error_events::ErrorEvent;
pub use error_events::NonSteerableTurnKind;
pub use error_events::StreamErrorEvent;
pub use item_events::AgentMessageContentDeltaEvent;
pub use item_events::AgentReasoningSectionBreakEvent;
pub use item_events::ItemCompletedEvent;
pub use item_events::ItemStartedEvent;
pub use item_events::RawResponseItemEvent;
pub use item_events::ReasoningContentDeltaEvent;
pub use item_events::ReasoningRawContentDeltaEvent;
pub use model_notices::ModelRerouteEvent;
pub use model_notices::ModelRerouteReason;
pub use model_notices::ModelVerification;
pub use model_notices::ModelVerificationEvent;
pub use model_notices::SafetyBufferingEvent;
pub use model_notices::TurnModerationMetadataEvent;
pub use notices::DeprecationNoticeEvent;
pub use notices::WarningEvent;
pub use product::Product;

fn deserialize_present_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn deserialize_native_cwd<'de, D>(deserializer: D) -> Result<AbsolutePathBuf, D::Error>
where
    D: Deserializer<'de>,
{
    let path = PathBuf::deserialize(deserializer)?;
    // Persisted cwd is never relative to a reader's config or working directory.
    AbsolutePathBuf::from_absolute_path(path).map_err(serde::de::Error::custom)
}

pub use crate::approvals::ApplyPatchApprovalRequestEvent;
pub use crate::approvals::ElicitationAction;
pub use crate::approvals::ExecApprovalRequestEvent;
pub use crate::approvals::ExecPolicyAmendment;
pub use crate::approvals::NetworkApprovalContext;
pub use crate::approvals::NetworkApprovalProtocol;
pub use crate::approvals::NetworkPolicyAmendment;
pub use crate::approvals::NetworkPolicyRuleAction;
pub use crate::permissions::FileSystemAccessMode;
pub use crate::permissions::FileSystemPath;
pub use crate::permissions::FileSystemSandboxEntry;
pub use crate::permissions::FileSystemSandboxKind;
pub use crate::permissions::FileSystemSandboxPolicy;
pub use crate::permissions::FileSystemSpecialPath;
pub use crate::permissions::NetworkSandboxPolicy;
pub use crate::permissions::legacy::NetworkAccess;
pub use crate::permissions::legacy::SandboxPolicy;
pub use crate::permissions::legacy::WritableRoot;
pub use crate::request_permissions::RequestPermissionsArgs;
pub use crate::request_user_input::RequestUserInputEvent;
pub use crate::timing::profile::DeterministicContinuationClass;
pub use crate::timing::profile::DeterministicContinuationHostAction;
pub use crate::timing::profile::NextSampleBlockReason;
pub use crate::timing::profile::SamplingGenerationId;
pub use crate::timing::profile::ToolExecutionId;
pub use crate::timing::profile::ToolLifecycleBoundary;
pub use crate::timing::profile::ToolLifecycleContext;
pub use crate::timing::profile::ToolLifecycleTimerWait;
pub use crate::timing::profile::ToolLifecycleWakeReason;
pub use crate::timing::profile::TurnTiming;
pub use crate::timing::profile::TurnTimingAttemptKind;
pub use crate::timing::profile::TurnTimingAttemptKindCounts;
pub use crate::timing::profile::TurnTimingCounters;
pub use crate::timing::profile::TurnTimingDeterministicContinuationReceipt;
pub use crate::timing::profile::TurnTimingDiagnosticLatencyAggregate;
pub use crate::timing::profile::TurnTimingDiagnosticTokenAggregate;
pub use crate::timing::profile::TurnTimingExclusive;
pub use crate::timing::profile::TurnTimingGenerationDisposition;
pub use crate::timing::profile::TurnTimingGenerationDispositionCounts;
pub use crate::timing::profile::TurnTimingGenerationPurpose;
pub use crate::timing::profile::TurnTimingGenerationPurposeAggregate;
pub use crate::timing::profile::TurnTimingGenerationPurposeCounts;
pub use crate::timing::profile::TurnTimingGenerationReason;
pub use crate::timing::profile::TurnTimingGenerationReasonCounts;
pub use crate::timing::profile::TurnTimingLocal;
pub use crate::timing::profile::TurnTimingMilestones;
pub use crate::timing::profile::TurnTimingModelRequest;
pub use crate::timing::profile::TurnTimingPreFirstModelOutput;
pub use crate::timing::profile::TurnTimingProgressKind;
pub use crate::timing::profile::TurnTimingProviderTokenUsage;
pub use crate::timing::profile::TurnTimingRequestDiagnosticsStatus;
pub use crate::timing::profile::TurnTimingRequestTokenCategories;
pub use crate::timing::profile::TurnTimingTokenCategoryBasis;
pub use crate::timing::profile::TurnTimingToolCall;
pub use crate::timing::profile::TurnTimingToolCallIdentity;
pub use crate::timing::profile::TurnTimingToolCallSource;
pub use crate::timing::profile::TurnTimingToolClosure;
pub use crate::timing::profile::TurnTimingToolDurationsNs;
pub use crate::timing::profile::TurnTimingToolLifecycleEvent;
pub use crate::timing::profile::TurnTimingUnions;

/// Event Queue Entry - events from agent
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Event {
    /// Submission `id` that this event is correlated with.
    pub id: String,
    /// Payload
    pub msg: EventMsg,
}

#[derive(Debug, Clone, Deserialize, Serialize, Display, JsonSchema, TS)]
// This public wire enum has hundreds of construction and match sites. Boxing
// TurnComplete would be an API-wide migration for a layout-only optimization.
#[allow(clippy::large_enum_variant)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type")]
#[strum(serialize_all = "snake_case")]
pub enum EventMsg {
    /// Error while executing a submission
    Error(ErrorEvent),

    /// Warning issued while processing a submission. Unlike `Error`, this
    /// indicates the turn continued but the user should still be notified.
    Warning(WarningEvent),

    /// Model routing changed from the requested model to a different model.
    ModelReroute(ModelRerouteEvent),

    /// Backend recommends additional account verification for this turn.
    ModelVerification(ModelVerificationEvent),

    /// Backend moderation metadata intended for first-party turn presentation.
    TurnModerationMetadata(TurnModerationMetadataEvent),

    /// Backend indicates that response output is waiting on a safety review.
    SafetyBuffering(SafetyBufferingEvent),

    /// Conversation history was rolled back by dropping the last N user turns.
    ThreadRolledBack(ThreadRolledBackEvent),

    /// Agent has started a turn.
    #[serde(rename = "task_started")]
    TurnStarted(TurnStartedEvent),

    /// Current owner-authored harness waits; transient, never reconstructed from timing.
    TurnPhaseChanged(TurnPhaseChangedEvent),

    /// Persistent thread-settings overrides from the correlated submission have
    /// been applied to the session configuration.
    ThreadSettingsApplied(ThreadSettingsAppliedEvent),

    /// Agent has completed all actions.
    #[serde(rename = "task_complete")]
    TurnComplete(TurnCompleteEvent),

    /// Closes imported historical context without asserting source completion.
    /// Completion timestamps, errors, and native execution timings are absent.
    ImportedTurnClosed(TurnCompleteEvent),

    /// Usage update for the current session, including totals and last turn.
    /// Optional means unknown — UIs should not display when `None`.
    TokenCount(TokenCountEvent),

    /// Signaled when the model begins a new reasoning summary section (e.g., a new titled block).
    AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent),

    /// Ack the client's configure message.
    SessionConfigured(SessionConfiguredEvent),

    /// Incremental MCP startup progress updates.
    McpStartupUpdate(McpStartupUpdateEvent),

    /// Aggregate MCP startup completion summary.
    McpStartupComplete(McpStartupCompleteEvent),

    McpToolCallProgress(McpToolCallProgressEvent),

    /// Incremental chunk of output from a running command.
    ExecCommandOutputDelta(ExecCommandOutputDeltaEvent),

    /// Terminal interaction for an in-progress command (stdin sent and stdout observed).
    TerminalInteraction(TerminalInteractionEvent),

    ExecApprovalRequest(ExecApprovalRequestEvent),

    RequestPermissions(RequestPermissionsEvent),

    RequestUserInput(RequestUserInputEvent),

    ElicitationRequest(ElicitationRequestEvent),

    ApplyPatchApprovalRequest(ApplyPatchApprovalRequestEvent),

    /// Notification advising the user that something they are using has been
    /// deprecated and should be phased out.
    DeprecationNotice(DeprecationNoticeEvent),

    /// Notification that a model stream experienced an error or disconnect
    /// and the system is handling it (e.g., retrying with backoff).
    StreamError(StreamErrorEvent),

    /// Latest model-generated structured changes for an `apply_patch` call.
    PatchApplyUpdated(PatchApplyUpdatedEvent),

    TurnDiff(TurnDiffEvent),

    PlanUpdate(UpdatePlanArgs),

    TurnAborted(TurnAbortedEvent),

    /// Notification that the agent is shutting down.
    ShutdownComplete,

    RawResponseItem(RawResponseItemEvent),

    ItemStarted(ItemStartedEvent),
    ItemCompleted(ItemCompletedEvent),
    HookStarted(HookStartedEvent),
    HookCompleted(HookCompletedEvent),

    AgentMessageContentDelta(AgentMessageContentDeltaEvent),
    ReasoningContentDelta(ReasoningContentDeltaEvent),
    ReasoningRawContentDelta(ReasoningRawContentDeltaEvent),
}

// Individual event payload types matching each `EventMsg` variant.

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct ThreadRolledBackEvent {
    /// Number of user turns that were removed from context.
    pub num_turns: u32,
}
