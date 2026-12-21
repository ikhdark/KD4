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
use std::time::SystemTime;

use crate::agent::AgentControl;
use crate::agent::AgentStatus;
use crate::agent::agent_status_from_event;
use crate::attestation::AttestationProvider;
use crate::compact;
use crate::config::ManagedFeatures;
use crate::context::ApprovalPromptContext;
use crate::context::ContextualUserFragment;
use crate::context::PermissionsInstructions;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::exec_policy::ExecPolicyManager;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::skills::load_skills_snapshot;
use crate::turn_metadata::TurnMetadataState;
use crate::turn_timing::now_unix_timestamp_ms;
use async_channel::Receiver;
use async_channel::Sender;
use chrono::Local;
use chrono::Utc;
use codex_analytics::AnalyticsEventsClient;
use codex_context_fragments::ModelContextBudget;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::LoadedUserInstructions;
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
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::EnteredReviewModeItem;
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
use codex_protocol::protocol::ThreadSource;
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
use futures::future::BoxFuture;
use futures::future::Shared;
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

pub(crate) struct DurableHistoryCommitInFlight {
    session: Arc<Session>,
}

impl DurableHistoryCommitInFlight {
    pub(crate) fn begin(session: &Arc<Session>) -> Self {
        session
            .durable_history_commits_in_flight
            .fetch_add(1, Ordering::AcqRel);
        Self {
            session: Arc::clone(session),
        }
    }
}

impl Drop for DurableHistoryCommitInFlight {
    fn drop(&mut self) {
        self.session
            .durable_history_commits_in_flight
            .fetch_sub(1, Ordering::AcqRel);
        self.session
            .durable_history_commits_changed
            .notify_waiters();
    }
}
use toml::Value as TomlValue;
use tracing::Instrument;
use tracing::debug;
use tracing::error;
use tracing::info;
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
use codex_config::types::McpServerConfig;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_model_provider_info::OPENAI_PROVIDER_NAME;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

mod agent_delivery;
mod approvals;
mod context_contributors;
mod context_projection;
mod context_update;
mod conversation_history;
mod delegation_coverage;
mod event_delivery;
mod history_replacement;
mod item_events;
mod rollout_persistence;
mod settings;
mod spawn;
mod startup_history;
mod submission_admission;
mod terminal_dispatch;
mod tool_artifacts;
mod tool_history_evidence;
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
mod review;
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
pub(crate) use self::approvals::PendingApproval;
pub(crate) use self::context_update::PreparedContextUpdate;
pub(crate) use self::item_events::BackgroundCommandAppendReceipt;
use self::settings::build_hooks_for_config;
pub(crate) use self::spawn::emit_subagent_session_started;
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
use self::review::spawn_review_thread;
pub(crate) use self::rollout_reconstruction::is_plan_reconstruction_notice;
pub(crate) use self::rollout_reconstruction::is_unified_exec_resume_invalidation;
use self::session::AppServerClientMetadata;
pub(crate) use self::session::Session;
use self::session::SessionConfiguration;
pub(crate) use self::session::SessionSettingsUpdate;
use self::turn_context::TurnContext;
use self::turn_context::TurnSkillsContext;

pub(super) const EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT: Duration = Duration::from_secs(5);

struct InitialContextBuild {
    full_context_required: bool,
    items: Vec<ResponseItem>,
    turn_context_items: Vec<ResponseItem>,
    world_state_snapshot: WorldStateSnapshot,
    fragment_digests: Vec<ContextFragmentDigest>,
}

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

use crate::SkillsService;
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
use crate::tasks::ReviewTask;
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
use codex_protocol::protocol::McpServerRefreshConfig;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::Submission;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;

/// The high-level interface to the Codex system.
/// It operates as a queue pair where you send submissions and receive events.
pub struct Codex {
    pub(crate) tx_sub: Sender<QueuedSubmission>,
    pub(crate) rx_event: Receiver<Event>,
    // Last known status of the agent.
    pub(crate) agent_status: watch::Receiver<AgentStatus>,
    pub(crate) session: Arc<Session>,
    // Shared future for the background submission loop completion so multiple
    // callers can wait for shutdown.
    pub(crate) session_loop_termination: SessionLoopTermination,
}

pub(crate) type SessionLoopTermination = Shared<BoxFuture<'static, Result<(), &'static str>>>;

/// Reports the loop's bounded shutdown observation, not proof of retirement.
/// A deadline is superseded by a positive receipt; a real failure is not.
#[derive(Clone)]
pub(crate) enum ShutdownObservation {
    Complete,
    Pending(&'static str),
    Failed(String),
}

/// Wrapper returned by [`Codex::spawn`] containing the spawned [`Codex`] and
/// the unique session id.
pub struct CodexSpawnOk {
    pub codex: Codex,
    pub thread_id: ThreadId,
}

pub(crate) struct CodexSpawnArgs {
    pub(crate) config: Config,
    pub(crate) user_instructions: LoadedUserInstructions,
    pub(crate) installation_id: String,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) models_manager: SharedModelsManager,
    pub(crate) environment_manager: Arc<EnvironmentManager>,
    pub(crate) skills_service: Arc<SkillsService>,
    pub(crate) plugins_manager: Arc<PluginsManager>,
    pub(crate) mcp_manager: Arc<McpManager>,
    pub(crate) code_mode_session_provider: Arc<dyn codex_code_mode::CodeModeSessionProvider>,
    pub(crate) extensions: Arc<codex_extension_api::ExtensionRegistry<crate::config::Config>>,
    pub(crate) conversation_history: InitialHistory,
    pub(crate) session_source: SessionSource,
    pub(crate) forked_from_thread_id: Option<ThreadId>,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) originator: String,
    pub(crate) agent_control: AgentControl,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) metrics_service_name: Option<String>,
    pub(crate) inherited_exec_policy: Option<Arc<ExecPolicyManager>>,
    pub(crate) inherited_environments: Option<TurnEnvironmentSnapshot>,
    pub(crate) parent_trace: Option<W3cTraceContext>,
    pub(crate) thread_extension_init: ExtensionDataInit,
    pub(crate) supports_openai_form_elicitation: bool,
    pub(crate) analytics_events_client: Option<AnalyticsEventsClient>,
    pub(crate) thread_store: Arc<LocalThreadStore>,
    pub(crate) attestation_provider: Option<Arc<dyn AttestationProvider>>,
}

pub(crate) const INITIAL_SUBMIT_ID: &str = "";
pub(crate) const SUBMISSION_CHANNEL_CAPACITY: usize = 512;

impl Codex {
    pub(crate) async fn request_shutdown(&self) -> CodexResult<()> {
        match self.submit(Op::Shutdown).await {
            Ok(_) => {}
            Err(CodexErr::InternalAgentDied) => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    pub(crate) fn submission_loop_termination(&self) -> SessionLoopTermination {
        self.session.submission_loop_termination.get()
            .unwrap_or_else(|| unreachable!("published Codex has a submission loop"))
            .clone()
    }

    pub async fn shutdown_and_wait(&self) -> CodexResult<()> {
        self.request_shutdown().await?;
        self.submission_loop_termination()
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        self.observe_retirement()
    }

    /// Rollback may discard storage, so retain the old terminal drain
    /// boundary even when the direct observation already expired.
    pub(crate) async fn shutdown_and_wait_for_terminals(&self) -> CodexResult<()> {
        self.request_shutdown().await?;
        self.session_loop_termination.clone().await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        self.observe_retirement()
    }

    fn observe_retirement(&self) -> CodexResult<()> {
        self.session.check_retirement_durability().map_err(CodexErr::Fatal)?;
        let observation = self.session.shutdown_observation();
        if let Some(ShutdownObservation::Failed(error)) = &observation {
            return Err(CodexErr::Fatal(error.clone()));
        }
        match self.session.retirement_result() {
            Some(result) => result.map_err(CodexErr::Fatal),
            None => Err(CodexErr::Fatal(match observation {
                Some(ShutdownObservation::Pending(message)) => message.to_string(),
                _ => "session persistence shutdown was not confirmed".to_string(),
            })),
        }
    }

    pub async fn next_event(&self) -> CodexResult<Event> {
        if self.rx_event.is_closed() {
            self.tx_sub.close();
        }
        let event = self
            .rx_event
            .recv()
            .await
            .inspect_err(|_| { self.tx_sub.close(); })
            .map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(event)
    }

    /// The event queue's reason for closing this stream after a required
    /// event could not be delivered; `None` for shutdown or consumer close.
    pub(crate) fn delivery_incomplete_reason(&self) -> Option<&'static str> {
        codex_mcp::event_queue::delivery_incomplete(&self.session.tx_event)
            .map(codex_mcp::event_queue::DeliveryIncomplete::as_str)
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        client_user_message_id: Option<String>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        self.session
            .steer_input(
                input,
                additional_context,
                expected_turn_id,
                client_user_message_id,
                responsesapi_client_metadata,
            )
            .await
    }

    pub(crate) async fn set_app_server_client_info(
        &self,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        mcp_elicitations_auto_deny: bool,
    ) -> ConstraintResult<()> {
        self.session
            .update_settings(SessionSettingsUpdate {
                app_server_client_name,
                app_server_client_version,
                ..Default::default()
            })
            .await?;
        self.session
            .services
            .latest_mcp_runtime()
            .manager()
            .set_elicitations_auto_deny(mcp_elicitations_auto_deny);
        Ok(())
    }

    pub(crate) async fn agent_status(&self) -> AgentStatus {
        self.agent_status.borrow().clone()
    }

    pub(crate) async fn thread_config_snapshot(&self) -> ThreadConfigSnapshot {
        self.session.thread_config_snapshot().await
    }

    pub(crate) async fn instruction_sources(&self) -> Vec<PathUri> {
        self.session
            .services
            .agents_md_manager
            .get_loaded()
            .await
            .as_ref()
            .map_or_else(Vec::new, |instructions| instructions.sources().collect())
    }

    pub(crate) async fn thread_primary_environment_has_shell(&self) -> Option<bool> {
        self.session
            .services
            .turn_environments
            .snapshot()
            .await
            .primary()
            .map(|_| true)
    }

    pub(crate) fn state_db(&self) -> Option<state_integration::StateDbHandle> {
        self.session.state_db()
    }

    pub(crate) fn enabled(&self, feature: Feature) -> bool {
        self.session.enabled(feature)
    }
}

pub(crate) fn get_service_tier(
    configured_service_tier: Option<String>,
    fast_mode_enabled: bool,
    model_info: &ModelInfo,
) -> Option<String> {
    // Keep explicit Standard even with FastMode disabled. Keep Flex until
    // request preflight validates it rather than silently changing its route.
    if configured_service_tier.as_deref().is_some_and(|tier| {
        tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE || tier == ServiceTier::Flex.request_value()
    }) {
        return configured_service_tier;
    }
    if !fast_mode_enabled {
        return None;
    }
    configured_service_tier.filter(|service_tier| model_info.supports_service_tier(service_tier))
}

fn unsupported_service_tier_warning(
    configured_service_tier: Option<&str>,
    fast_mode_enabled: bool,
    model_info: &ModelInfo,
) -> Option<String> {
    let service_tier = configured_service_tier.filter(|service_tier| {
        *service_tier != SERVICE_TIER_DEFAULT_REQUEST_VALUE
            && *service_tier != ServiceTier::Flex.request_value()
    })?;
    if !fast_mode_enabled {
        return Some(format!(
            "Configured service tier `{service_tier}` will be omitted from requests because FastMode is disabled (`features.fast_mode = false`)."
        ));
    }
    if model_info.supports_service_tier(service_tier) {
        return None;
    }
    Some(format!(
        "Configured service tier `{service_tier}` is not advertised as supported for model `{}` and will be omitted from requests.",
        model_info.slug
    ))
}

pub(crate) fn session_loop_termination_from_handle(
    handle: JoinHandle<()>,
) -> SessionLoopTermination {
    async move {
        match handle.await {
            Ok(()) => Ok(()),
            Err(err) => {
                error!(%err, "session loop terminated unexpectedly");
                Err(if err.is_panic() {
                    "session loop panicked before orderly shutdown"
                } else {
                    "session loop was cancelled before orderly shutdown"
                })
            }
        }
    }
    .boxed()
    .shared()
}

/// Coverage rows this session opened for a known assignment and has not closed.
/// In-memory only: after a restart the rows stay open for the parent as before.
#[derive(Default)]
pub(crate) struct DelegationDispatches(std::sync::Mutex<Vec<DelegationDispatch>>);

#[derive(Clone)]
struct DelegationDispatch {
    coverage_id: String,
    turn_id: String,
    call_id: String,
    assignment_id: codex_agent_task_store::AssignmentId,
    /// A terminal attempt already found not to close the row.
    examined_attempt: Option<codex_agent_task_store::AttemptId>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ThreadSettingsUpdateError {
    #[error("invalid thread settings override: {0}")]
    Invalid(#[from] codex_config::ConstraintError),
    #[error("failed to persist thread settings override: {0}")]
    Persistence(#[from] std::io::Error),
}

impl Session {
    pub(crate) async fn app_server_client_metadata(&self) -> AppServerClientMetadata {
        let state = self.state.lock().await;
        AppServerClientMetadata {
            client_name: state.session_configuration.app_server_client_name.clone(),
            client_version: state
                .session_configuration
                .app_server_client_version
                .clone(),
        }
    }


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

    pub async fn interrupt_task(self: &Arc<Self>) {
        info!("interrupt received: abort current task, if any");
        let had_active_turn = self.active_turn.lock().await.is_some();
        self.abort_all_tasks(TurnAbortReason::Interrupted).await;
        if !had_active_turn {
            self.cancel_mcp_startup().await;
        }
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
