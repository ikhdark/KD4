//! Declares the session modules and gives read access to Session's own fields.

use indexmap::IndexMap;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::agent::AgentControl;
use crate::agent::AgentStatus;
use crate::agent::agent_status_from_event;
use crate::attestation::AttestationProvider;
use crate::compact;
use crate::config::ManagedFeatures;
use crate::context::ContextualUserFragment;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::exec_policy::ExecPolicyManager;
use crate::session::step_context::StepContext;
use crate::turn_metadata::TurnMetadataState;
use crate::turn_timing::now_unix_timestamp_ms;
use async_channel::Sender;
use chrono::Local;
use chrono::Utc;
use codex_analytics::AnalyticsEventsClient;
use codex_context_fragments::ModelContextBudget;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::PromptSlot;
use codex_features::FEATURES;
use codex_features::Feature;
use codex_features::unstable_features_warning_event;
use codex_hooks::Hooks;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpRuntimeContext;
use codex_models_manager::manager::SharedModelsManager;
use codex_otel::current_span_trace_id;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::approvals::NetworkPolicyAmendment;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::ContextFragmentDigest;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::TurnContextNetworkItem;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::protocol::WorldStateItem;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_rmcp_client::ElicitationResponse;
use codex_rollout::state_integration;
use codex_terminal_detection::user_agent;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::LiveThread;
use codex_thread_store::LiveThreadInitGuard;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::ThreadPersistenceMetadata;
use codex_utils_path_uri::PathUri;
use futures::prelude::*;
use futures::stream::FuturesOrdered;
use rmcp::model::RequestId;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use toml::Value as TomlValue;
use tracing::Instrument;
use tracing::debug;
use tracing::error;
use tracing::info_span;
use tracing::instrument;
use tracing::warn;
use uuid::Uuid;

use crate::client::ModelClient;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::config::Constrained;
use crate::config::ConstraintResult;
use crate::config::PermissionProfileState;
use crate::context_manager::ContextManager;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_model_provider_info::OPENAI_PROVIDER_NAME;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

mod agent_delivery;
mod approvals;
pub(crate) mod candidate_review;
mod context_contributors;
mod context_projection;
mod context_update;
mod conversation_history;
mod delegation_coverage;
pub(crate) use delegation_coverage::PendingDelegation;
mod event_delivery;
pub(crate) mod history_replacement;
mod item_events;
mod rollout_persistence;
mod settings;
mod spawn;
mod startup_history;
mod submission_admission;
mod terminal_dispatch;
mod tool_artifacts;
mod tool_history_evidence;
mod input_artifacts;
mod user_input;
mod user_interaction;
mod config_lock;
pub(crate) mod context_window;
mod handlers;
mod init_error;
mod inject;
mod input_queue;
mod mailbox_storage;
mod mcp;
mod mcp_runtime;
mod model_usage;
pub(crate) mod multi_agents;
pub(crate) mod paired_lifecycle;
pub(crate) mod resume_inventory;
mod rollout_reconstruction;
#[allow(clippy::module_inception)]
pub(crate) mod session;
pub(crate) mod step_context;
pub(crate) mod workflow_checkpoint;
pub(crate) mod turn;
pub(crate) mod turn_context;
pub(crate) mod turn_execution;
mod input_receipts;
mod world_state;
mod turn_failure;
mod service_tier;
mod codex_handle;
mod durable_commit_custody;
mod subagent_start_analytics;
mod hooks_for_config;
mod tool_history_startup;
mod compaction_pins;
mod context_sources;
mod response_diagnostics;
mod rate_limits;
mod user_message;
mod dynamic_tool_events;
mod received_agent_mail;
mod worker_progress;
pub(crate) use self::approvals::PendingApproval;
pub(crate) use self::context_update::PreparedContextUpdate;
pub(crate) use self::item_events::BackgroundCommandAppendReceipt;
use crate::session::hooks_for_config::build_hooks_for_config;
pub(crate) use crate::session::subagent_start_analytics::emit_subagent_session_started;
use self::startup_history::StartupRolloutFacts;
use self::startup_history::thread_title_from_thread_store;
pub(crate) use self::submission_admission::MailboxAdmission;
pub(crate) use self::submission_admission::ManualCompactAdmission;
pub(crate) use self::submission_admission::QueuedSubmission;
use self::submission_admission::is_submission_control;
pub use self::user_input::SteerInputError;
use self::config_lock::export_config_lock_if_configured;
use self::config_lock::validate_config_lock_if_configured;
use self::handlers::submission_loop;
pub(crate) use self::input_queue::InFlightTurnInput;
pub(crate) use self::input_queue::InputQueue;
pub(crate) use self::input_queue::InputQueueActivity;
pub(crate) use self::input_queue::TurnInput;
pub(crate) use self::input_queue::TurnInputQueue;
use self::input_receipts::UserInputIdentity;
pub(crate) use self::mcp_runtime::McpManagerLifecycle;
pub use self::mcp_runtime::McpRuntimeSnapshot;
pub(crate) use self::rollout_reconstruction::is_plan_reconstruction_notice;
pub(crate) use self::rollout_reconstruction::is_unified_exec_resume_invalidation;
pub(crate) use self::session::Session;
use self::session::SessionConfiguration;
pub(crate) use self::session::SessionSettingsUpdate;
use self::turn_context::TurnContext;
pub use codex_handle::Codex;
pub use codex_handle::CodexSpawnOk;
pub(crate) use codex_handle::SessionLoopTermination;
pub(crate) use codex_handle::ShutdownObservation;
pub(crate) use codex_handle::session_loop_termination_from_handle;
pub(crate) use durable_commit_custody::DurableHistoryCommitInFlight;
pub(crate) use service_tier::get_service_tier;
pub(crate) use settings::ThreadSettingsUpdateError;
pub(crate) use spawn::CodexSpawnArgs;
use context_projection::InitialContextBuild;
use service_tier::unsupported_service_tier_warning;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(super) const EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn active_turn_has_other_id(active: &crate::state::ActiveTurn, turn_id: &str) -> bool {
    active
        .terminal
        .as_ref()
        .map(|terminal| terminal.turn_id())
        .or_else(|| {
            active
                .task
                .as_ref()
                .map(|task| task.turn_context.sub_id.as_str())
        })
        .is_some_and(|active_id| active_id != turn_id)
}

/// Notes from the previous real user turn.
///
/// Conceptually this is the same role that `previous_model` used to fill, but
/// it can carry other prior-turn settings that matter when constructing
/// sensible state-change diffs or full-context reinjection, such as model
/// switches or compaction compatibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviousTurnSettings {
    pub(crate) model: String,
    pub(crate) comp_hash: Option<String>,
}

use crate::mcp::McpManager;
use self::init_error::map_session_init_error;
use crate::session_startup_prewarm::SessionStartupPrewarmHandle;
use crate::session_startup_prewarm::SessionStartupTransportHandle;
use crate::shell;
use crate::state::AutoCompactWindowIds;
use crate::state::AutoCompactWindowSnapshot;
use crate::state::ContextBaselineCandidate;
use crate::state::SessionServices;
use crate::state::SessionState;
use crate::tools::sandboxing::ApprovalStore;
use crate::turn_timing::InteractiveWaitKind;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::record_turn_ttfm_metric;
use crate::unified_exec::UnifiedExecProcessManager;
use codex_core_plugins::PluginsManager;
use codex_mcp::McpConfig;
use codex_otel::SessionTelemetry;
use codex_otel::THREAD_STARTED_METRIC;
use codex_protocol::ResponseItemId;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InitialHistory;
use crate::mcp::PendingMcpRefresh as McpServerRefreshConfig;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::Submission;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(crate) const INITIAL_SUBMIT_ID: &str = "";
pub(crate) const SUBMISSION_CHANNEL_CAPACITY: usize = 512;

impl Session {

    /// Builds the `x-codex-beta-features` header value for this session.
    ///
    /// `ModelClient` is session-scoped and intentionally does not depend on the full `Config`, so
    /// we precompute the comma-separated list of enabled experimental feature keys at session
    /// creation time and thread it into the client.
    fn build_model_client_beta_features_header(config: &Config) -> Option<String> {
        let beta_features_header = FEATURES
            .iter()
            .filter_map(|spec| {
                let advertise_in_model_client_header =
                    spec.stage.experimental_menu_description().is_some();
                if advertise_in_model_client_header && config.features.enabled(spec.id) {
                    Some(spec.key)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(",");

        if beta_features_header.is_empty() {
            None
        } else {
            Some(beta_features_header)
        }
    }



    pub(crate) async fn codex_home(&self) -> AbsolutePathBuf {
        let state = self.state.lock().await;
        state.session_configuration.codex_home().clone()
    }

    pub(crate) fn subscribe_elicitation_pause_state(&self) -> watch::Receiver<bool> {
        self.services.elicitations.subscribe()
    }

    pub(crate) fn get_tx_event(&self) -> Sender<Event> {
        self.tx_event.clone()
    }

    pub(crate) fn state_db(&self) -> Option<state_integration::StateDbHandle> {
        self.services.state_db.clone()
    }

    pub(crate) fn live_thread(&self) -> &LiveThread {
        &self.services.live_thread
    }

    fn next_internal_sub_id(&self) -> String {
        let id = self
            .next_internal_sub_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("auto-compact-{id}")
    }

    pub(crate) async fn get_base_instructions(&self) -> BaseInstructions {
        let state = self.state.lock().await;
        BaseInstructions {
            text: state.session_configuration.base_instructions.clone(),
        }
    }

    async fn previous_turn_settings(&self) -> Option<PreviousTurnSettings> {
        let state = self.state.lock().await;
        state.previous_turn_settings()
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(crate) async fn set_previous_turn_settings(
        &self,
        previous_turn_settings: Option<PreviousTurnSettings>,
    ) {
        let mut state = self.state.lock().await;
        state.set_previous_turn_settings(previous_turn_settings);
    }

    pub(crate) async fn set_session_startup_prewarm(
        &self,
        startup_prewarm: SessionStartupPrewarmHandle,
    ) {
        let mut state = self.state.lock().await;
        state.set_session_startup_prewarm(startup_prewarm);
    }

    pub(crate) async fn take_session_startup_prewarm(&self) -> Option<SessionStartupPrewarmHandle> {
        let mut state = self.state.lock().await;
        state.take_session_startup_prewarm()
    }

    pub(crate) async fn set_session_startup_transport(
        &self,
        startup_transport: SessionStartupTransportHandle,
    ) {
        let mut state = self.state.lock().await;
        state.set_session_startup_transport(startup_transport);
    }

    pub(crate) async fn take_session_startup_transport(
        &self,
    ) -> Option<SessionStartupTransportHandle> {
        let mut state = self.state.lock().await;
        state.take_session_startup_transport()
    }

    pub fn enabled(&self, feature: Feature) -> bool {
        self.features.enabled(feature)
    }

    pub(crate) async fn clone_history(&self) -> ContextManager {
        self.state.lock().await.clone_history()
    }

    pub(crate) async fn tool_history_recovery_context(&self, artifact_id: &str) -> serde_json::Value {
        let state = self.state.lock().await;
        state.history.tool_history_state_ref()
            .retirement_recovery_context(artifact_id, state.history.raw_items())
    }

    pub(crate) async fn reserved_tool_call_ids(&self) -> std::collections::HashSet<String> {
        self.state.lock().await.history.reserved_tool_call_ids()
    }

    pub(crate) async fn dedupe_existing_developer_contexts(
        &self,
        candidates: Vec<ResponseItem>,
    ) -> Vec<ResponseItem> {
        let state = self.state.lock().await;
        crate::hook_runtime::dedupe_existing_developer_contexts(
            state.history.raw_items(),
            candidates,
        )
    }

    pub(crate) fn hooks(&self) -> Arc<Hooks> {
        self.services.hooks.load_full()
    }

    /// Session-scoped attachments shared by tools and extensions.
    pub(crate) fn session_extension_data(&self) -> &codex_extension_api::ExtensionData {
        &self.services.session_extension_data
    }

    pub(crate) async fn current_rollout_path(&self) -> anyhow::Result<PathBuf> {
        self.live_thread().local_rollout_path().await.map_err(Into::into)
    }

    pub(crate) async fn hook_transcript_path(&self) -> Option<PathBuf> {
        self.ensure_rollout_materialized().await;
        match self.current_rollout_path().await {
            Ok(path) => Some(path),
            Err(err) => {
                warn!("{err}");
                None
            }
        }
    }

    pub(crate) async fn take_pending_session_start_source(
        &self,
    ) -> Option<codex_hooks::SessionStartSource> {
        let mut state = self.state.lock().await;
        state.take_pending_session_start_source()
    }
}

// Explicit opt-in is needed even when a log database enables INFO globally.
pub(crate) fn plugin_refresh_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("CODEX_PLUGIN_REFRESH_TRACE")
        .is_some_and(|value| value == "1"))
}
