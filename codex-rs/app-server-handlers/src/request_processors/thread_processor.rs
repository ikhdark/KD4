use super::config_errors::ConfigLoadResultExt;
use tracing::Instrument;
use super::token_usage_replay::TokenUsageReplaySnapshot;
use super::AbsolutePathBuf;
use super::AgentStatus;
use super::ApiGitInfo;
use super::Arc;
use super::AskForApproval;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexErr;
use super::CodexResult;
use super::CodexThread;
use super::Config;
use super::ConfigEditsBuilder;
use super::ConfigManager;
use super::ConfigOverrides;
use super::ConfigWarningNotification;
use super::ConnectionId;
use super::ConnectionRequestId;
use super::ConversationGitInfo;
use super::ConversationSummary;
use super::DeprecationNoticeNotification;
use super::Duration;
use super::DynamicToolSpec;
use super::EnsureConversationListenerResult;
use super::EventMsg;
use super::ForkSnapshot;
use super::GetConversationSummaryParams;
use super::GetConversationSummaryResponse;
use super::HashMap;
use super::IdleThreadShutdownResult;
use super::InitialHistory;
use super::JSONRPCErrorError;
use super::LOCAL_FS;
use super::ListenerTaskContext;
use super::LogDbLayer;
use super::Mutex;
use super::NewThread;
use super::Op;
use super::OutgoingMessageSender;
use super::Path;
use super::PathBuf;
use super::PendingThreadUnloads;
use super::Personality;
use super::RequestContext;
use super::ResponseItem;
use super::Result;
use super::ResumedHistory;
use super::RolloutItem;
use super::SandboxMode;
use super::SecondsFormat;
use super::ServerNotification;
use super::SessionConfiguredEvent;
use super::SkillsWatcher;
use super::SortDirection;
use super::StartThreadOptions;
use super::StateDbHandle;
use super::StoreArchiveThreadParams;
use super::StoreClearableField;
use super::StoreGitInfoPatch;
use super::StoreListItemsParams;
use super::StoreListThreadsParams;
use super::StoreListTurnsParams;
use super::StoreReadThreadByRolloutPathParams;
use super::StoreReadThreadParams;
use super::StoreSearchThreadsParams;
use super::StoreSortDirection;
use super::StoreStoredTurnItemsView;
use super::StoreStoredTurnStatus;
use super::StoreThreadListStorageMode;
use super::StoreThreadMetadataPatch;
use super::StoreThreadRelationFilter;
use super::StoreThreadSortKey;
use super::StoredThread;
use super::TaskTracker;
use super::Thread;
use super::ThreadArchiveParams;
use super::ThreadArchiveResponse;
use super::ThreadArchivedNotification;
use super::ThreadBackgroundTerminal;
use super::ThreadBackgroundTerminalsCleanParams;
use super::ThreadBackgroundTerminalsCleanResponse;
use super::ThreadBackgroundTerminalsListParams;
use super::ThreadBackgroundTerminalsListResponse;
use super::ThreadBackgroundTerminalsTerminateParams;
use super::ThreadBackgroundTerminalsTerminateResponse;
use super::ThreadCompactStartParams;
use super::ThreadCompactStartResponse;
use super::ThreadConfigSnapshot;
use super::ThreadDecrementElicitationParams;
use super::ThreadDecrementElicitationResponse;
use super::ThreadForkParams;
use super::ThreadForkResponse;
use super::ThreadId;
use super::ThreadIncrementElicitationParams;
use super::ThreadIncrementElicitationResponse;
use super::ThreadItem;
use super::ThreadItemsListParams;
use super::ThreadItemsListResponse;
use super::ThreadListCwdFilter;
use super::ThreadListParams;
use super::ThreadListResponse;
use super::ThreadListState;
use super::ThreadLoadedListParams;
use super::ThreadLoadedListResponse;
use super::ThreadManager;
use super::ThreadMetadataGitInfoUpdateParams;
use super::ThreadMetadataUpdateParams;
use super::ThreadMetadataUpdateResponse;
use super::ThreadNameUpdatedNotification;
use super::ThreadProjectUpdatedNotification;
use super::ThreadQueueRequestProcessor;
use super::ThreadReadParams;
use super::ThreadReadResponse;
use super::ThreadResumeInitialTurnsPageParams;
use super::ThreadResumeParams;
use super::THREAD_SHUTDOWN_TIMEOUT;
use super::ThreadResumeResponse;
use super::ThreadRollbackParams;
use super::ThreadSearchParams;
use super::ThreadSearchResponse;
use super::ThreadSearchResult;
use super::ThreadSetNameParams;
use super::ThreadSetNameResponse;
use super::ThreadShellCommandParams;
use super::ThreadShellCommandResponse;
use super::ThreadSortKey;
use super::ThreadSourceKind;
use super::ThreadStartParams;
use super::ThreadStartResponse;
use super::ThreadState;
use super::ThreadStateManager;
use super::ThreadStatus;
use super::ThreadStore;
use super::ThreadStoreError;
use super::ThreadTurnsListParams;
use super::ThreadTurnsListResponse;
use super::ThreadUnarchiveParams;
use super::ThreadUnarchiveResponse;
use super::ThreadUnarchivedNotification;
use super::ThreadUnsubscribeParams;
use super::ThreadUnsubscribeResponse;
use super::ThreadUnsubscribeStatus;
use super::ThreadWatchManager;
use super::TomlValue;
use super::TrustLevel;
use super::Turn;
use super::TurnEnvironmentSelection;
use super::TurnError;
use super::TurnItemsView;
use super::TurnStatus;
use super::Uuid;
use super::W3cTraceContext;
use super::build_legacy_api_turns_from_rollout_items;
use super::compute_source_filters;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::is_config_generation_changed;
use super::log_listener_attach_result;
use super::merge_turn_history_with_active_turn;
use super::path_utils;
use super::project_trust_key;
use super::resolve_root_git_project_for_trust;
use super::resolve_runtime_workspace_roots;
use super::resolve_thread_status;
use super::retry_owned_thread_retirement;
use super::resolve_turn_environment_selections;
use super::send_thread_token_usage_update_to_connection;
use super::set_thread_status_and_interrupt_stale_turns;
use super::shutdown_idle_thread_for_resume;
use super::source_kind_matches;
use super::strip_user_message_prefix;
use super::thread_response_active_permission_profile;
use super::thread_response_sandbox_policy;
use super::thread_started_notification;
use super::truncate_rollout_after_turn_id;
use super::wait_for_thread_shutdown;
use super::warn;
use super::with_thread_spawn_agent_metadata;
use crate::error_code::method_not_found;
use crate::thread_state::OutOfBandElicitationLeaseKey;
use crate::thread_state::clone_turn_with_items_view;
use crate::thread_state::turn_summary_item_indices;
use base64::Engine as _;
use codex_app_server_protocol_types::SelectedCapabilityRoot;
use codex_app_server_protocol_types::ThreadCommandOutputReadParams;
use codex_app_server_protocol_types::ThreadCommandOutputReadResponse;
use codex_app_server_protocol_types::ThreadCommandOutputReadStatus;
use codex_app_server_protocol_types::ThreadErrorData;
use codex_app_server_protocol_types::ThreadErrorReason;
use codex_app_server_protocol_types::ThreadSelectedEnvironment;
use codex_core::RetainedCommandOutputPage;
use codex_core::read_retained_command_output_page;
use codex_extension_api::ExtensionDataInit;
use codex_protocol::models::PermissionProfile;
use codex_protocol::persisted_thread_settings::PersistedThreadSettings;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsOverrideMask;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_tools::validate_dynamic_tools;
use futures::StreamExt as _;
use std::collections::VecDeque;
use tokio::sync::OnceCell;

pub(super) const THREAD_PAGE_DEFAULT_LIMIT: usize = 25;
pub(super) const THREAD_PAGE_MAX_LIMIT: usize = 100;
const MAX_STORAGE_PAGES_PER_LIST_RPC: usize = 16;
pub(super) const SUBTREE_PREFLIGHT_CONCURRENCY: usize = 8;
const MAX_FALLBACK_HISTORY_PROJECTIONS: usize = 8;
const MAX_THREAD_START_CONFIG_ATTEMPTS: usize = 3;
const MAX_THREAD_RESUME_CONFIG_ATTEMPTS: usize = 3;
const CODEX_TUI_CLIENT_NAME: &str = "codex-tui";
const THREAD_ROLLBACK_DEPRECATION_SUMMARY: &str =
    "thread/rollback is deprecated and will be removed soon";

async fn reuse_or_capture_fork_snapshot<T, F, Fut>(captured: Option<T>, capture: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    match captured {
        Some(snapshot) => snapshot,
        None => capture().await,
    }
}

pub(super) fn thread_page_size(limit: Option<u32>) -> usize {
    limit
        .map(|value| value as usize)
        .unwrap_or(THREAD_PAGE_DEFAULT_LIMIT)
        .clamp(1, THREAD_PAGE_MAX_LIMIT)
}

fn thread_store_sort_key(sort_key: Option<ThreadSortKey>) -> StoreThreadSortKey {
    match sort_key.unwrap_or(ThreadSortKey::CreatedAt) {
        ThreadSortKey::CreatedAt => StoreThreadSortKey::CreatedAt,
        ThreadSortKey::UpdatedAt => StoreThreadSortKey::UpdatedAt,
        ThreadSortKey::RecencyAt => StoreThreadSortKey::RecencyAt,
    }
}

fn thread_store_sort_direction(sort_direction: SortDirection) -> StoreSortDirection {
    match sort_direction {
        SortDirection::Asc => StoreSortDirection::Asc,
        SortDirection::Desc => StoreSortDirection::Desc,
    }
}

pub(super) fn selected_thread_environment(
    config_snapshot: &ThreadConfigSnapshot,
) -> Option<ThreadSelectedEnvironment> {
    config_snapshot
        .environment_selections()
        .first()
        .map(|environment| ThreadSelectedEnvironment {
            environment_id: environment.environment_id.clone(),
            cwd: environment.cwd.clone(),
        })
}

fn thread_background_terminal_from_core(
    terminal: codex_core::BackgroundTerminalInfo,
) -> ThreadBackgroundTerminal {
    ThreadBackgroundTerminal {
        item_id: terminal.item_id,
        process_id: terminal.process_id,
        command: terminal.command,
        cwd: terminal.cwd.to_abs_path().ok(),
        cwd_uri: terminal.cwd,
        os_pid: None,
        cpu_percent: None,
        rss_kb: None,
    }
}

struct ThreadListFilters {
    project_id: StoreClearableField<String>,
    model_providers: Option<Vec<String>>,
    source_kinds: Option<Vec<ThreadSourceKind>>,
    archived: bool,
    cwd_filters: Option<Vec<PathBuf>>,
    search_term: Option<String>,
    use_state_db_only: Option<bool>,
    relation_filter: Option<StoreThreadRelationFilter>,
}

fn collect_resume_override_mismatches(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
) -> Vec<String> {
    let mut mismatch_details = Vec::new();

    if let Some(requested_model) = request.model.as_deref()
        && requested_model != config_snapshot.model
    {
        mismatch_details.push(format!(
            "model requested={requested_model} active={}",
            config_snapshot.model
        ));
    }
    if let Some(requested_provider) = request.model_provider.as_deref()
        && requested_provider != config_snapshot.model_provider_id
    {
        mismatch_details.push(format!(
            "model_provider requested={requested_provider} active={}",
            config_snapshot.model_provider_id
        ));
    }
    if let Some(requested_service_tier) = request.service_tier.as_ref()
        && requested_service_tier != &config_snapshot.service_tier
    {
        mismatch_details.push(format!(
            "service_tier requested={requested_service_tier:?} active={:?}",
            config_snapshot.service_tier
        ));
    }
    if let Some(requested_cwd) = request.cwd.as_deref() {
        let requested_cwd_path = std::path::PathBuf::from(requested_cwd);
        if requested_cwd_path != config_snapshot.cwd().as_path() {
            mismatch_details.push(format!(
                "cwd requested={} active={}",
                requested_cwd_path.display(),
                config_snapshot.cwd().display()
            ));
        }
    }
    if let Some(requested_runtime_workspace_roots) = request.runtime_workspace_roots.as_ref() {
        let requested_runtime_workspace_roots = requested_runtime_workspace_roots.to_vec();
        if requested_runtime_workspace_roots != config_snapshot.workspace_roots {
            mismatch_details.push(format!(
                "runtime_workspace_roots requested={requested_runtime_workspace_roots:?} active={:?}",
                config_snapshot.workspace_roots
            ));
        }
    }
    if let Some(requested_permission_profile) = request.permission_profile.as_ref()
        && requested_permission_profile != &config_snapshot.permission_profile
    {
        mismatch_details.push(format!(
            "permission_profile requested={requested_permission_profile:?} active={:?}",
            config_snapshot.permission_profile
        ));
    }
    if request.permissions.is_some() {
        mismatch_details.push(format!(
            "permissions override was provided and ignored while running; active={:?}",
            config_snapshot.active_permission_profile
        ));
    }
    if let Some(requested_personality) = request.personality.as_ref()
        && config_snapshot.personality.as_ref() != Some(requested_personality)
    {
        mismatch_details.push(format!(
            "personality requested={requested_personality:?} active={:?}",
            config_snapshot.personality
        ));
    }

    mismatch_details
}

fn collect_resume_ignored_overrides(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
    base_instructions_match: bool,
) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    // Desktop can resend legacy permission defaults when attaching to a live
    // runtime. Keep its permissions and report them in ThreadResumeResponse.
    // Only mismatches belong here: matching hints must not retire an idle cache.
    if let Some(requested_approval) = request.approval_policy.as_ref() {
        let active_approval: AskForApproval = config_snapshot.approval_policy.into();
        if requested_approval != &active_approval {
            ignored.push("approvalPolicy");
        }
    }
    if request.permission_profile.is_none()
        && let Some(requested_sandbox) = request.sandbox.as_ref()
    {
        let active_sandbox = config_snapshot.sandbox_policy();
        let sandbox_matches = matches!(
            (requested_sandbox, &active_sandbox),
            (
                SandboxMode::ReadOnly,
                codex_protocol::protocol::SandboxPolicy::ReadOnly { .. }
            ) | (
                SandboxMode::WorkspaceWrite,
                codex_protocol::protocol::SandboxPolicy::WorkspaceWrite { .. }
            ) | (
                SandboxMode::DangerFullAccess,
                codex_protocol::protocol::SandboxPolicy::DangerFullAccess
            ) | (
                SandboxMode::DangerFullAccess,
                codex_protocol::protocol::SandboxPolicy::ExternalSandbox { .. }
            )
        );
        if !sandbox_matches {
            ignored.push("sandbox");
        }
    }
    if request
        .config
        .as_ref()
        .is_some_and(|config| !config.is_empty())
    {
        ignored.push("config");
    }
    if request.base_instructions.is_some() && !base_instructions_match {
        ignored.push("baseInstructions");
    }
    if request
        .developer_instructions
        .as_ref()
        .is_some_and(|requested| config_snapshot.developer_instructions.as_ref() != Some(requested))
    {
        ignored.push("developerInstructions");
    }
    ignored
}

fn persisted_settings_fallback(stored_thread: &StoredThread) -> PersistedThreadSettings {
    let environments = AbsolutePathBuf::from_absolute_path(&stored_thread.cwd)
        .ok()
        .map(|cwd| TurnEnvironmentSelections::new(cwd, Vec::new()));
    PersistedThreadSettings {
        model: stored_thread.model.clone(),
        model_provider_id: (!stored_thread.model_provider.is_empty())
            .then(|| stored_thread.model_provider.clone()),
        approval_policy: Some(stored_thread.approval_mode),
        permission_profile: Some(stored_thread.permission_profile.clone()),
        environments,
        reasoning_effort: stored_thread.reasoning_effort.clone().map(Some),
        ..Default::default()
    }
}

fn raw_override_contains(
    overrides: Option<&HashMap<String, serde_json::Value>>,
    cli_overrides: &[(String, codex_config::TomlValue)],
    key: &str,
) -> bool {
    let key = key.split('.').collect::<Vec<_>>();
    let matching_path = |candidate: &str| {
        codex_config::parse_override_key(candidate).ok().filter(|candidate| {
            candidate.iter().map(String::as_str).zip(&key)
                .all(|(candidate, key)| candidate == *key)
        })
    };
    overrides.into_iter().flat_map(|overrides| overrides.iter()).any(|(candidate, value)| {
        let Some(path) = matching_path(candidate) else { return false; };
        path.len() >= key.len()
            || key[path.len()..].iter().try_fold(value, |value, key| value.get(*key)).is_some()
    }) || cli_overrides.iter().any(|(candidate, value)| {
        let Some(path) = matching_path(candidate) else { return false; };
        path.len() >= key.len()
            || key[path.len()..].iter().try_fold(value, |value, key| value.get(*key)).is_some()
    })
}

fn persisted_settings_override_mask(
    request_overrides: Option<&HashMap<String, serde_json::Value>>,
    typesafe_overrides: &ConfigOverrides,
    cli_overrides: &[(String, codex_config::TomlValue)],
) -> PersistedThreadSettingsOverrideMask {
    // Startup -c values are explicit too. Replaying a saved backend or effort
    // must not override settings already selected by the current invocation.
    let has_override = |key| raw_override_contains(request_overrides, cli_overrides, key);
    let permission_override = typesafe_overrides.permission_profile.is_some()
        || typesafe_overrides.default_permissions.is_some()
        || typesafe_overrides.sandbox_mode.is_some()
        || has_override("permission_profile")
        || has_override("default_permissions")
        || has_override("permissions")
        || has_override("sandbox_mode");
    PersistedThreadSettingsOverrideMask {
        model: typesafe_overrides.model.is_some() || has_override("model"),
        model_provider_id: typesafe_overrides.model_provider.is_some()
            || has_override("model_provider"),
        service_tier: typesafe_overrides.service_tier.is_some() || has_override("service_tier"),
        developer_instructions: typesafe_overrides.developer_instructions.is_some()
            || has_override("developer_instructions"),
        approval_policy: typesafe_overrides.approval_policy.is_some()
            || has_override("approval_policy"),
        permission_profile: permission_override,
        active_permission_profile: permission_override,
        environments: typesafe_overrides.cwd.is_some() || has_override("cwd"),
        workspace_roots: typesafe_overrides.workspace_roots.is_some()
            || has_override("workspace_roots"),
        profile_workspace_roots: permission_override,
        sandbox_policy: permission_override,
        windows_sandbox_level: has_override("windows.sandbox")
            || has_override("windows")
            || has_override("features.elevated_windows_sandbox")
            || has_override("features.experimental_windows_sandbox")
            || has_override("features.enable_experimental_windows_sandbox"),
        reasoning_effort: has_override("model_reasoning_effort"),
        reasoning_summary: has_override("model_reasoning_summary"),
        personality: typesafe_overrides.personality.is_some() || has_override("personality"),
        collaboration_mode: has_override("collaboration_mode"),
    }
}

/// Config loading validates approval and permissions against requirements
/// before persisted settings are reconstructed. Seed that load with the
/// thread's saved approval/permission state when the request and startup CLI
/// did not override them, so a configured default that requirements now reject
/// cannot block resuming or forking a thread whose saved state is valid.
/// Explicit overrides keep precedence, and reconstruction still applies and
/// revalidates the complete saved state afterwards.
fn seed_persisted_permission_overrides(
    typesafe_overrides: &mut ConfigOverrides,
    settings: &PersistedThreadSettings,
    explicit_overrides: &PersistedThreadSettingsOverrideMask,
) {
    if !explicit_overrides.approval_policy
        && let Some(approval_policy) = settings.approval_policy
    {
        typesafe_overrides.approval_policy = Some(approval_policy);
    }
    if !explicit_overrides.permission_profile
        && let Some(permission_profile) = settings.permission_profile.as_ref()
    {
        typesafe_overrides.permission_profile = Some(permission_profile.clone());
    }
}

fn normalize_thread_list_cwd_filters(
    cwd: Option<ThreadListCwdFilter>,
) -> Result<Option<Vec<PathBuf>>, JSONRPCErrorError> {
    let Some(cwd) = cwd else {
        return Ok(None);
    };

    let cwds = match cwd {
        ThreadListCwdFilter::One(cwd) => vec![cwd],
        ThreadListCwdFilter::Many(cwds) => cwds,
    };
    let mut normalized_cwds = Vec::with_capacity(cwds.len());
    for cwd in cwds {
        let cwd = AbsolutePathBuf::relative_to_current_dir(cwd.as_str())
            .map(AbsolutePathBuf::into_path_buf)
            .map_err(|err| {
                invalid_params(format!("invalid thread/list cwd filter `{cwd}`: {err}"))
            })?;
        normalized_cwds.push(cwd);
    }

    Ok(Some(normalized_cwds))
}

fn should_finalize_failed_thread_setup(
    rollback_succeeded: bool,
    thread_id_still_loaded: bool,
) -> bool {
    rollback_succeeded || !thread_id_still_loaded
}

type HistoryProjection = Arc<Mutex<ThreadState>>;
type SharedHistoryProjection = Arc<OnceCell<HistoryProjection>>;

struct FallbackHistoryProjection {
    thread_id: ThreadId,
    revision: u64,
    projection: SharedHistoryProjection,
}

#[derive(Clone)]
pub(crate) struct ThreadRequestProcessor {
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) outgoing: Arc<OutgoingMessageSender>,
    pub(super) config: Arc<Config>,
    pub(super) config_manager: ConfigManager,
    pub(super) thread_store: Arc<dyn ThreadStore>,
    pub(super) pending_thread_unloads: Arc<PendingThreadUnloads>,
    pub(crate) thread_state_manager: ThreadStateManager,
    pub(crate) thread_watch_manager: ThreadWatchManager,
    pub(super) thread_list_state_permit: Arc<ThreadListState>,
    pub(super) state_db: Option<StateDbHandle>,
    pub(super) log_db: Option<LogDbLayer>,
    pub(crate) background_tasks: TaskTracker,
    pub(super) skills_watcher: Arc<SkillsWatcher>,
    pub(super) initial_config_warnings: Arc<Vec<ConfigWarningNotification>>,
    pub(crate) thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    fallback_history_projections: Arc<Mutex<VecDeque<FallbackHistoryProjection>>>,
}

/// Outcome of trying to satisfy a resume request from an already loaded thread.
enum RunningThreadResumeResult {
    /// The request was delegated to the loaded thread.
    Handled,
    /// No loaded thread handled the request.
    NotRunning,
}

enum ResumeResponseHistory {
    Resumed(InitialHistory),
    Forked {
        preview: String,
        turns: Option<Vec<Turn>>,
        token_usage_snapshot: Option<Box<TokenUsageReplaySnapshot>>,
    },
}

fn prepare_resume_response_history(
    thread_history: InitialHistory,
    include_turns: bool,
    initial_turns_page: Option<&ThreadResumeInitialTurnsPageParams>,
) -> Result<
    (
        InitialHistory,
        ResumeResponseHistory,
        Option<codex_app_server_protocol_types::TurnsPage>,
    ),
    JSONRPCErrorError,
> {
    if include_turns || initial_turns_page.is_some() {
        codex_rollout::ensure_rollout_source_integrity(thread_history.get_rollout_items())
            .map_err(|error| internal_error(error.to_string()))?;
    }
    match thread_history {
        InitialHistory::Forked(items) => {
            let preview = preview_from_rollout_items(&items);
            let (turns, token_usage_snapshot) = if include_turns {
                let (turns, token_usage_replay) =
                    super::token_usage_replay::build_turns_with_token_usage_replay(&items);
                let token_usage_snapshot = token_usage_replay.into_snapshot(&turns);
                (Some(turns), token_usage_snapshot)
            } else {
                (None, None)
            };
            let prepared_initial_turns_page = match initial_turns_page {
                Some(params) => Some(if let Some(turns) = turns.as_deref() {
                    build_thread_resume_initial_turns_page(turns, params)?
                } else {
                    build_thread_resume_initial_turns_page_from_history(
                        &items,
                        /*live_turn_id*/ None,
                        /*active_turn*/ None,
                        params,
                    )?
                }),
                None => None,
            };
            Ok((
                InitialHistory::Forked(items),
                ResumeResponseHistory::Forked {
                    preview,
                    turns,
                    token_usage_snapshot: token_usage_snapshot.map(Box::new),
                },
                prepared_initial_turns_page,
            ))
        }
        resumed @ InitialHistory::Resumed(_) => {
            // The cold resume already owns an integrity-checked snapshot. Building
            // its opening page through the store would reread the entire rollout
            // and seed an index that runtime attachment immediately replaces.
            // Keep the page on the same snapshot as the resumed runtime; the
            // caller still revalidates persisted metadata before attachment.
            let prepared_initial_turns_page = initial_turns_page
                .filter(|_| !include_turns)
                .map(|params| {
                    build_thread_resume_initial_turns_page_from_history(
                        resumed.get_rollout_items(),
                        /*live_turn_id*/ None,
                        /*active_turn*/ None,
                        params,
                    )
                })
                .transpose()?;
            let response_history = resumed.clone();
            Ok((
                resumed,
                ResumeResponseHistory::Resumed(response_history),
                prepared_initial_turns_page,
            ))
        }
        history @ (InitialHistory::New | InitialHistory::Cleared) => {
            let response_history = history.clone();
            Ok((
                history,
                ResumeResponseHistory::Resumed(response_history),
                None,
            ))
        }
    }
}

/// Result of validating a thread ID at the request boundary.
///
/// Resume and fork may address a rollout by path, so an invalid ID is not
/// always an error. Keeping the validation result lets those flows defer the
/// error until the ID is required without parsing the same input again.
enum ParsedThreadId {
    Valid(ThreadId),
    Invalid(String),
}

impl ParsedThreadId {
    fn parse(thread_id: &str) -> Self {
        match ThreadId::from_string(thread_id) {
            Ok(thread_id) => Self::Valid(thread_id),
            Err(error) => Self::Invalid(error.to_string()),
        }
    }

    fn valid(&self) -> Option<ThreadId> {
        match self {
            Self::Valid(thread_id) => Some(*thread_id),
            Self::Invalid(_) => None,
        }
    }

    fn required(&self) -> Result<ThreadId, JSONRPCErrorError> {
        match self {
            Self::Valid(thread_id) => Ok(*thread_id),
            Self::Invalid(error) => Err(invalid_request(format!("invalid session id: {error}"))),
        }
    }
}

fn verify_prepared_thread_identity(
    expected: Option<ThreadId>,
    actual: ThreadId,
) -> Result<(), JSONRPCErrorError> {
    if expected.is_some_and(|expected| expected != actual) {
        let mut error = invalid_request("thread request source changed after admission; retry the request");
        error.data = Some(serde_json::json!({"reason": "threadChanged", "retryable": true}));
        return Err(error);
    }
    Ok(())
}

impl ThreadRequestProcessor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_store: Arc<dyn ThreadStore>,
        pending_thread_unloads: Arc<PendingThreadUnloads>,
        thread_state_manager: ThreadStateManager,
        thread_watch_manager: ThreadWatchManager,
        thread_list_state_permit: Arc<ThreadListState>,
        state_db: Option<StateDbHandle>,
        log_db: Option<LogDbLayer>,
        skills_watcher: Arc<SkillsWatcher>,
        initial_config_warnings: Vec<ConfigWarningNotification>,
    ) -> Self {
        let background_tasks = TaskTracker::new();
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config,
            config_manager,
            thread_store,
            pending_thread_unloads,
            thread_state_manager,
            thread_watch_manager,
            thread_list_state_permit,
            state_db,
            log_db,
            background_tasks,
            skills_watcher,
            initial_config_warnings: Arc::new(initial_config_warnings),
            thread_queue_processor: None,
            fallback_history_projections: Arc::default(),
        }
    }

    pub(crate) async fn thread_archive(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadArchiveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let processor = self.clone();
        // A committed archive owns shutdown, teardown, and notifications even if
        // its originating connection cancels the request while those awaits run.
        self.background_tasks
            .spawn(
                async move {
                    let thread_id = ThreadId::from_string(&params.thread_id)
                        .map_err(|err| invalid_request(format!("invalid session id: {err}")))?;
                    processor
                        .thread_manager
                        .await_agent_subtree_removal_coverage()
                        .await
                        .map_err(|err| internal_error(format!("failed to fence subtree archive: {err}")))?;
                    let delivery = processor
                        .thread_list_state_permit
                        .acquire_mutation_delivery()
                        .await;
                    let mut archived_thread_ids = Vec::new();
                    let mut related_thread_ids = Vec::new();
                    let result = processor
                        .thread_archive_inner(
                            thread_id,
                            &mut archived_thread_ids,
                            &mut related_thread_ids,
                        )
                        .await;
                    let _delivery = processor.thread_list_state_permit.finish_subtree_delivery(
                        delivery,
                        thread_id,
                        related_thread_ids
                            .into_iter()
                            .chain(archived_thread_ids.iter().copied()),
                    );
                    match result {
                        Ok(response) => {
                            processor.outgoing.send_response(request_id, response).await;
                        }
                        Err(error) if archived_thread_ids.is_empty() => return Err(error),
                        Err(error) => {
                            processor.outgoing.send_error(request_id, error).await;
                        }
                    }
                    for thread_id in archived_thread_ids {
                        processor
                            .outgoing
                            .send_server_notification(ServerNotification::ThreadArchived(
                                ThreadArchivedNotification {
                                    thread_id: thread_id.to_string(),
                                },
                            ))
                            .await;
                    }
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("archive task failed: {error}")))?
    }

    pub(crate) async fn thread_set_name(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadSetNameParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let ThreadSetNameParams { thread_id, name } = params;
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let Some(name) = codex_thread_store::normalize_thread_name(&name) else {
            return Err(invalid_request("thread name must not be empty"));
        };
        let delivery = self
            .thread_list_state_permit
            .acquire_thread_mutation_delivery(thread_id)
            .await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        // Admission stays cancellable; an admitted durable mutation owns its
        // publication even if the originating connection closes while it commits.
        self.background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let (response, notification) =
                        processor.thread_set_name_response_inner(thread_id, name).await?;
                    drop(permit);
                    processor.outgoing.send_response(request_id, response).await;
                    processor
                        .outgoing
                        .send_server_notification(ServerNotification::ThreadNameUpdated(
                            notification,
                        ))
                        .await;
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("set thread name task failed: {error}")))?
    }

    pub(crate) async fn thread_unarchive(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadUnarchiveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid session id: {err}")))?;
        let delivery = self
            .thread_list_state_permit
            .acquire_thread_mutation_delivery(thread_id)
            .await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        self.background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let (response, notification) =
                        processor.thread_unarchive_inner(thread_id).await?;
                    drop(permit);
                    processor.outgoing.send_response(request_id, response).await;
                    processor
                        .outgoing
                        .send_server_notification(ServerNotification::ThreadUnarchived(notification))
                        .await;
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("unarchive task failed: {error}")))?
    }

    pub(crate) async fn thread_rollback(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
        app_server_client_name: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if app_server_client_name != Some(CODEX_TUI_CLIENT_NAME) {
            self.send_thread_rollback_deprecation_notice(request_id.connection_id)
                .await;
        }
        self.thread_rollback_start(request_id, params)
            .await
            .map(|()| None)
    }

    async fn send_thread_rollback_deprecation_notice(&self, connection_id: ConnectionId) {
        self.outgoing
            .send_server_notification_to_connections(
                &[connection_id],
                ServerNotification::DeprecationNotice(DeprecationNoticeNotification {
                    summary: THREAD_ROLLBACK_DEPRECATION_SUMMARY.to_string(),
                    details: None,
                }),
            )
            .await;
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

    pub(super) async fn acquire_thread_list_state_permit(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.thread_list_state_permit.acquire().await
    }

    async fn acquire_owned_thread_list_state_permit(
        &self,
    ) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.thread_list_state_permit)
            .acquire_owned()
            .await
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

    async fn finalize_thread_teardown(&self, thread_id: ThreadId) {
        self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ false)
            .await;
    }

    async fn finalize_thread_teardown_with_disposition(&self, thread_id: ThreadId, deleted: bool) {
        self.thread_manager
            .cleanup_absent_thread_with(thread_id, || {
                self.cleanup_retired_thread_state(thread_id, deleted)
            })
            .await;
    }

    async fn cleanup_retired_thread_state(&self, thread_id: ThreadId, deleted: bool) {
        if let Some(queue) = &self.thread_queue_processor {
            if deleted {
                queue.retire_deleted_thread(thread_id).await;
            } else {
                queue.retire_thread(thread_id).await;
            }
        }
        // Only the task owning an unload may release its closing marker.
        self.outgoing
            .cancel_requests_for_thread(thread_id, /*error*/ None)
            .await;
        self.thread_state_manager
            .remove_thread_state(thread_id)
            .await;
        self.thread_watch_manager
            .remove_thread(&thread_id.to_string())
            .await;
    }

    async fn rollback_failed_resumed_thread(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
        was_already_running: bool,
    ) -> bool {
        if was_already_running {
            warn!(
                "skipping rollback for failed resume of thread {thread_id}: the request reused an existing instance"
            );
            return false;
        }

        let rollback_succeeded = self
            .thread_manager
            .rollback_resumed_thread_spawn(thread_id, thread)
            .await;
        let still_loaded = if rollback_succeeded {
            None
        } else {
            self.thread_manager.get_thread(thread_id).await.ok()
        };
        if should_finalize_failed_thread_setup(rollback_succeeded, still_loaded.is_some()) {
            self.finalize_thread_teardown(thread_id).await;
        } else if still_loaded
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, thread))
        {
            warn!("skipping app-server cleanup for failed resume {thread_id}: retirement is unconfirmed");
        } else {
            warn!(
                "skipping app-server cleanup for failed resume {thread_id}: a different thread instance is loaded under that id"
            );
        }
        rollback_succeeded
    }

    pub(crate) async fn thread_unsubscribe(
        &self,
        params: ThreadUnsubscribeParams,
        connection_id: ConnectionId,
    ) -> Result<ThreadUnsubscribeResponse, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        if self.thread_manager.get_thread(thread_id).await.is_err() {
            self.finalize_thread_teardown(thread_id).await;
            return Ok(ThreadUnsubscribeResponse {
                status: ThreadUnsubscribeStatus::NotLoaded,
            });
        };

        let was_subscribed = self
            .thread_state_manager
            .unsubscribe_connection_from_thread(thread_id, connection_id)
            .await;

        if was_subscribed && let Some(queue) = &self.thread_queue_processor {
            queue.retire_thread_connection(thread_id, connection_id).await;
        }

        let status = if was_subscribed {
            ThreadUnsubscribeStatus::Unsubscribed
        } else {
            ThreadUnsubscribeStatus::NotSubscribed
        };
        Ok(ThreadUnsubscribeResponse { status })
    }

    async fn retire_subtree_thread_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        deleted: bool,
    ) -> Result<bool, CodexErr> {
        self.thread_manager
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                THREAD_SHUTDOWN_TIMEOUT,
                /*allow_confirmed_loop_failure*/ false,
                |_, replacement_present| async move {
                    if !replacement_present {
                        self.cleanup_retired_thread_state(thread_id, deleted).await;
                    }
                },
            )
            .await
    }

    async fn prepare_thread_for_archive(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            let retired = self
                .retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ false)
                .await;
            if !matches!(retired, Ok(true)) {
                return Err(internal_error(format!(
                    "thread {thread_id} writer did not quiesce; archive was not performed"
                )));
            }
        } else {
            self.finalize_thread_teardown(thread_id).await;
        }
        Ok(())
    }

    pub(super) async fn quiesce_thread_for_removal(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(conversation) = self.thread_manager.get_thread(thread_id).await
            && wait_for_thread_shutdown(&conversation).await.is_err()
        {
            return Err(internal_error(format!(
                "thread {thread_id} shutdown or persistence retirement is unconfirmed; deletion was not performed"
            )));
        }
        Ok(())
    }

    pub(super) async fn prepare_thread_for_removal(&self, thread_id: ThreadId) {
        // The durable commit permanently fences this ID before handing its
        // physical owner to the post-commit retirement task. It can disappear,
        // but no replacement can be installed.
        let mut evicted = Vec::new();
        self.fallback_history_projections.lock().await.retain(|entry| {
            if entry.thread_id == thread_id {
                evicted.push(Arc::clone(&entry.projection));
                false
            } else {
                true
            }
        });
        drop(evicted);
        if let Some(thread) = self.thread_manager.committed_thread_cleanup_owner(thread_id).await {
            if !retry_owned_thread_retirement(thread_id, || {
                self.retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ true)
            })
            .await
            {
                warn!(%thread_id, "preserving unexpected replacement during committed thread teardown");
            }
        } else {
            self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ true)
                .await;
        }
    }

    fn listener_task_context(&self) -> ListenerTaskContext {
        ListenerTaskContext {
            thread_queue_processor: self.thread_queue_processor.clone(),
            thread_manager: Arc::clone(&self.thread_manager),
            thread_state_manager: self.thread_state_manager.clone(),
            outgoing: Arc::clone(&self.outgoing),
            pending_thread_unloads: Arc::clone(&self.pending_thread_unloads),
            thread_watch_manager: self.thread_watch_manager.clone(),
            thread_list_state_permit: self.thread_list_state_permit.clone(),
            fallback_model_provider: self.config.model_provider_id.clone(),
            codex_home: self.config.codex_home.to_path_buf(),
            skills_watcher: Arc::clone(&self.skills_watcher),
        }
    }

    async fn ensure_conversation_listener(
        &self,
        conversation_id: ThreadId,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
    ) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
        super::thread_lifecycle::ensure_conversation_listener(
            self.listener_task_context(),
            conversation_id,
            connection_id,
            raw_events_enabled,
        )
        .await
    }

    async fn ensure_conversation_listener_for_instance(
        &self,
        conversation_id: ThreadId,
        conversation: Arc<CodexThread>,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
    ) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
        super::thread_lifecycle::ensure_conversation_listener_for_instance(
            self.listener_task_context(),
            conversation_id,
            conversation,
            connection_id,
            raw_events_enabled,
        )
        .await
    }

    async fn ensure_listener_task_running(
        &self,
        conversation_id: ThreadId,
        conversation: Arc<CodexThread>,
        thread_state: Arc<Mutex<ThreadState>>,
    ) -> Result<(), JSONRPCErrorError> {
        super::thread_lifecycle::ensure_listener_task_running(
            self.listener_task_context(),
            conversation_id,
            conversation,
            thread_state,
        )
        .await
    }

    pub(crate) async fn thread_start(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadStartParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadStartParams {
            model,
            model_provider,
            allow_provider_model_fallback,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            config,
            service_name,
            base_instructions,
            developer_instructions,
            dynamic_tools,
            selected_capability_roots,
            experimental_raw_events,
            personality,
            ephemeral,
            history_mode,
            session_start_source,
            thread_source,
            project_id,
            environments,
        } = params;
        // Paginated API reads work with legacy rollouts, but the local store cannot
        // persist the paginated history contract yet. Select its supported mode
        // before startup so the writer, live session, and response all agree.
        let history_mode = match history_mode {
            Some(ThreadHistoryMode::Paginated)
                if self
                    .thread_store
                    .as_any()
                    .is::<codex_thread_store::LocalThreadStore>() =>
            {
                Some(self.thread_store.default_history_mode())
            }
            mode => mode,
        };
        if permissions.is_some() && (sandbox.is_some() || permission_profile.is_some()) {
            return Err(invalid_request(
                "`permissions` cannot be combined with `sandbox` or `permissionProfile`",
            ));
        }
        if let Some(id) = project_id.as_ref() {
            if id.is_empty() {
                return Err(invalid_request("projectId must not be empty"));
            }
            let project =
                self.thread_store
                    .read_project(id.clone())
                    .await
                    .map_err(|err| match err {
                        ThreadStoreError::Unsupported { operation } => {
                            unsupported_thread_store_operation(operation)
                        }
                        err => internal_error(format!("failed to read project: {err}")),
                    })?;
            if project.is_none() {
                return Err(invalid_request(format!("project not found: {id}")));
            }
        }
        let environment_selections =
            resolve_turn_environment_selections(self.thread_manager.as_ref(), environments)?;
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let mut typesafe_overrides = self.build_thread_config_overrides(
            model,
            model_provider,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            base_instructions,
            developer_instructions,
            personality,
        );
        typesafe_overrides.ephemeral = ephemeral;
        let listener_task_context = self.listener_task_context();
        let request_trace = request_context.request_trace();
        let config_manager = self.config_manager.clone();
        let initial_config_warnings = Arc::clone(&self.initial_config_warnings);
        let outgoing = Arc::clone(&listener_task_context.outgoing);
        let error_request_id = request_id.clone();
        let thread_store = Arc::clone(&self.thread_store);
        let thread_start_task = async move {
            let thread_start_started_at = std::time::Instant::now();
            let selected_capability_roots = selected_capability_roots.unwrap_or_default();
            for attempt in 1..=MAX_THREAD_START_CONFIG_ATTEMPTS {
                let result = Self::thread_start_task(
                    listener_task_context.clone(),
                    Arc::clone(&thread_store),
                    config_manager.clone(),
                    request_id.clone(),
                    app_server_client_name.clone(),
                    app_server_client_version.clone(),
                    supports_openai_form_elicitation,
                    config.clone(),
                    typesafe_overrides.clone(),
                    dynamic_tools.clone(),
                    selected_capability_roots.clone(),
                    history_mode,
                    session_start_source,
                    thread_source.clone(),
                    project_id.clone(),
                    environment_selections.clone(),
                    service_name.clone(),
                    allow_provider_model_fallback,
                    experimental_raw_events,
                    request_trace.clone(),
                    Arc::clone(&initial_config_warnings),
                    thread_start_started_at,
                )
                .await;
                match result {
                    Ok(()) => break,
                    Err(error)
                        if is_config_generation_changed(&error)
                            && attempt < MAX_THREAD_START_CONFIG_ATTEMPTS =>
                    {
                        // Only unadmitted attempts with confirmed rollback may
                        // reach this path. Reload all config and recheck policy;
                        // never replay an accepted thread/start or a policy denial.
                        warn!(
                            attempt,
                            "configuration changed during thread/start; retrying admission"
                        );
                    }
                    Err(error) => {
                        outgoing.send_error(error_request_id, error).await;
                        break;
                    }
                }
            }
        };
        thread_start_task.instrument(request_context.span()).await;
        Ok(())
    }

    pub(crate) async fn drain_background_tasks(&self) {
        self.close_background_tasks();
        if tokio::time::timeout(Duration::from_secs(10), self.background_tasks.wait())
            .await
            .is_err()
        {
            warn!("timed out waiting for background tasks to shut down; proceeding");
        }
    }

    pub(crate) async fn wait_for_background_tasks(&self) {
        self.close_background_tasks();
        self.background_tasks.wait().await;
    }

    fn close_background_tasks(&self) {
        if let Some(queue) = &self.thread_queue_processor {
            queue.shutdown_automatic_starts();
        }
        self.background_tasks.close();
    }

    pub(crate) async fn shutdown_threads(&self) {
        // Other transports already receive the per-thread diagnostics below.
        let _ = self.shutdown_threads_with_result().await;
    }

    pub(crate) async fn shutdown_threads_with_result(&self) -> std::io::Result<()> {
        // The manager's retained per-instance owners include accepted terminal
        // and persistence drains. Its timeout observes those owners without
        // cancelling them; do not add another unbounded observer here.
        let report = self
            .thread_manager
            .shutdown_all_threads_bounded(Duration::from_secs(10))
            .await;
        self.thread_state_manager
            .clear_all_out_of_band_elicitation_leases()
            .await;
        for thread_id in &report.submit_failed {
            warn!("failed to submit Shutdown to thread {thread_id}");
        }
        for thread_id in &report.timed_out {
            warn!("timed out waiting for thread {thread_id} to shut down");
        }
        if !report.submit_failed.is_empty() || !report.timed_out.is_empty() {
            return Err(std::io::Error::other(format!(
                "session persistence unconfirmed: failures={:?}, timed_out={:?}",
                report.failures, report.timed_out
            )));
        }
        Ok(())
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

    #[allow(clippy::too_many_arguments)]
    async fn thread_start_task(
        listener_task_context: ListenerTaskContext,
        thread_store: Arc<dyn ThreadStore>,
        config_manager: ConfigManager,
        request_id: ConnectionRequestId,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        config_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        dynamic_tools: Option<Vec<DynamicToolSpec>>,
        selected_capability_roots: Vec<SelectedCapabilityRoot>,
        history_mode: Option<ThreadHistoryMode>,
        session_start_source: Option<codex_app_server_protocol_types::ThreadStartSource>,
        thread_source: Option<codex_protocol::protocol::ThreadSource>,
        project_id: Option<String>,
        environments: Option<Vec<TurnEnvironmentSelection>>,
        service_name: Option<String>,
        allow_provider_model_fallback: bool,
        experimental_raw_events: bool,
        request_trace: Option<W3cTraceContext>,
        initial_config_warnings: Arc<Vec<ConfigWarningNotification>>,
        thread_start_started_at: std::time::Instant,
    ) -> Result<(), JSONRPCErrorError> {
        let dynamic_tools = dynamic_tools.unwrap_or_default();
        if !dynamic_tools.is_empty() {
            validate_dynamic_tools(&dynamic_tools).map_err(invalid_request)?;
        }
        let mut phases = codex_core::StartupPhaseLog::start("thread_start");
        let requested_cwd = typesafe_overrides.cwd.clone();
        let mut policy_generation = config_manager.policy_generation();
        let mut config = config_manager
            .load_with_overrides(config_overrides.clone(), typesafe_overrides.clone())
            .await
            .map_config_load_error()?;
        phases.mark("config_load");

        // Preserve explicit write/full-access trust intent from config resolution.
        // KD4's forced full access is execution policy, not a new trust decision:
        // an old read-only request must not authorize project config or hooks.
        if requested_cwd.is_some()
            && config.active_project.trust_level.is_none()
            && config.explicit_permissions_trust_project
        {
            let trust_target = resolve_root_git_project_for_trust(LOCAL_FS.as_ref(), &config.cwd)
                .await
                .unwrap_or_else(|| config.cwd.clone());
            let current_cli_overrides = config_manager.current_cli_overrides();
            let cli_overrides_with_trust;
            // A directory outside any project (no root marker, git checkout or
            // project-local config) is trusted for this thread only. Persisting
            // it rewrites the user's config.toml for every scratch cwd and would
            // pre-approve project config created there later; upstream skips the
            // write for the same reason (`is_projectless`).
            let persisted = if config.config_layer_stack.is_projectless() {
                false
            } else if let Err(err) = ConfigEditsBuilder::for_config(&config)
                .set_project_trust_level(trust_target.as_path(), TrustLevel::Trusted)
                .apply()
                .await
            {
                warn!(
                    "failed to persist trusted project state for {}; continuing with in-memory trust for this thread: {err}",
                    trust_target.display()
                );
                false
            } else {
                true
            };
            let cli_overrides_for_reload = if !persisted {
                let mut project = toml::map::Map::new();
                project.insert(
                    "trust_level".to_string(),
                    TomlValue::String("trusted".to_string()),
                );
                let mut projects = toml::map::Map::new();
                projects.insert(
                    project_trust_key(trust_target.as_path()),
                    TomlValue::Table(project),
                );
                cli_overrides_with_trust = current_cli_overrides
                    .iter()
                    .cloned()
                    .chain(std::iter::once((
                        "projects".to_string(),
                        TomlValue::Table(projects),
                    )))
                    .collect::<Vec<_>>();
                cli_overrides_with_trust.as_slice()
            } else {
                current_cli_overrides.as_slice()
            };

            if persisted {
                // The trust edit bypasses ConfigManager, and this reload repeats the
                // first load's cache key; without invalidation it returns pre-trust
                // config. The in-memory override changes the key, so it needs none.
                config_manager.invalidate_load_cache();
                policy_generation = config_manager.policy_generation();
            }
            config = config_manager
                .load_with_cli_overrides(
                    cli_overrides_for_reload,
                    config_overrides,
                    typesafe_overrides,
                    /*fallback_cwd*/ None,
                )
                .await
                .map_config_load_error()?;
        }
        phases.mark("project_trust");

        if let Ok(Some(err)) =
            codex_core::check_execpolicy_for_warnings(&config.config_layer_stack).await
        {
            let notification = crate::exec_policy_config_warning(&err);
            if !initial_config_warnings.contains(&notification) {
                listener_task_context
                    .outgoing
                    .send_server_notification_to_connections(
                        &[request_id.connection_id],
                        ServerNotification::ConfigWarning(notification),
                    )
                    .await;
            }
        }

        phases.mark("execpolicy");
        let environments = environments.unwrap_or_else(|| {
            listener_task_context
                .thread_manager
                .default_environment_selections(&config.cwd)
        });
        // Count callable functions rather than top-level namespace containers.
        let dynamic_tool_count: usize = dynamic_tools
            .iter()
            .map(|tool| match tool {
                DynamicToolSpec::Function(_) => 1,
                DynamicToolSpec::Namespace(namespace) => namespace.tools.len(),
            })
            .sum();
        let mut thread_extension_init = ExtensionDataInit::new();
        if !selected_capability_roots.is_empty() {
            thread_extension_init.insert(selected_capability_roots);
        }
        let create_thread_started_at = std::time::Instant::now();
        config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        // Cover the thread's skill roots before Session::new loads skills. Edits
        // made before a watcher covers a root are unobservable, so a snapshot taken
        // earlier cannot be certified and the listener's own registration would
        // discard it, rescanning on the first turn. Holding this lease across session
        // creation makes the listener's registration find the roots already covered.
        // It drops when this attempt returns, after the listener holds its own. A
        // failure here is reported again by that registration.
        let _skills_watch_lease = listener_task_context
            .skills_watcher
            .register_thread_config(
                &config,
                listener_task_context.thread_manager.as_ref(),
                &environments,
            )
            .await
            .unwrap_or_else(|err| {
                tracing::debug!("skills watcher pre-registration failed: {err}");
                Default::default()
            });
        phases.mark("skills_watch");
        // Match project deletion's publication owner. Validate again under it,
        // since config loading may have overlapped deletion after initial validation.
        let project_permit = if let Some(id) = project_id.as_ref() {
            let permit = listener_task_context
                .thread_list_state_permit
                .acquire_publication()
                .await;
            if thread_store
                .read_project(id.clone())
                .await
                .map_err(|error| internal_error(error.to_string()))?
                .is_none()
            {
                return Err(invalid_request(format!("project not found: {id}")));
            }
            Some(permit)
        } else {
            None
        };
        config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        let NewThread {
            thread_id,
            thread,
            session_configured,
            ..
        } = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&listener_task_context.outgoing),
            request_id.connection_id,
            listener_task_context
                .thread_manager
                .start_thread_with_options(StartThreadOptions {
                    config,
                    allow_provider_model_fallback,
                    initial_history: match session_start_source
                        .unwrap_or(codex_app_server_protocol_types::ThreadStartSource::Startup)
                    {
                        codex_app_server_protocol_types::ThreadStartSource::Startup => {
                            InitialHistory::New
                        }
                        codex_app_server_protocol_types::ThreadStartSource::Clear => {
                            InitialHistory::Cleared
                        }
                    },
                    history_mode,
                    session_source: None,
                    thread_source,
                    dynamic_tools,
                    metrics_service_name: service_name,
                    parent_trace: request_trace,
                    environments,
                    thread_extension_init,
                    supports_openai_form_elicitation,
                })
                .instrument(tracing::info_span!(
                    "app_server.thread_start.create_thread",
                    otel.name = "app_server.thread_start.create_thread",
                    thread_start.dynamic_tool_count = dynamic_tool_count,
                )),
        )
        .await
        .map_err(|err| match err {
            CodexErr::InvalidRequest(message) => invalid_request(message),
            CodexErr::UnsupportedOperation(message) => method_not_found(message),
            err => internal_error(format!("error creating thread: {err}")),
        })?;
        phases.mark("start_thread");
        let session_telemetry = thread.session_telemetry();
        if let Err(error) = config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()
        {
            if !listener_task_context
                .thread_manager
                .rollback_thread_spawn(thread_id, &thread)
                .await
            {
                return Err(internal_error(format!(
                    "{error_message}; failed to roll back thread {thread_id}; admission was not retried",
                    error_message = error.message,
                )));
            }
            return Err(error);
        }
        session_telemetry.record_startup_phase(
            "thread_start_create_thread",
            create_thread_started_at.elapsed(),
            Some("ready"),
        );

        let setup_result = async {
            if session_configured.rollout_path.is_some()
                && let Some(id) = project_id.as_ref()
            {
                listener_task_context
                    .thread_manager
                    .update_thread_metadata(
                        thread_id,
                        StoreThreadMetadataPatch {
                            project_id: Some(Some(id.clone())),
                            ..Default::default()
                        },
                        true,
                    )
                    .await
                    .map_err(|err| core_thread_write_error("assign initial project", err))?;
            }
            Self::set_app_server_client_info(
                thread.as_ref(),
                app_server_client_name,
                app_server_client_version,
            )
            .await
        }
        .await;
        if let Err(err) = setup_result {
            if !listener_task_context
                .thread_manager
                .rollback_thread_spawn(thread_id, &thread)
                .await
            {
                warn!("failed to roll back thread {thread_id} after thread/start setup failed");
            }
            return Err(err);
        }

        // Listener readiness is a prerequisite of a successful setup response.
        match super::thread_lifecycle::ensure_conversation_listener_for_instance(
            listener_task_context.clone(),
            thread_id,
            Arc::clone(&thread),
            request_id.connection_id,
            experimental_raw_events,
        )
        .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {}
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                super::thread_lifecycle::supervise_unsubscribed_thread(
                    listener_task_context.clone(), thread_id, Arc::clone(&thread),
                ).await?;
                return Err(invalid_request(
                    "thread/start connection closed during setup",
                ));
            }
            Err(error) => {
                listener_task_context
                    .thread_manager
                    .rollback_thread_spawn(thread_id, &thread)
                    .await;
                return Err(error);
            }
        }

        if dynamic_tool_count > 0 {
            listener_task_context
                .outgoing
                .register_dynamic_tool_owner(thread_id, request_id.connection_id)
                .await;
        }
        if session_configured.rollout_path.is_none()
            && let Some(id) = project_id.as_ref()
        {
            listener_task_context
                .thread_state_manager
                .set_volatile_project(thread_id, &thread, id.clone())
                .await;
        }
        let instruction_sources = thread.legacy_instruction_sources().await;
        let config_snapshot = thread
            .config_snapshot()
            .instrument(tracing::info_span!(
                "app_server.thread_start.config_snapshot",
                otel.name = "app_server.thread_start.config_snapshot",
            ))
            .await;
        let mut thread = build_thread_from_snapshot(
            thread_id,
            session_configured.session_id.to_string(),
            &config_snapshot,
            session_configured.rollout_path.clone(),
            thread.fallback_metadata_timestamps(),
        );
        thread.project_id = project_id;

        listener_task_context
            .thread_watch_manager
            .upsert_thread_silently(&thread)
            .instrument(tracing::info_span!(
                "app_server.thread_start.upsert_thread",
                otel.name = "app_server.thread_start.upsert_thread",
            ))
            .await;

        thread.status = resolve_thread_status(
            listener_task_context
                .thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .instrument(tracing::info_span!(
                    "app_server.thread_start.resolve_status",
                    otel.name = "app_server.thread_start.resolve_status",
                ))
                .await,
            /*has_in_progress_turn*/ false,
        );

        let sandbox = thread_response_sandbox_policy(
            &config_snapshot.permission_profile,
            config_snapshot.cwd().as_path(),
        );
        let selected_environment = selected_thread_environment(&config_snapshot);
        let cwd = config_snapshot.cwd().clone();
        let active_permission_profile =
            thread_response_active_permission_profile(config_snapshot.active_permission_profile);
        let permission_profile = config_snapshot.permission_profile.clone();
        let thread_originator = config_snapshot.originator.clone();

        let notif = thread_started_notification(&mut thread);
        let response = ThreadStartResponse {
            thread,
            model: config_snapshot.model,
            model_provider: config_snapshot.model_provider_id,
            service_tier: config_snapshot.service_tier,
            cwd,
            selected_environment,
            runtime_workspace_roots: config_snapshot.workspace_roots,
            instruction_sources,
            approval_policy: config_snapshot.approval_policy.into(),
            approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
            sandbox,
            permission_profile: Some(permission_profile),
            active_permission_profile,
            reasoning_effort: config_snapshot.reasoning_effort,
        };
        let _publication_delivery = project_permit.map(|permit| {
            listener_task_context
                .thread_list_state_permit
                .into_publication_delivery(permit, thread_id, None)
        });
        listener_task_context
            .outgoing
            .send_response_with_thread_originator(request_id, response, thread_originator)
            .instrument(tracing::info_span!(
                "app_server.thread_start.send_response",
                otel.name = "app_server.thread_start.send_response",
            ))
            .await;

        listener_task_context
            .outgoing
            .send_server_notification(ServerNotification::ThreadStarted(notif))
            .instrument(tracing::info_span!(
                "app_server.thread_start.notify_started",
                otel.name = "app_server.thread_start.notify_started",
            ))
            .await;
        session_telemetry.record_startup_phase(
            "thread_start_total",
            thread_start_started_at.elapsed(),
            Some("ready"),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_thread_config_overrides(
        &self,
        model: Option<String>,
        model_provider: Option<String>,
        service_tier: Option<Option<String>>,
        cwd: Option<String>,
        runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
        approval_policy: Option<codex_app_server_protocol_types::AskForApproval>,
        sandbox: Option<SandboxMode>,
        permission_profile: Option<PermissionProfile>,
        permissions: Option<String>,
        base_instructions: Option<String>,
        developer_instructions: Option<String>,
        personality: Option<Personality>,
    ) -> ConfigOverrides {
        let sandbox_mode = if permission_profile.is_some() {
            None
        } else {
            sandbox.map(SandboxMode::to_core)
        };
        ConfigOverrides {
            model,
            model_provider,
            service_tier,
            cwd: cwd.map(PathBuf::from),
            workspace_roots: runtime_workspace_roots,
            default_permissions: permissions,
            permission_profile,
            approval_policy: approval_policy
                .map(codex_app_server_protocol_types::AskForApproval::to_core),
            sandbox_mode,
            base_instructions,
            developer_instructions,
            personality,
            ..Default::default()
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Archive is an exclusive thread-list mutation; hold the permit until it completes"
    )]
    async fn thread_archive_inner(
        &self,
        thread_id: ThreadId,
        archived_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadArchiveResponse, JSONRPCErrorError> {
        let _thread_list_state_permit = self.acquire_thread_list_state_permit().await;
        self.thread_archive_response(thread_id, archived_thread_ids, related_thread_ids)
            .await
    }

    async fn thread_archive_response(
        &self,
        thread_id: ThreadId,
        archived_thread_ids: &mut Vec<ThreadId>,
        related_thread_ids: &mut Vec<ThreadId>,
    ) -> Result<ThreadArchiveResponse, JSONRPCErrorError> {
        // Reuse deletion's reversible admission fence. Never commit it: an
        // archived thread must remain resumable after unarchive.
        let (_archive_fence, thread_ids) = self
            .thread_manager
            .begin_agent_subtree_removal_if_covered(thread_id)
            .await
            .map_err(|err| internal_error(format!("failed to fence subtree archive: {err}")))?;
        // Keep one sentinel member over the bound so the delivery owner
        // can distinguish an oversized subtree from a smaller complete set.
        related_thread_ids.extend(
            thread_ids
                .iter()
                .take(super::thread_list_state::MAX_SUBTREE_DELIVERY_KEYS + 1)
                .copied(),
        );
        let root = self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .map_err(|err| thread_store_archive_error("archive", err))?;
        if root.archived_at.is_none() {
            self.prepare_thread_for_archive(thread_id).await?;
            self.thread_store
                .archive_thread(StoreArchiveThreadParams { thread_id })
                .await
                .map_err(|err| thread_store_archive_error("archive", err))?;
            archived_thread_ids.push(thread_id);
        }

        // Read-only preflights can overlap. Keep the retirement, store writes
        // and partial-success receipts in their original subtree order.
        let mut preflights = futures::stream::iter(thread_ids.into_iter().skip(1).rev())
            .map(|descendant_thread_id| async move {
                let result = self
                    .thread_store
                    .read_thread(StoreReadThreadParams {
                        thread_id: descendant_thread_id,
                        include_archived: true,
                        include_history: false,
                    })
                    .await;
                (descendant_thread_id, result)
            })
            .buffered(SUBTREE_PREFLIGHT_CONCURRENCY);
        let mut failures = Vec::new();
        while let Some((descendant_thread_id, preflight)) = preflights.next().await {
            let result = async {
                let descendant =
                    preflight.map_err(|err| thread_store_archive_error("archive", err))?;
                if descendant.archived_at.is_some() {
                    return Ok(false);
                }
                self.prepare_thread_for_archive(descendant_thread_id).await?;
                self.thread_store
                    .archive_thread(StoreArchiveThreadParams {
                        thread_id: descendant_thread_id,
                    })
                    .await
                    .map_err(|err| thread_store_archive_error("archive", err))?;
                Ok::<_, JSONRPCErrorError>(true)
            }
            .await;
            match result {
                Ok(true) => archived_thread_ids.push(descendant_thread_id),
                Ok(false) => {}
                Err(error) => {
                    warn!(%descendant_thread_id, message = %error.message,
                        "spawned descendant archive incomplete");
                    failures.push(serde_json::json!({
                        "threadId": descendant_thread_id.to_string(),
                        "message": error.message,
                    }));
                }
            }
        }
        if !failures.is_empty() {
            let failed_thread_ids = failures
                .iter()
                .filter_map(|failure| failure.get("threadId").cloned())
                .collect::<Vec<_>>();
            let mut error = internal_error(
                "subtree archive incomplete; retry thread/archive to finish remaining descendants",
            );
            error.data = Some(serde_json::json!({
                "reason": "partialArchive",
                "archivedThreadIds": archived_thread_ids,
                "failedThreadIds": failed_thread_ids,
                "failures": failures,
                "retryable": true,
            }));
            return Err(error);
        }
        Ok(ThreadArchiveResponse {})
    }

    pub(super) async fn state_db_spawn_subtree_thread_ids(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<ThreadId>, JSONRPCErrorError> {
        self.thread_manager
            .list_agent_subtree_thread_ids(thread_id)
            .await
            .map_err(|err| {
                internal_error(format!(
                    "failed to list spawned descendants for thread id {thread_id}: {err}"
                ))
            })
    }

    pub(crate) async fn thread_increment_elicitation(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadIncrementElicitationParams,
    ) -> Result<ThreadIncrementElicitationResponse, JSONRPCErrorError> {
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        let lease_id = Uuid::now_v7().to_string();
        let lease = OutOfBandElicitationLeaseKey::new(request_id.connection_id, lease_id.clone());
        let count = self
            .thread_state_manager
            .acquire_out_of_band_elicitation_lease(thread_id, lease, &thread, params.hold_dispatch)
            .await
            .map_err(|err| match err {
                CodexErr::InvalidRequest(message) => invalid_request(message),
                err => internal_error(format!(
                    "failed to acquire out-of-band elicitation lease: {err}"
                )),
            })?;
        Ok(ThreadIncrementElicitationResponse {
            lease_id,
            count,
            paused: count > 0,
        })
    }

    pub(crate) async fn thread_decrement_elicitation(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadDecrementElicitationParams,
    ) -> Result<ThreadDecrementElicitationResponse, JSONRPCErrorError> {
        let ThreadDecrementElicitationParams {
            thread_id,
            lease_id,
        } = params;
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let lease = OutOfBandElicitationLeaseKey::new(request_id.connection_id, lease_id);
        let released_count = self
            .thread_state_manager
            .release_out_of_band_elicitation_lease(thread_id, &lease)
            .await;
        let count = match released_count {
            Some(count) => count,
            None => self
                .thread_manager
                .get_thread(thread_id)
                .await
                .map_or(0, |thread| {
                    thread.active_out_of_band_elicitation_lease_count()
                }),
        };
        Ok(ThreadDecrementElicitationResponse {
            count,
            paused: count > 0,
        })
    }

    async fn thread_set_name_response_inner(
        &self,
        thread_id: ThreadId,
        name: String,
    ) -> Result<(ThreadSetNameResponse, ThreadNameUpdatedNotification), JSONRPCErrorError>
    {
        self.thread_manager
            .update_thread_metadata(
                thread_id,
                StoreThreadMetadataPatch {
                    name: Some(Some(name.clone())),
                    ..Default::default()
                },
                /*include_archived*/ false,
            )
            .await
            .map_err(|err| core_thread_write_error("set thread name", err))?;

        Ok((
            ThreadSetNameResponse {},
            ThreadNameUpdatedNotification {
                thread_id: thread_id.to_string(),
                thread_name: Some(name),
            },
        ))
    }

    pub(crate) async fn thread_metadata_update(
        &self,
        params: ThreadMetadataUpdateParams,
    ) -> Result<ThreadMetadataUpdateResponse, JSONRPCErrorError> {
        let ThreadMetadataUpdateParams {
            thread_id,
            project_id,
            git_info,
        } = params;
        let thread_uuid = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let thread_id = thread_uuid.to_string();

        if let Some(project_id) = project_id.as_ref()
            && !project_id.is_empty()
        {
            let project = self
                .thread_store
                .read_project(project_id.clone())
                .await
                .map_err(|err| match err {
                    ThreadStoreError::Unsupported { operation } => {
                        unsupported_thread_store_operation(operation)
                    }
                    err => internal_error(format!("failed to read project: {err}")),
                })?;
            if project.is_none() {
                return Err(invalid_request(format!("project not found: {project_id}")));
            }
        }

        if git_info.is_none() && project_id.is_none() {
            return Err(invalid_request(
                "thread metadata update must include at least one field",
            ));
        }

        let git_info = git_info
            .map(
                |ThreadMetadataGitInfoUpdateParams {
                     sha,
                     branch,
                     origin_url,
                 }| {
                    if sha.is_none() && branch.is_none() && origin_url.is_none() {
                        return Err(invalid_request("gitInfo must include at least one field"));
                    }

                    Ok(StoreGitInfoPatch {
                        sha: Self::normalize_thread_metadata_git_field(sha, "gitInfo.sha")?,
                        branch: Self::normalize_thread_metadata_git_field(
                            branch,
                            "gitInfo.branch",
                        )?,
                        origin_url: Self::normalize_thread_metadata_git_field(
                            origin_url,
                            "gitInfo.originUrl",
                        )?,
                    })
                },
            )
            .transpose()?;

        let project_update: StoreClearableField<String> = if let Some(project_id) = project_id {
            if project_id.is_empty() {
                Some(None)
            } else {
                Some(Some(project_id))
            }
        } else {
            None
        };
        let delivery = self.thread_list_state_permit.acquire_mutation_delivery().await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        let updated_thread = self
            .background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let previous_project_id = if project_update.is_some() {
                        Some(
                            processor
                                .thread_store
                                .read_thread(StoreReadThreadParams {
                                    thread_id: thread_uuid,
                                    include_archived: true,
                                    include_history: false,
                                })
                                .await
                                .map_err(|err| match err {
                                    ThreadStoreError::ThreadNotFound { .. } => {
                                        invalid_request(format!("thread not found: {thread_id}"))
                                    }
                                    ThreadStoreError::Unsupported { operation } => {
                                        unsupported_thread_store_operation(operation)
                                    }
                                    err => internal_error(format!("failed to read thread metadata: {err}")),
                                })?
                                .project_id,
                        )
                    } else {
                        None
                    };
                    let patch = StoreThreadMetadataPatch {
                        git_info,
                        project_id: project_update.clone(),
                        ..Default::default()
                    };
                    let update_result = processor
                        .thread_manager
                        .update_thread_metadata(thread_uuid, patch, /*include_archived*/ true)
                        .await;
                    drop(permit);
                    let committed_project_id = match &update_result {
                        Ok(updated_thread) => {
                            project_update.as_ref().map(|_| &updated_thread.project_id)
                        }
                        // The requested project field is in the committed SQLite patch
                        // even if the compatibility write has no receipt.
                        Err(CodexErr::GitCompatibilityPending { .. }) => project_update.as_ref(),
                        Err(_) => None,
                    };
                    if let Some(project_id) = committed_project_id
                        && previous_project_id.as_ref() != Some(project_id)
                    {
                        processor
                            .outgoing
                            .send_server_notification(ServerNotification::ThreadProjectUpdated(
                                ThreadProjectUpdatedNotification {
                                    thread_id: thread_id.clone(),
                                    project_id: project_id.clone(),
                                },
                            ))
                            .await;
                    }
                    update_result
                        .map_err(|err| core_thread_write_error("update thread metadata", err))
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("thread metadata update task failed: {error}")))??;
        let (mut thread, _) = thread_from_stored_thread(
            updated_thread,
            self.config.model_provider_id.as_str(),
            &self.config.cwd,
        );
        if let Ok(loaded_thread) = self.thread_manager.get_thread(thread_uuid).await {
            thread.session_id = loaded_thread.session_configured().session_id.to_string();
        }
        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );

        Ok(ThreadMetadataUpdateResponse { thread })
    }

    fn normalize_thread_metadata_git_field(
        value: Option<Option<String>>,
        name: &str,
    ) -> Result<Option<Option<String>>, JSONRPCErrorError> {
        match value {
            Some(Some(value)) => {
                let value = value.trim().to_string();
                if value.is_empty() {
                    return Err(invalid_request(format!("{name} must not be empty")));
                }
                Ok(Some(Some(value)))
            }
            Some(None) => Ok(Some(None)),
            None => Ok(None),
        }
    }

    async fn thread_unarchive_inner(
        &self,
        thread_id: ThreadId,
    ) -> Result<(ThreadUnarchiveResponse, ThreadUnarchivedNotification), JSONRPCErrorError> {
        let (response, thread_id) = self.thread_unarchive_response(thread_id).await?;
        Ok((response, ThreadUnarchivedNotification { thread_id }))
    }

    async fn thread_unarchive_response(
        &self,
        thread_id: ThreadId,
    ) -> Result<(ThreadUnarchiveResponse, String), JSONRPCErrorError> {
        let fallback_provider = self.config.model_provider_id.clone();
        let stored_thread = self
            .thread_store
            .unarchive_thread(StoreArchiveThreadParams { thread_id })
            .await
            .map_err(|err| thread_store_archive_error("unarchive", err))?;
        let (mut thread, _) =
            thread_from_stored_thread(stored_thread, fallback_provider.as_str(), &self.config.cwd);

        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );
        let thread_id = thread.id.clone();
        Ok((ThreadUnarchiveResponse { thread }, thread_id))
    }

    async fn thread_rollback_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadRollbackParams {
            thread_id,
            num_turns,
        } = params;

        if num_turns == 0 {
            return Err(invalid_request("numTurns must be >= 1"));
        }

        let (thread_id, thread) = self.load_thread(&thread_id).await?;

        let reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_id).await;
            thread_state
                .lock()
                .await
                .reserve_rollback(request_id.clone())
        };
        let Some(reservation) = reservation else {
            return Err(invalid_request(
                "rollback already in progress for this thread",
            ));
        };

        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::ThreadRollback { num_turns },
        )
        .await
        .map_err(|err| internal_error(format!("failed to start rollback: {err}")))?;
        // Core enqueue is the last suspension in submit_core_op. Transfer the
        // reservation to the rollback event owner in the same poll; cancelling
        // earlier instead invalidates it synchronously through the drop guard.
        reservation.disarm();
        Ok(())
    }

    pub(crate) async fn thread_compact_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadCompactStartParams,
    ) -> Result<ThreadCompactStartResponse, JSONRPCErrorError> {
        let ThreadCompactStartParams { thread_id } = params;

        let (_, thread) = self.load_thread(&thread_id).await?;
        let turn_id = self
            .submit_core_op(request_id, thread.as_ref(), Op::Compact)
            .await
            .map_err(|err| internal_error(format!("failed to start compaction: {err}")))?;
        Ok(ThreadCompactStartResponse {
            turn_id: Some(turn_id),
        })
    }

    pub(crate) async fn thread_background_terminals_clean(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadBackgroundTerminalsCleanParams,
    ) -> Result<ThreadBackgroundTerminalsCleanResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsCleanParams { thread_id } = params;

        let (_, thread) = self.load_thread(&thread_id).await?;
        thread
            .clean_background_terminals(self.request_trace_context(request_id).await)
            .await
            .map_err(|err| {
                internal_error(format!("failed to clean background terminals: {err}"))
            })?;
        Ok(ThreadBackgroundTerminalsCleanResponse {})
    }

    pub(crate) async fn thread_background_terminals_list(
        &self,
        params: ThreadBackgroundTerminalsListParams,
    ) -> Result<ThreadBackgroundTerminalsListResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsListParams {
            thread_id,
            cursor,
            limit,
        } = params;

        let (_, thread) = self.load_thread(&thread_id).await?;
        let terminals = thread
            .list_background_terminals()
            .await
            .into_iter()
            .map(thread_background_terminal_from_core)
            .collect::<Vec<_>>();

        let (data, next_cursor) = paginate_background_terminals(&terminals, cursor, limit)?;

        Ok(ThreadBackgroundTerminalsListResponse { data, next_cursor })
    }

    pub(crate) async fn thread_background_terminals_terminate(
        &self,
        params: ThreadBackgroundTerminalsTerminateParams,
    ) -> Result<ThreadBackgroundTerminalsTerminateResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsTerminateParams {
            thread_id,
            process_id,
        } = params;
        let process_id = process_id.parse::<u32>().map_err(|err| {
            invalid_request(format!("invalid background terminal process id: {err}"))
        })?;

        let (_, thread) = self.load_thread(&thread_id).await?;
        let terminated = thread.terminate_background_terminal(process_id).await;
        Ok(ThreadBackgroundTerminalsTerminateResponse { terminated })
    }

    pub(crate) async fn thread_shell_command(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadShellCommandParams,
    ) -> Result<ThreadShellCommandResponse, JSONRPCErrorError> {
        let ThreadShellCommandParams { thread_id, command } = params;
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(invalid_request("command must not be empty"));
        }
        let (_, thread) = self.load_thread(&thread_id).await?;
        match thread.primary_environment_has_shell().await {
            None => return Err(internal_error("thread has no selected environment")),
            Some(false) => {
                return Err(internal_error(
                    "shell is unavailable in the selected environment",
                ));
            }
            Some(true) => {}
        }
        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::RunUserShellCommand { command },
        )
        .await
        .map_err(|err| internal_error(format!("failed to start shell command: {err}")))?;
        Ok(ThreadShellCommandResponse {})
    }

    async fn refresh_loaded_thread_statuses(&self, threads: &mut [Thread]) {
        let thread_ids = threads.iter().map(|thread| thread.id.clone()).collect();
        let statuses = self
            .thread_watch_manager
            .loaded_statuses_for_threads(thread_ids)
            .await;
        for thread in threads {
            if let Some(status) = statuses.get(&thread.id) {
                thread.status = status.clone();
            }
        }
    }

    pub(crate) async fn thread_list(
        &self,
        params: ThreadListParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<ThreadListResponse, JSONRPCErrorError> {
        let ThreadListParams {
            cursor,
            limit,
            sort_key,
            sort_direction,
            model_providers,
            source_kinds,
            archived,
            project_id,
            cwd,
            use_state_db_only,
            search_term,
            parent_thread_id,
            ancestor_thread_id,
        } = params;
        if project_id.is_some() && !self.thread_store.supports_projects() {
            return Err(unsupported_thread_store_operation("projects"));
        }
        if let Some(Some(id)) = project_id.as_ref() {
            if id.is_empty() {
                return Err(crate::error_code::invalid_params(
                    "projectId must not be empty",
                ));
            }
            match self.thread_store.read_project(id.clone()).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(crate::error_code::invalid_params(format!(
                        "project not found: {id}"
                    )));
                }
                Err(err) => return Err(internal_error(format!("failed to read project: {err}"))),
            }
        }
        if project_id.is_some() && use_state_db_only == Some(false) {
            return Err(invalid_request(
                "project-filtered thread listing requires state DB storage",
            ));
        }
        let cwd_filters = normalize_thread_list_cwd_filters(cwd)?;
        let relation_filter = match (parent_thread_id, ancestor_thread_id) {
            (Some(_), Some(_)) => {
                return Err(invalid_request(
                    "parentThreadId and ancestorThreadId are mutually exclusive",
                ));
            }
            (Some(parent_thread_id), None) => Some(StoreThreadRelationFilter::DirectChildrenOf(
                ThreadId::from_string(&parent_thread_id)
                    .map_err(|err| invalid_request(format!("invalid parent thread id: {err}")))?,
            )),
            (None, Some(ancestor_thread_id)) => Some(StoreThreadRelationFilter::DescendantsOf(
                ThreadId::from_string(&ancestor_thread_id)
                    .map_err(|err| invalid_request(format!("invalid ancestor thread id: {err}")))?,
            )),
            (None, None) => None,
        };
        if relation_filter.is_some() && use_state_db_only == Some(false) {
            return Err(invalid_request(
                "relationship-filtered thread listing does not support scan-and-repair storage",
            ));
        }

        let requested_page_size = thread_page_size(limit);
        let store_sort_key = thread_store_sort_key(sort_key);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let (stored_threads, next_cursor, backwards_cursor) = self
            .list_threads_common(
                requested_page_size,
                cursor,
                store_sort_key,
                sort_direction,
                ThreadListFilters {
                    project_id,
                    model_providers,
                    source_kinds,
                    archived: archived.unwrap_or(false),
                    cwd_filters,
                    search_term,
                    use_state_db_only,
                    relation_filter,
                },
                diagnostic_operation,
            )
            .await?;
        let mut threads = Vec::with_capacity(stored_threads.len());
        let fallback_provider = self.config.model_provider_id.clone();

        for stored_thread in stored_threads {
            let (thread, _) = thread_from_stored_thread(
                stored_thread,
                fallback_provider.as_str(),
                &self.config.cwd,
            );
            threads.push(thread);
        }
        let status_observation = request_phase_observation(diagnostic_operation, "thread_list_status_hydration");
        self.refresh_loaded_thread_statuses(&mut threads).await;
        if let Some(observation) = status_observation {
            observation.finish("completed", serde_json::Value::Null);
        }
        Ok(ThreadListResponse {
            data: threads,
            next_cursor,
            backwards_cursor,
        })
    }

    pub(crate) async fn thread_search(
        &self,
        params: ThreadSearchParams,
    ) -> Result<ThreadSearchResponse, JSONRPCErrorError> {
        // Content-free, opt-in observation of the actual public search owner.
        // The disabled path does not read the clock or format query/thread data.
        let observed_at = tracing::enabled!(target: "codex_storage_search", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let ThreadSearchParams {
            cursor,
            limit,
            sort_key,
            sort_direction,
            source_kinds,
            archived,
            search_term,
        } = params;
        let search_term = search_term.trim().to_string();
        let search_term = (!search_term.is_empty())
            .then_some(search_term)
            .ok_or_else(|| invalid_request("thread/search requires a non-empty searchTerm"))?;
        let requested_page_size = thread_page_size(limit);
        let store_sort_key = thread_store_sort_key(sort_key);
        let store_sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let (allowed_sources, source_kind_filter) = compute_source_filters(source_kinds);
        let mut cursor_obj = cursor;
        let mut remaining = requested_page_size;
        let mut search_results = Vec::with_capacity(requested_page_size);
        let mut next_cursor = None;
        let mut store_search_calls = 0_u64;

        // A selective post-filter can discard every row in a storage page.
        // Return its exact continuation instead of walking the entire catalog.
        for _ in 0..MAX_STORAGE_PAGES_PER_LIST_RPC {
            store_search_calls += 1;
            let page = self
                .thread_store
                .search_threads(StoreSearchThreadsParams {
                    page_size: remaining.min(THREAD_PAGE_MAX_LIMIT),
                    cursor: cursor_obj.clone(),
                    sort_key: store_sort_key,
                    sort_direction: thread_store_sort_direction(store_sort_direction),
                    allowed_sources: allowed_sources.clone(),
                    archived: archived.unwrap_or(false),
                    search_term: search_term.clone(),
                })
                .await
                .map_err(thread_store_list_error)
                .and_then(|page| {
                    ensure_thread_page_cursor_advances(
                        cursor_obj.as_deref(),
                        page.next_cursor.as_deref(),
                    )?;
                    Ok(page)
                })
                .inspect_err(|_| {
                    if let Some(started) = observed_at {
                        tracing::trace!(target: "codex_storage_search", stage = "thread_search",
                            success = false, store_search_calls, returned_rows = 0_u64,
                            elapsed_us = started.elapsed().as_micros() as u64);
                    }
                })?;

            for result in page.items {
                let source = with_thread_spawn_agent_metadata(
                    result.thread.source.clone(),
                    result.thread.agent_nickname.clone(),
                    result.thread.agent_role.clone(),
                );
                if source_kind_filter
                    .as_ref()
                    .is_none_or(|filter| source_kind_matches(&source, filter))
                {
                    search_results.push(result);
                    if search_results.len() >= requested_page_size {
                        break;
                    }
                }
            }

            remaining = requested_page_size.saturating_sub(search_results.len());
            next_cursor = page.next_cursor;
            if remaining == 0 || page.stop_refill_at_window_boundary {
                break;
            }

            let Some(cursor_val) = next_cursor.clone() else {
                break;
            };
            cursor_obj = Some(cursor_val);
        }

        let backwards_cursor = search_results.first()
            .and_then(|result| result.backwards_cursor.clone());
        let fallback_provider = self.config.model_provider_id.clone();
        let mut threads = Vec::with_capacity(search_results.len());
        let mut snippets = Vec::with_capacity(search_results.len());
        for result in search_results {
            let (thread, _) = thread_from_stored_thread(
                result.thread,
                fallback_provider.as_str(),
                &self.config.cwd,
            );
            threads.push(thread);
            snippets.push(result.snippet);
        }
        self.refresh_loaded_thread_statuses(&mut threads).await;
        let data: Vec<_> = threads
            .into_iter()
            .zip(snippets)
            .map(|(thread, snippet)| ThreadSearchResult { thread, snippet })
            .collect();

        if let Some(started) = observed_at {
            tracing::trace!(target: "codex_storage_search", stage = "thread_search",
                success = true, store_search_calls, returned_rows = data.len() as u64,
                elapsed_us = started.elapsed().as_micros() as u64);
        }
        Ok(ThreadSearchResponse {
            data,
            next_cursor,
            backwards_cursor,
        })
    }

    pub(crate) async fn thread_loaded_list(
        &self,
        params: ThreadLoadedListParams,
    ) -> Result<ThreadLoadedListResponse, JSONRPCErrorError> {
        let ThreadLoadedListParams { cursor, limit } = params;
        let cursor = cursor
            .map(|cursor| {
                ThreadId::from_string(&cursor)
                    .map(|id| id.to_string())
                    .map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
            })
            .transpose()?;
        let mut data: Vec<String> = self
            .thread_manager
            .list_thread_ids()
            .await
            .into_iter()
            .map(|thread_id| thread_id.to_string())
            .collect();

        if data.is_empty() {
            return Ok(ThreadLoadedListResponse {
                data,
                next_cursor: None,
            });
        }

        data.sort();
        let total = data.len();
        let start = match cursor {
            Some(cursor) => match data.binary_search(&cursor) {
                Ok(idx) => idx + 1,
                Err(idx) => idx,
            },
            None => 0,
        };

        let effective_limit = limit.map_or(total, |limit| limit.max(1) as usize);
        let end = start.saturating_add(effective_limit).min(total);
        let page = if start == 0 && end == total {
            data
        } else {
            let mut page = Vec::with_capacity(end - start);
            page.extend(data.into_iter().skip(start).take(end - start));
            page
        };
        let next_cursor = page.last().filter(|_| end < total).cloned();

        Ok(ThreadLoadedListResponse {
            data: page,
            next_cursor,
        })
    }

    pub(crate) async fn thread_read(
        &self,
        params: ThreadReadParams,
    ) -> Result<ThreadReadResponse, JSONRPCErrorError> {
        let ThreadReadParams {
            thread_id,
            include_turns,
        } = params;

        let thread_uuid = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .read_thread_view(thread_uuid, include_turns)
            .await
            .map_err(thread_read_view_error)?;
        Ok(ThreadReadResponse { thread })
    }

    pub(crate) async fn thread_command_output_read(
        &self,
        params: ThreadCommandOutputReadParams,
    ) -> Result<ThreadCommandOutputReadResponse, JSONRPCErrorError> {
        use ThreadCommandOutputReadStatus::{Available, Incomplete, Unavailable};

        let ThreadCommandOutputReadParams {
            thread_id,
            turn_id,
            item_id,
            cursor,
        } = params;
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let no_data = |status| ThreadCommandOutputReadResponse {
            status,
            data_base64: None,
            next_cursor: None,
            capture_complete: None,
        };
        let (cursor_owner, expected_sha256, offset) = match cursor.as_deref() {
            None => (None, None, 0),
            Some(cursor) => {
                let invalid_cursor = || invalid_request("invalid command output cursor");
                if cursor.len() > 128 {
                    return Err(invalid_cursor());
                }
                let (owner, rest) = cursor.split_once(':').ok_or_else(invalid_cursor)?;
                let (sha256, offset) = rest.split_once(':').ok_or_else(invalid_cursor)?;
                let offset = offset.parse::<u64>().map_err(|_| invalid_cursor())?;
                if owner.len() != 36
                    || sha256.len() != 64
                    || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || offset == 0
                {
                    return Err(invalid_cursor());
                }
                (Some(owner), Some(sha256), offset)
            }
        };

        // Resolve through the live projection or the same turn-scoped durable
        // projection as thread/items/list. A cursor alone is never authority.
        let Some(artifact_id) = self
            .command_output_artifact_id(thread_id, &turn_id, &item_id)
            .await?
        else {
            return Ok(no_data(Unavailable));
        };
        if cursor_owner.is_some_and(|owner| owner != artifact_id) {
            return Ok(no_data(Incomplete));
        }
        let page = read_retained_command_output_page(
            self.config.codex_home.as_path(),
            &thread_id.to_string(),
            &artifact_id,
            offset,
            expected_sha256,
        )
        .await;
        Ok(match page {
            RetainedCommandOutputPage::Available {
                bytes,
                source_sha256,
                next_offset,
                capture_complete,
            } => ThreadCommandOutputReadResponse {
                status: Available,
                data_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                capture_complete: Some(capture_complete),
                next_cursor: next_offset
                    .map(|offset| format!("{artifact_id}:{source_sha256}:{offset}")),
            },
            RetainedCommandOutputPage::Incomplete => no_data(Incomplete),
            RetainedCommandOutputPage::Unavailable => no_data(Unavailable),
        })
    }

    async fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
    ) -> Result<Option<String>, JSONRPCErrorError> {
        let registered = self.thread_state_manager.existing_thread_state(thread_id).await;
        let live_in_progress = if let Some(state) = registered.as_ref() {
            let state = state.lock().await;
            if let Some(artifact_id) = state.command_output_artifact_id(turn_id, item_id) {
                return Ok(Some(artifact_id.to_owned()));
            }
            state.in_progress_turn_id().is_some()
        } else {
            false
        };
        if !live_in_progress {
            match self
                .thread_store
                .command_output_artifact_id(thread_id, turn_id.to_owned(), item_id.to_owned())
                .await
            {
                Ok(artifact_id) => return Ok(artifact_id),
                Err(ThreadStoreError::Unsupported { .. }) => {
                    // A revision can be supplied by a store with a native item
                    // projection. Only use reconstruction if that authoritative
                    // projection itself is unsupported.
                    if registered.is_none()
                        && let Ok(Some(revision)) = self.thread_store.history_revision(thread_id).await
                        && matches!(
                            self.thread_store
                                .list_items(StoreListItemsParams {
                                    thread_id,
                                    turn_id: Some(turn_id.to_owned()),
                                    include_archived: true,
                                    cursor: None,
                                    page_size: 1,
                                    sort_direction: StoreSortDirection::Desc,
                                })
                                .await,
                            Err(ThreadStoreError::Unsupported { .. })
                        )
                    {
                        let projection = self
                            .history_projection_at_revision(thread_id, "thread/items/list", revision)
                            .await?;
                        return Ok(projection
                            .lock()
                            .await
                            .command_output_artifact_id(turn_id, item_id)
                            .map(str::to_owned));
                    }
                }
                // A live writer without a persisted rollout still needs the
                // same materialization/error handling as thread/items/list.
                Err(ThreadStoreError::ThreadNotFound { thread_id: missing })
                    if missing == thread_id
                        && self.thread_manager.get_thread(thread_id).await.is_ok() => {}
                Err(err) => {
                    return Err(thread_read_view_error(thread_list_history_load_error(
                        thread_id,
                        "thread/items/list",
                        err,
                    )));
                }
            }
        }
        let mut cursor = None;
        loop {
            let page = self
                .thread_items_list(ThreadItemsListParams {
                    thread_id: thread_id.to_string(),
                    turn_id: Some(turn_id.to_owned()),
                    cursor,
                    limit: Some(100),
                    sort_direction: Some(SortDirection::Desc),
                })
                .await?;
            if let Some(item) = page.data.into_iter().find(|item| item.id() == item_id) {
                return Ok(match item {
                    ThreadItem::CommandExecution {
                        output_metadata: Some(metadata),
                        ..
                    } => metadata.raw_output_artifact_id,
                    _ => None,
                });
            }
            let Some(next_cursor) = page.next_cursor else {
                return Ok(None);
            };
            cursor = Some(next_cursor);
        }
    }

    /// Builds the API view for `thread/read` from persisted metadata plus optional live state.
    async fn read_thread_view(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
    ) -> Result<Thread, ThreadReadViewError> {
        let loaded_thread = self.thread_manager.get_thread(thread_id).await.ok();
        let mut thread = if include_turns {
            if let Some(loaded_thread) = loaded_thread.as_ref() {
                // Loaded thread with turns: use persisted metadata when it exists,
                // but reconstruct turns from the live ThreadStore history.
                let persisted_thread = self
                    .load_persisted_thread_for_read(thread_id, /*include_turns*/ false)
                    .await?;
                self.load_live_thread_view(
                    thread_id,
                    include_turns,
                    loaded_thread,
                    persisted_thread,
                )
                .await?
            } else if let Some(thread) = self
                .load_persisted_thread_for_read(thread_id, include_turns)
                .await?
            {
                // Unloaded thread with turns: load metadata and history together
                // from the ThreadStore.
                thread
            } else {
                return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                    message: format!("thread not found: {thread_id}"),
                    reason: ThreadErrorReason::NotFound,
                });
            }
        } else if let Some(thread) = self
            .load_persisted_thread_for_read(thread_id, include_turns)
            .await?
        {
            // Persisted metadata-only read: no live thread state is needed.
            thread
        } else if let Some(loaded_thread) = loaded_thread.as_ref() {
            // Loaded metadata-only read before persistence is materialized: build
            // the response from the live thread snapshot.
            self.load_live_thread_view(
                thread_id,
                include_turns,
                loaded_thread,
                /*persisted_thread*/ None,
            )
            .await?
        } else {
            return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!("thread not found: {thread_id}"),
                reason: ThreadErrorReason::NotFound,
            });
        };

        let listener_live_turn_id = if let Some(state) = self.thread_state_manager.existing_thread_state(thread_id).await {
            let state = state.lock().await;
            state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten()
        } else {
            None
        };
        let core_live_turn_id = if let Some(loaded_thread) = loaded_thread.as_ref() {
            if matches!(loaded_thread.agent_status().await, AgentStatus::Running) {
                loaded_thread.active_turn_id().await
            } else { None }
        } else {
            None
        };

        let thread_status = self
            .thread_watch_manager
            .loaded_status_for_thread(&thread.id)
            .await;

        set_thread_status_and_interrupt_stale_turns(
            &mut thread,
            thread_status,
            listener_live_turn_id.as_deref().or(core_live_turn_id.as_deref()),
        );
        Ok(thread)
    }

    async fn load_persisted_thread_for_read(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
    ) -> Result<Option<Thread>, ThreadReadViewError> {
        let fallback_provider = self.config.model_provider_id.as_str();
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: include_turns,
            })
            .await
        {
            Ok(stored_thread) => {
                let (mut thread, history) =
                    thread_from_stored_thread(stored_thread, fallback_provider, &self.config.cwd);
                if include_turns && let Some(history) = history {
                    thread.turns = project_thread_read_turns(history.items).await?;
                }
                Ok(Some(thread))
            }
            Err(ThreadStoreError::ThreadNotFound {
                thread_id: missing_thread_id,
            }) if missing_thread_id == thread_id => Ok(None),
            Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) if include_turns => {
                Err(thread_read_history_load_error(thread_id, err))
            }
            Err(ThreadStoreError::RolloutNotMaterialized { .. }) => {
                Err(ThreadReadViewError::ClassifiedInvalidRequest {
                    message: format!("thread {thread_id} is not materialized yet"),
                    reason: ThreadErrorReason::NotMaterialized,
                })
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                Err(ThreadReadViewError::InvalidRequest(message))
            }
            Err(ThreadStoreError::Unsupported { operation }) => {
                Err(ThreadReadViewError::Unsupported(operation))
            }
            Err(err) => Err(ThreadReadViewError::Internal(format!(
                "failed to read thread: {err}"
            ))),
        }
    }

    /// Builds a `thread/read` view from a loaded thread plus optional persisted metadata.
    async fn load_live_thread_view(
        &self,
        thread_id: ThreadId,
        include_turns: bool,
        loaded_thread: &CodexThread,
        persisted_thread: Option<Thread>,
    ) -> Result<Thread, ThreadReadViewError> {
        let config_snapshot = loaded_thread.config_snapshot().await;
        if include_turns && config_snapshot.ephemeral {
            return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                message: "ephemeral threads do not support includeTurns".to_string(),
                reason: ThreadErrorReason::EphemeralTurnsUnavailable,
            });
        }
        let fallback_thread =
            build_thread_from_loaded_snapshot(thread_id, &config_snapshot, loaded_thread);
        let has_persisted_metadata = persisted_thread.is_some();
        let mut thread = if let Some(mut thread) = persisted_thread {
            if thread.path.is_none() {
                thread.path = fallback_thread.path.clone();
            }
            thread.session_id.clone_from(&fallback_thread.session_id);
            thread.ephemeral = fallback_thread.ephemeral;
            thread
        } else {
            fallback_thread
        };
        if !has_persisted_metadata {
            // Keep a single persisted metadata snapshot when one was loaded.
            self.attach_thread_name(thread_id, &mut thread).await;
        }
        self.apply_thread_read_store_fields(thread_id, &mut thread, include_turns, loaded_thread)
            .await?;
        if config_snapshot.ephemeral {
            thread.project_id = self
                .thread_state_manager
                .volatile_project(thread_id, loaded_thread)
                .await;
        }
        Ok(thread)
    }

    async fn apply_thread_read_store_fields(
        &self,
        thread_id: ThreadId,
        thread: &mut Thread,
        include_turns: bool,
        loaded_thread: &CodexThread,
    ) -> Result<(), ThreadReadViewError> {
        if include_turns {
            let history = loaded_thread
                .load_history(/*include_archived*/ true)
                .await
                .map_err(|err| thread_read_history_load_error(thread_id, err))?;
            thread.turns = project_thread_read_turns(history.items).await?;
        }

        Ok(())
    }

    pub(crate) async fn thread_turns_list(
        &self,
        params: ThreadTurnsListParams,
    ) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
        let ThreadTurnsListParams {
            thread_id,
            cursor,
            limit,
            sort_direction,
            items_view,
        } = params;
        let thread_uuid = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Desc);
        let items_view = items_view.unwrap_or(TurnItemsView::Summary);
        let anchor = cursor
            .as_deref()
            .map(parse_thread_turns_cursor)
            .transpose()?;
        let thread_state = self
            .thread_state_manager
            .existing_thread_state(thread_uuid)
            .await;
        let indexed_live_in_progress = match thread_state.as_ref() {
            Some(state) => state.lock().await.in_progress_turn_id().is_some(),
            None => false,
        };
        if !indexed_live_in_progress {
            match self
                .thread_store
                .list_turns(StoreListTurnsParams {
                    thread_id: thread_uuid,
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: match sort_direction {
                        SortDirection::Asc => StoreSortDirection::Asc,
                        SortDirection::Desc => StoreSortDirection::Desc,
                    },
                    items_view: match items_view {
                        TurnItemsView::NotLoaded => StoreStoredTurnItemsView::NotLoaded,
                        TurnItemsView::Summary => StoreStoredTurnItemsView::Summary,
                        TurnItemsView::Full => StoreStoredTurnItemsView::Full,
                    },
                })
                .await
            {
                Ok(page) => {
                    let mut turns = page
                        .turns
                        .into_iter()
                        .map(|stored| {
                            if let Some(turn) = stored.materialized_turn {
                                return Ok(turn);
                            }
                            if let Some(metadata) = stored.metadata_json.as_deref() {
                                return serde_json::from_slice::<Turn>(metadata).map_err(|err| {
                                    internal_error(format!(
                                        "failed to deserialize stored turn {}: {err}",
                                        stored.turn_id
                                    ))
                                });
                            }

                            codex_rollout::ensure_rollout_source_integrity(&stored.items)
                                .map_err(|error| internal_error(error.to_string()))?;
                            let mut reconstructed =
                                build_legacy_api_turns_from_rollout_items(&stored.items);
                            if let Some(turn) = reconstructed
                                .drain(..)
                                .find(|turn| turn.id == stored.turn_id)
                            {
                                return Ok(turn);
                            }
                            Ok(Turn {
                                id: stored.turn_id,
                                items: Vec::new(),
                                items_view: match stored.items_view {
                                    StoreStoredTurnItemsView::NotLoaded => TurnItemsView::NotLoaded,
                                    StoreStoredTurnItemsView::Summary => TurnItemsView::Summary,
                                    StoreStoredTurnItemsView::Full => TurnItemsView::Full,
                                },
                                status: match stored.status {
                                    StoreStoredTurnStatus::Imported
                                    | StoreStoredTurnStatus::Completed => TurnStatus::Completed,
                                    StoreStoredTurnStatus::Interrupted => TurnStatus::Interrupted,
                                    StoreStoredTurnStatus::Failed => TurnStatus::Failed,
                                    StoreStoredTurnStatus::InProgress => TurnStatus::InProgress,
                                },
                                error: stored.error.map(|error| TurnError {
                                    message: error.message,
                                    codex_error_info: None,
                                    additional_details: error.additional_details,
                                }),
                                started_at: stored.started_at,
                                completed_at: stored.completed_at,
                                duration_ms: stored.duration_ms,
                                timing: None,
                                surfaced_result: None,
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let loaded_thread = self.thread_manager.get_thread(thread_uuid).await.ok();
                    let live_turn_id = match loaded_thread.as_ref() {
                        Some(thread) if matches!(thread.agent_status().await, AgentStatus::Running) => thread.active_turn_id().await,
                        _ => None,
                    };
                    normalize_thread_turns_status(
                        &mut turns,
                        live_turn_id.as_deref(),
                    );
                    apply_thread_turns_items_view(&mut turns, items_view);
                    return Ok(ThreadTurnsListResponse {
                        data: turns,
                        next_cursor: page.next_cursor,
                        backwards_cursor: page.backwards_cursor,
                    });
                }
                Err(ThreadStoreError::Unsupported { .. }) => {}
                // Store absence of a loaded thread means its rollout is not
                // materialized (or it is ephemeral); the live history path below
                // classifies that instead of reporting the thread as missing.
                Err(ThreadStoreError::ThreadNotFound {
                    thread_id: missing_thread_id,
                }) if missing_thread_id == thread_uuid
                    && self.thread_manager.get_thread(thread_uuid).await.is_ok() => {}
                Err(err) => {
                    return Err(thread_read_view_error(thread_list_history_load_error(
                        thread_uuid,
                        "thread/turns/list",
                        err,
                    )));
                }
            }
        }
        let thread_state = self
            .fallback_history_state(thread_uuid, "thread/turns/list", thread_state)
            .await?;
        let (indexed_page, indexed_live_in_progress, history_generation) = {
            let state = thread_state.lock().await;
            (
                state.indexed_turns_page(
                    anchor
                        .as_ref()
                        .map(|anchor| (anchor.turn_id.as_str(), anchor.include_anchor)),
                    page_size,
                    sort_direction,
                    items_view,
                ),
                state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten(),
                state.turn_index_history_generation(),
            )
        };
        let (mut page, indexed_live_in_progress) = match indexed_page {
            Ok(Some(page)) => (page, indexed_live_in_progress),
            Ok(None) => {
                let items = self
                    .load_thread_list_history(thread_uuid, "thread/turns/list")
                    .await
                    .map_err(thread_read_view_error)?;
                let prepared = tokio::task::spawn_blocking(move || {
                    crate::thread_state::ThreadState::prepare_turn_index(&items)
                })
                .await
                .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                let mut state = thread_state.lock().await;
                state
                    .try_seed_prepared_turn_index(prepared, history_generation)
                    .map_err(|()| {
                        invalid_request(
                            "thread history changed during pagination; retry the request",
                        )
                    })?;
                let page = state
                    .indexed_turns_page(
                        anchor
                            .as_ref()
                            .map(|anchor| (anchor.turn_id.as_str(), anchor.include_anchor)),
                        page_size,
                        sort_direction,
                        items_view,
                    )
                    .map_err(|()| {
                        invalid_request("invalid cursor: anchor turn is no longer present")
                    })?
                    .ok_or_else(|| internal_error("seeded turn index was not initialized"))?;
                (page, state.has_live_in_progress_turn().then(|| state.in_progress_turn_id().map(str::to_owned)).flatten())
            }
            Err(()) => {
                return Err(invalid_request(
                    "invalid cursor: anchor turn is no longer present",
                ));
            }
        };

        let loaded_thread = self.thread_manager.get_thread(thread_uuid).await.ok();
        let core_live_turn_id = match loaded_thread.as_ref() {
            Some(thread) if matches!(thread.agent_status().await, AgentStatus::Running) => thread.active_turn_id().await,
            _ => None,
        };
        let live_turn_id = indexed_live_in_progress.as_deref().or(core_live_turn_id.as_deref());
        normalize_thread_turns_status(&mut page.turns, live_turn_id);
        let backwards_cursor = page
            .turns
            .first()
            .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
            .transpose()?;
        let next_cursor = if page.more_turns_available {
            page.turns
                .last()
                .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
                .transpose()?
        } else {
            None
        };
        Ok(ThreadTurnsListResponse {
            data: page.turns,
            next_cursor,
            backwards_cursor,
        })
    }

    async fn initial_turns_page_for_thread(
        &self,
        thread_id: ThreadId,
        params: &ThreadResumeInitialTurnsPageParams,
    ) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
        self.thread_turns_list(ThreadTurnsListParams {
            thread_id: thread_id.to_string(),
            cursor: None,
            limit: params.limit,
            sort_direction: params.sort_direction,
            items_view: params.items_view,
        })
        .await
        .map(Into::into)
    }

    pub(crate) async fn thread_items_list(
        &self,
        params: ThreadItemsListParams,
    ) -> Result<ThreadItemsListResponse, JSONRPCErrorError> {
        let ThreadItemsListParams {
            thread_id,
            turn_id,
            cursor,
            limit,
            sort_direction,
        } = params;
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let page_size = thread_page_size(limit);
        let sort_direction = sort_direction.unwrap_or(SortDirection::Asc);
        let thread_state = self
            .thread_state_manager
            .existing_thread_state(thread_id)
            .await;
        let indexed_live_in_progress = match thread_state.as_ref() {
            Some(state) => state.lock().await.in_progress_turn_id().is_some(),
            None => false,
        };
        let stored_page = if indexed_live_in_progress {
            Err(ThreadStoreError::Unsupported {
                operation: "list_items_with_live_turn",
            })
        } else {
            self.thread_store
                .list_items(StoreListItemsParams {
                    thread_id,
                    turn_id: turn_id.clone(),
                    include_archived: true,
                    cursor: cursor.clone(),
                    page_size,
                    sort_direction: match sort_direction {
                        SortDirection::Asc => StoreSortDirection::Asc,
                        SortDirection::Desc => StoreSortDirection::Desc,
                    },
                })
                .await
        };
        let stored_page = match stored_page {
            Err(ThreadStoreError::ThreadNotFound { thread_id: missing })
                if missing == thread_id && self.thread_manager.get_thread(thread_id).await.is_ok() =>
            {
                Err(ThreadStoreError::Unsupported { operation: "list_items_unmaterialized" })
            }
            other => other,
        };
        let page = match stored_page {
            Ok(page) => page,
            Err(ThreadStoreError::Unsupported { .. }) => {
                // Stores without a durable projection, plus threads with a live
                // unflushed turn, use the shared rollback-aware index. Seed it
                // once, then serve every page incrementally.
                let anchor = cursor
                    .as_deref()
                    .map(parse_reconstructed_thread_items_cursor)
                    .transpose()?;
                let thread_state = self
                    .fallback_history_state(thread_id, "thread/items/list", thread_state)
                    .await?;
                let (indexed_page, history_generation) = {
                    let state = thread_state.lock().await;
                    (
                        state.indexed_items_page(
                            turn_id.as_deref(),
                            anchor.as_ref().map(|anchor| {
                                (
                                    anchor.turn_id.as_str(),
                                    anchor.item_id.as_str(),
                                    anchor.include_anchor,
                                )
                            }),
                            page_size,
                            sort_direction,
                        ),
                        state.turn_index_history_generation(),
                    )
                };
                let page = match indexed_page {
                    Ok(Some(page)) => page,
                    Ok(None) => {
                        let history = self
                            .load_thread_list_history(thread_id, "thread/items/list")
                            .await
                            .map_err(thread_read_view_error)?;
                        let prepared = tokio::task::spawn_blocking(move || {
                            crate::thread_state::ThreadState::prepare_turn_index(&history)
                        })
                        .await
                        .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                        let mut state = thread_state.lock().await;
                        state
                            .try_seed_prepared_turn_index(prepared, history_generation)
                            .map_err(|()| {
                                invalid_request(
                                    "thread history changed during pagination; retry the request",
                                )
                            })?;
                        state
                            .indexed_items_page(
                                turn_id.as_deref(),
                                anchor.as_ref().map(|anchor| {
                                    (
                                        anchor.turn_id.as_str(),
                                        anchor.item_id.as_str(),
                                        anchor.include_anchor,
                                    )
                                }),
                                page_size,
                                sort_direction,
                            )
                            .map_err(|()| {
                                invalid_request("invalid cursor: anchor item is no longer present")
                            })?
                            .ok_or_else(|| {
                                internal_error("seeded item index was not initialized")
                            })?
                    }
                    Err(()) => {
                        return Err(invalid_request(
                            "invalid cursor: anchor item is no longer present",
                        ));
                    }
                };
                let backwards_cursor = page
                    .items
                    .first()
                    .map(|entry| {
                        serialize_reconstructed_thread_items_cursor(
                            &entry.turn_id,
                            entry.item.id(),
                            /*include_anchor*/ true,
                        )
                    })
                    .transpose()?;
                let next_cursor = if page.more_items_available {
                    page.items
                        .last()
                        .map(|entry| {
                            serialize_reconstructed_thread_items_cursor(
                                &entry.turn_id,
                                entry.item.id(),
                                /*include_anchor*/ false,
                            )
                        })
                        .transpose()?
                } else {
                    None
                };
                return Ok(ThreadItemsListResponse {
                    data: page.items.into_iter().map(|entry| entry.item).collect(),
                    next_cursor,
                    backwards_cursor,
                });
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                return Err(invalid_request(message));
            }
            Err(err @ ThreadStoreError::ThreadNotFound { .. })
            | Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) => {
                return Err(thread_read_view_error(thread_list_history_load_error(
                    thread_id,
                    "thread/items/list",
                    err,
                )));
            }
            Err(err) => {
                return Err(internal_error(format!(
                    "failed to list thread items: {err}"
                )));
            }
        };
        let data =
            page.items
                .into_iter()
                .map(|item| {
                    if let Some(projected) = item.materialized_thread_item {
                        return Ok(projected);
                    }
                    serde_json::from_slice::<ThreadItem>(&item.materialized_thread_item_json)
                        .map_err(|err| {
                            internal_error(format!(
                                "failed to deserialize stored thread item {}: {err}",
                                item.item_key
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;

        Ok(ThreadItemsListResponse {
            data,
            next_cursor: page.next_cursor,
            backwards_cursor: page.backwards_cursor,
        })
    }

    async fn fallback_history_state(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
        existing: Option<HistoryProjection>,
    ) -> Result<HistoryProjection, JSONRPCErrorError> {
        if let Some(existing) = existing {
            return Ok(existing);
        }
        Ok(self
            .versioned_history_projection(thread_id, operation)
            .await?
            .unwrap_or_default())
    }

    // Only stores that can name immutable history generations may share
    // fallback projections across requests. In-flight pages own their chosen
    // snapshot; new pages re-read the revision before using any cached index.
    async fn versioned_history_projection(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
    ) -> Result<Option<HistoryProjection>, JSONRPCErrorError> {
        let Ok(Some(revision)) = self.thread_store.history_revision(thread_id).await else {
            // Preserve the underlying read's error classification and live
            // fallback when revision discovery is unavailable.
            return Ok(None);
        };
        self.history_projection_at_revision(thread_id, operation, revision)
            .await
            .map(Some)
    }

    async fn history_projection_at_revision(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
        revision: u64,
    ) -> Result<HistoryProjection, JSONRPCErrorError> {
        let (projection, evicted) = {
            let mut cache = self.fallback_history_projections.lock().await;
            if let Some(position) = cache
                .iter()
                .position(|entry| entry.thread_id == thread_id && entry.revision == revision)
            {
                let entry = cache.remove(position).expect("located cache entry");
                let projection = Arc::clone(&entry.projection);
                cache.push_back(entry);
                (projection, None)
            } else {
                let projection = SharedHistoryProjection::default();
                let evicted = if cache.len() >= MAX_FALLBACK_HISTORY_PROJECTIONS {
                    cache.pop_front()
                } else {
                    None
                };
                cache.push_back(FallbackHistoryProjection {
                    thread_id,
                    revision,
                    projection: Arc::clone(&projection),
                });
                (projection, evicted)
            }
        };
        // A large evicted projection need not be destroyed under cache admission.
        drop(evicted);
        let projection = projection
            .get_or_try_init(|| async {
                let history = self
                    .load_thread_list_history(thread_id, operation)
                    .await
                    .map_err(thread_read_view_error)?;
                let prepared = tokio::task::spawn_blocking(move || {
                    ThreadState::prepare_turn_index(&history)
                })
                .await
                .map_err(|error| internal_error(format!("thread history projection failed: {error}")))?;
                let changed = || invalid_request(
                    "thread history changed during pagination; retry the request",
                );
                if self.thread_store.history_revision(thread_id).await.ok().flatten()
                    != Some(revision)
                {
                    return Err(changed());
                }
                let mut state = ThreadState::default();
                let seed_generation = state.turn_index_history_generation();
                state
                    .try_seed_prepared_turn_index(prepared, seed_generation)
                    .map_err(|()| changed())?;
                Ok::<_, JSONRPCErrorError>(Arc::new(Mutex::new(state)))
            })
            .await?;
        Ok(Arc::clone(projection))
    }

    async fn load_thread_list_history(
        &self,
        thread_id: ThreadId,
        operation: &'static str,
    ) -> Result<Vec<RolloutItem>, ThreadReadViewError> {
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: true,
            })
            .await
        {
            Ok(stored_thread) => {
                let history = stored_thread.history.ok_or_else(|| {
                    ThreadReadViewError::Internal(format!(
                        "thread store did not return history for thread {thread_id}"
                    ))
                })?;
                codex_rollout::ensure_rollout_source_integrity(&history.items)
                    .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
                return Ok(history.items);
            }
            Err(ThreadStoreError::ThreadNotFound {
                thread_id: missing_thread_id,
            }) if missing_thread_id == thread_id => {}
            Err(err @ ThreadStoreError::RolloutNotMaterialized { .. }) => {
                return Err(thread_list_history_load_error(thread_id, operation, err));
            }
            Err(ThreadStoreError::InvalidRequest { message }) => {
                return Err(ThreadReadViewError::InvalidRequest(message));
            }
            Err(ThreadStoreError::Unsupported { operation }) => {
                return Err(ThreadReadViewError::Unsupported(operation));
            }
            Err(err) => {
                return Err(ThreadReadViewError::Internal(format!(
                    "failed to read thread: {err}"
                )));
            }
        }

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!("thread not loaded: {thread_id}"),
                reason: ThreadErrorReason::NotLoaded,
            })?;
        let config_snapshot = thread.config_snapshot().await;
        if config_snapshot.ephemeral {
            return Err(ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!("ephemeral threads do not support {operation}"),
                reason: ThreadErrorReason::EphemeralTurnsUnavailable,
            });
        }

        thread
            .load_history(/*include_archived*/ true)
            .await
            .and_then(|history| {
                codex_rollout::ensure_rollout_source_integrity(&history.items).map_err(
                    |error| ThreadStoreError::Conflict {
                        message: error.to_string(),
                    },
                )?;
                Ok(history.items)
            })
            .map_err(|err| thread_list_history_load_error(thread_id, operation, err))
    }

    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        let thread_ids = self
            .thread_state_manager
            .remove_connection(connection_id)
            .await;

        if let Some(queue) = &self.thread_queue_processor {
            queue.retire_connection(connection_id).await;
        }

        for thread_id in thread_ids {
            if self.thread_manager.get_thread(thread_id).await.is_err() {
                // Reconcile stale app-server bookkeeping when the thread has already been
                // removed from the core manager.
                self.finalize_thread_teardown(thread_id).await;
            }
        }
    }

    /// Best-effort: ensure initialized connections are subscribed to this thread.
    pub(crate) async fn try_attach_thread_listener(
        &self,
        thread_id: ThreadId,
        connection_ids: Vec<ConnectionId>,
    ) {
        let Some(thread_guard) = self
            .thread_manager
            .acquire_thread_created_thread(thread_id)
            .await
        else {
            return;
        };
        let thread = Arc::clone(thread_guard.thread());
        self.attach_created_thread_listeners(thread_id, thread, &connection_ids)
            .await;
        drop(thread_guard);
    }

    /// Handles one result from the thread-created broadcast receiver.
    ///
    /// Returns whether the receiver should remain active. Keeping the complete
    /// event policy here ensures every transport uses the same lag recovery and
    /// closed-channel behavior.
    pub(crate) async fn handle_thread_created_event(
        &self,
        event: Result<ThreadId, tokio::sync::broadcast::error::RecvError>,
        connection_ids: Vec<ConnectionId>,
    ) -> bool {
        match event {
            Ok(thread_id) => {
                self.try_attach_thread_listener(thread_id, connection_ids)
                    .await;
                true
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "thread_created receiver lagged; resyncing listeners"
                );
                self.resync_thread_listeners(connection_ids).await;
                true
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => false,
        }
    }

    /// Reconciles loaded thread instances whose creation broadcasts were missed.
    pub(crate) async fn resync_thread_listeners(&self, connection_ids: Vec<ConnectionId>) {
        for thread_id in self.thread_manager.list_thread_created_ids().await {
            let Some(thread_guard) = self
                .thread_manager
                .acquire_thread_created_thread(thread_id)
                .await
            else {
                continue;
            };
            let thread = Arc::clone(thread_guard.thread());
            self.attach_created_thread_listeners(thread_id, thread, &connection_ids)
                .await;
            drop(thread_guard);
        }
    }


    async fn attach_created_thread_listeners(
        &self,
        thread_id: ThreadId,
        thread: Arc<CodexThread>,
        connection_ids: &[ConnectionId],
    ) {
        // Listener attachment is idempotent and must be retried for the current
        // connection set after receiver lag or a duplicate creation event.
        if !connection_ids.is_empty() {
            self.attach_thread_listeners(thread_id, Arc::clone(&thread), connection_ids)
                .await;
        }
        // Every snapshotted recipient may have disconnected before attachment.
        // Reuse an attached listener or start one to own idle unloading.
        if let Err(error) = super::thread_lifecycle::supervise_unsubscribed_thread(
            self.listener_task_context(),
            thread_id,
            thread,
        )
        .await
        {
            warn!(
                "failed to supervise created thread {thread_id}: {}",
                error.message
            );
        }
    }

    async fn attach_thread_listeners(
        &self,
        thread_id: ThreadId,
        thread: Arc<CodexThread>,
        connection_ids: &[ConnectionId],
    ) {
        let config_snapshot = thread.config_snapshot().await;
        let loaded_thread = build_thread_from_snapshot(
            thread_id,
            thread.session_configured().session_id.to_string(),
            &config_snapshot,
            thread.rollout_path(),
            thread.fallback_metadata_timestamps(),
        );
        self.thread_watch_manager
            .upsert_thread(&loaded_thread)
            .await;
        let raw_events_enabled = if let Some(parent_thread_id) = config_snapshot.parent_thread_id {
            self.thread_state_manager
                .thread_state(parent_thread_id)
                .await
                .lock()
                .await
                .experimental_raw_events
        } else {
            false
        };

        for connection_id in connection_ids {
            log_listener_attach_result(
                self.ensure_conversation_listener_for_instance(
                    thread_id,
                    Arc::clone(&thread),
                    *connection_id,
                    raw_events_enabled,
                )
                .await,
                thread_id,
                *connection_id,
                "thread",
            );
        }
    }

    /// Resolve the selected rollout through the store, not the server process's
    /// current directory or physical file spelling. This is only a queue key:
    /// the handler still performs its normal authoritative reads and checks.
    pub(crate) async fn prepare_thread_path_identity(
        &self,
        path: PathBuf,
        explicit_resume_id: Option<ThreadId>,
    ) -> Result<ThreadId, JSONRPCErrorError> {
        static RESOLVERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
        let permit = tokio::time::timeout(
            TIMEOUT,
            Arc::clone(RESOLVERS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4))))
                .acquire_owned(),
        )
        .await
        .map_err(|_| invalid_request("thread path preparation admission timed out"))?
        .map_err(|_| internal_error("thread path preparation capacity closed"))?;
        let thread_manager = Arc::clone(&self.thread_manager);
        let thread_store = Arc::clone(&self.thread_store);
        let resolution = tokio::spawn(async move {
            // Keep the bound with the resolver even if the caller times out or
            // disconnects while a thread-store operation is still in progress.
            let _permit = permit;
            if let Some(thread_id) = explicit_resume_id
                && thread_manager.get_thread(thread_id).await.is_ok()
            {
                return Ok(thread_id);
            }
            thread_store
                .thread_id_at_rollout_path(path)
                .await
                .map_err(thread_store_resume_read_error)
        });
        tokio::time::timeout(TIMEOUT, resolution)
            .await
            .map_err(|_| invalid_request("thread path preparation timed out; request not dispatched"))?
            .map_err(|error| internal_error(format!("thread path preparation failed: {error}")))?
    }

    pub(crate) async fn thread_resume(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadResumeParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        diagnostic_operation: Option<&str>,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let mut config_attempt = 1;
        let mut retried_after_parent = false;
        loop {
            let result = self
                .thread_resume_attempt(
                    request_id.clone(),
                    params.clone(),
                    app_server_client_name.clone(),
                    app_server_client_version.clone(),
                    supports_openai_form_elicitation,
                    diagnostic_operation,
                    prepared_thread_id,
                )
                .await;
            match result {
                Err(error)
                    if is_config_generation_changed(&error)
                        && config_attempt < MAX_THREAD_RESUME_CONFIG_ATTEMPTS =>
                {
                    // Retry only before admission or after confirmed rollback.
                    // Each attempt reloads history and config with the original
                    // overrides; never retry a policy denial or an accepted resume.
                    warn!(attempt = config_attempt, "configuration changed during thread/resume; retrying admission");
                    record_resume_restart(diagnostic_operation, "configuration_generation_changed");
                    config_attempt += 1;
                }
                Err(error) if !retried_after_parent && params.history.is_none() => {
                    let Some(parent_id) = resume_parent_dependency(&error) else {
                        return Err(error);
                    };
                    if self.thread_manager.get_thread(parent_id).await.is_err() {
                        // The child failed before publication. Its attempt has
                        // released all permits, so the parent can finish even
                        // across a queued metadata mutation.
                        self.thread_list_state_permit
                            .wait_for_existing_resume(&parent_id.to_string())
                            .await;
                        if self.thread_manager.get_thread(parent_id).await.is_err() {
                            return Err(error);
                        }
                    }
                    record_resume_restart(diagnostic_operation, "parent_runtime_now_available");
                    retried_after_parent = true;
                }
                result => return result,
            }
        }
    }

    async fn thread_resume_attempt(
        &self,
        request_id: ConnectionRequestId,
        mut params: ThreadResumeParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        diagnostic_operation: Option<&str>,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let mut revalidation_restarts = 0;
        'resume: loop {
        let parsed_thread_id = ParsedThreadId::parse(&params.thread_id);
        if let Some(thread_id) = parsed_thread_id.valid()
            && self.pending_thread_unloads.contains(&thread_id).await
        {
            return Err(JSONRPCErrorError {
                data: Some(serde_json::json!({"reason": "threadClosing"})),
                ..invalid_request(format!(
                    "thread {thread_id} is closing; retry after the thread is closed"
                ))
            });
        }

        if params.permissions.is_some()
            && (params.sandbox.is_some() || params.permission_profile.is_some())
        {
            self.outgoing
                .send_error(
                    request_id,
                    invalid_request(
                        "`permissions` cannot be combined with `sandbox` or `permissionProfile`",
                    ),
                )
                .await;
            return Ok(());
        }
        // Use the outer queue's identity for the inner resume admission.
        // Preserve the existing path validation even if a loaded explicit ID
        // takes precedence; each subsequent read still verifies its own source.
        if params.history.is_none() && params.path.is_some() {
            self.read_stored_thread_for_resume(&parsed_thread_id, params.path.as_ref(), false)
                .await?;
        }
        let resume_identity = prepared_thread_id
            .or_else(|| parsed_thread_id.valid())
            .map(|id| id.to_string())
            .unwrap_or_else(|| params.thread_id.clone());
        let admission = request_phase_observation(diagnostic_operation, "thread_resume_state_admission");
        let mut _thread_list_state_permit = self
            .thread_list_state_permit
            .acquire_resume(resume_identity)
            .await;
        finish_resume_phase(admission, "acquired");
        let live_probe = request_phase_observation(diagnostic_operation, "thread_resume_live_probe");
        let live_result = self
            .resume_running_thread(
                &request_id,
                &params,
                &parsed_thread_id,
                app_server_client_name.clone(),
                app_server_client_version.clone(),
                prepared_thread_id,
            )
            .await;
        finish_resume_phase(live_probe, if live_result.is_ok() { "returned" } else { "error" });
        match live_result {
            Ok(RunningThreadResumeResult::Handled) => return Ok(()),
            Ok(RunningThreadResumeResult::NotRunning) => {}
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        };

        // Cold history/config work is per-thread. Keep only its identity gate;
        // mutations can proceed, then the metadata fence below revalidates it.
        _thread_list_state_permit.release_state();
        // Core may borrow a runtime loaded while cold history/config were awaited.
        let running_resume_params = params.history.is_none().then(|| params.clone());
        let ThreadResumeParams {
            thread_id: _,
            dynamic_tool_executor,
            history,
            path,
            model,
            model_provider,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            config: request_overrides,
            base_instructions,
            developer_instructions,
            personality,
            exclude_turns,
            initial_turns_page,
        } = params;
        let include_turns = !exclude_turns;

        let history_load = request_phase_observation(diagnostic_operation, "thread_resume_history_load");
        let resume_result = if let Some(history) = history {
            self.resume_thread_from_history(history)
                .await
                .map(|thread_history| (thread_history, None))
        } else {
            self.resume_thread_from_rollout(&parsed_thread_id, path.as_ref())
                .await
                .and_then(|(thread_history, stored_thread)| {
                    verify_prepared_thread_identity(prepared_thread_id, stored_thread.thread_id)?;
                    Ok((thread_history, Some(stored_thread)))
                })
        };
        finish_resume_phase(history_load, if resume_result.is_ok() { "loaded" } else { "error" });
        let (thread_history, mut resume_source_thread) = match resume_result {
            Ok(value) => value,
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        };

        let persisted_fallback = resume_source_thread
            .as_ref()
            .map(persisted_settings_fallback)
            .unwrap_or_default();
        let reduced_settings = reduce_persisted_thread_settings(
            thread_history.get_rollout_items(),
            persisted_fallback.clone(),
        );
        let history_cwd = reduced_settings
            .environments
            .as_ref()
            .map(|environments| environments.legacy_fallback_cwd.to_path_buf())
            .or_else(|| thread_history.session_cwd());
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let mut typesafe_overrides = self.build_thread_config_overrides(
            model,
            model_provider,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            base_instructions,
            developer_instructions,
            personality,
        );
        let explicit_overrides = persisted_settings_override_mask(
            request_overrides.as_ref(),
            &typesafe_overrides,
            &self.config_manager.current_cli_overrides(),
        );
        seed_persisted_permission_overrides(
            &mut typesafe_overrides,
            &reduced_settings,
            &explicit_overrides,
        );

        // Derive a Config using the same logic as new conversation, honoring overrides if provided.
        let config_phase = request_phase_observation(diagnostic_operation, "thread_resume_config_resolution");
        let policy_generation = self.config_manager.policy_generation();
        let config = self
            .config_manager
            .load_for_cwd(request_overrides, typesafe_overrides, history_cwd)
            .await
            .map_config_load_error();
        finish_resume_phase(config_phase, if config.is_ok() { "loaded" } else { "error" });
        let config = config?;

        let response_history_build = request_phase_observation(diagnostic_operation, "thread_resume_history_projection");
        let resumed_thread_id = match &thread_history {
            InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
            _ => None,
        };
        let prepared = if include_turns
            || initial_turns_page.is_some()
            || matches!(&thread_history, InitialHistory::Forked(_))
        {
            let page = initial_turns_page.clone();
            tokio::task::spawn_blocking(move || {
                prepare_resume_response_history(thread_history, include_turns, page.as_ref())
            })
            .await
            .map_err(|error| internal_error(format!("thread resume history projection failed: {error}")))
            .and_then(std::convert::identity)
        } else {
            prepare_resume_response_history(thread_history, include_turns, None)
        };
        let (thread_history, mut response_history, mut prepared_initial_turns_page) =
            match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.outgoing.send_error(request_id, error).await;
                    return Ok(());
                }
            };
        if prepared_initial_turns_page.is_none()
            && !include_turns
            && let (Some(thread_id), Some(params)) =
                (resumed_thread_id, initial_turns_page.as_ref())
        {
            prepared_initial_turns_page =
                match self.initial_turns_page_for_thread(thread_id, params).await {
                    Ok(page) => Some(page),
                    Err(error) => {
                        self.outgoing.send_error(request_id, error).await;
                        return Ok(());
                    }
                };
        }

        finish_resume_phase(response_history_build, "prepared");
        let advisory_fence = request_phase_observation(diagnostic_operation, "thread_resume_state_reacquire");
        _thread_list_state_permit.reacquire_state().await;
        finish_resume_phase(advisory_fence, "acquired");
        if let Some(source) = resume_source_thread.as_ref() {
            let current = self
                .read_stored_thread_for_resume(&parsed_thread_id, path.as_ref(), false)
                .await?;
            verify_prepared_thread_identity(prepared_thread_id, current.thread_id)?;
            if source.thread_id != current.thread_id
                || source.rollout_path != current.rollout_path
                || source.updated_at != current.updated_at
                || source.project_id != current.project_id
                || persisted_fallback != persisted_settings_fallback(&current)
            {
                tracing::debug!(target: "codex_app_server::desktop_benchmark",
                    kdr_desktop_event = "resume_revalidation_restart");
                // Persisted sources come only from history-less requests, which
                // retain their parameters for this restart.
                let Some(retry_params) = running_resume_params else {
                    return Err(internal_error(
                        "persisted resume request was not retained for revalidation restart",
                    ));
                };
                params = retry_params;
                revalidation_restarts += 1;
                if revalidation_restarts >= 3 {
                    let mut error = invalid_request("thread changed repeatedly during resume; retry the request");
                    error.data = Some(serde_json::json!({"reason": "threadChanged"}));
                    return Err(error);
                }
                record_resume_restart(diagnostic_operation, "stored_thread_revalidation_changed");
                continue 'resume;
            }
            resume_source_thread = Some(current);
        }

        self.config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        let activation_phase = request_phase_observation(diagnostic_operation, "thread_resume_runtime_activation");
        let activation_result = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&self.outgoing),
            request_id.connection_id,
            self.thread_manager.resume_thread_with_history_and_settings(
                config,
                thread_history,
                self.auth_manager.clone(),
                self.request_trace_context(&request_id).await,
                supports_openai_form_elicitation,
                codex_core::ThreadSettingsReconstruction {
                    fallback: persisted_fallback,
                    explicit_overrides,
                    precomputed: Some(reduced_settings),
                },
            ),
        )
        .await;
        finish_resume_phase(activation_phase, if activation_result.is_ok() { "returned" } else { "error" });
        match activation_result {
            Ok(NewThread {
                thread_id,
                thread: codex_thread,
                session_configured,
                was_already_running,
            }) => {
                if !was_already_running
                    && let Err(error) = self
                        .config_manager
                        .validate_policy_generation(policy_generation)
                        .map_config_load_error()
                {
                    if !self.rollback_failed_resumed_thread(
                        thread_id,
                        &codex_thread,
                        was_already_running,
                    )
                    .await {
                        return Err(internal_error(format!(
                            "{message}; failed to roll back resumed thread {thread_id}; admission was not retried",
                            message = error.message,
                        )));
                    }
                    return Err(error);
                }
                if was_already_running {
                    let Some(live_params) = running_resume_params else {
                        self.outgoing.send_error(request_id, invalid_request(
                            "cannot replace a running thread's history",
                        )).await;
                        return Ok(());
                    };
                    match self.resume_running_thread(
                        &request_id,
                        &live_params,
                        &parsed_thread_id,
                        app_server_client_name.clone(),
                        app_server_client_version.clone(),
                        prepared_thread_id,
                    ).await {
                        Ok(RunningThreadResumeResult::Handled) => {}
                        Ok(RunningThreadResumeResult::NotRunning) => {
                            // The live owner may have retired an idle cache for
                            // overrides. Restart cold preparation with fresh history;
                            // leaving this iteration releases its list-state permit.
                            tracing::debug!(target: "codex_app_server::desktop_benchmark",
                                kdr_desktop_event = "resume_runtime_restart");
                            record_resume_restart(diagnostic_operation, "borrowed_runtime_not_available");
                            params = live_params;
                            continue 'resume;
                        }
                        Err(error) => self.outgoing.send_error(request_id, error).await,
                    }
                    return Ok(());
                }
                if let Err(err) = Self::set_app_server_client_info(
                    codex_thread.as_ref(),
                    app_server_client_name,
                    app_server_client_version,
                )
                .await
                {
                    self.rollback_failed_resumed_thread(
                        thread_id,
                        &codex_thread,
                        was_already_running,
                    )
                    .await;
                    self.outgoing.send_error(request_id, err).await;
                    return Ok(());
                }
                let instruction_sources = codex_thread.legacy_instruction_sources().await;
                let SessionConfiguredEvent { rollout_path, .. } = session_configured;
                match self
                    .ensure_conversation_listener(thread_id, request_id.connection_id, false)
                    .await
                {
                    Ok(EnsureConversationListenerResult::Attached) => {}
                    Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                        super::thread_lifecycle::supervise_unsubscribed_thread(
                            self.listener_task_context(), thread_id, Arc::clone(&codex_thread),
                        ).await?;
                        return Ok(());
                    }
                    Err(error) => {
                        self.rollback_failed_resumed_thread(
                            thread_id,
                            &codex_thread,
                            was_already_running,
                        )
                        .await;
                        self.outgoing.send_error(request_id, error).await;
                        return Ok(());
                    }
                }

                let response_projection = request_phase_observation(diagnostic_operation, "thread_resume_response_projection");
                let response_thread = self
                    .load_thread_from_resume_source_or_send_internal(
                        thread_id,
                        codex_thread.as_ref(),
                        &mut response_history,
                        rollout_path.as_deref(),
                        resume_source_thread,
                        include_turns,
                    )
                    .await;
                finish_resume_phase(response_projection, if response_thread.is_ok() { "loaded" } else { "error" });
                let (mut thread, token_usage_snapshot) = match response_thread {
                    Ok(thread) => thread,
                    Err(message) => {
                        self.rollback_failed_resumed_thread(
                            thread_id,
                            &codex_thread,
                            was_already_running,
                        )
                        .await;
                        self.outgoing
                            .send_error(request_id, internal_error(message))
                            .await;
                        return Ok(());
                    }
                };
                thread.thread_source = codex_thread.config_snapshot().await.thread_source;

                set_thread_status_and_interrupt_stale_turns(
                    &mut thread,
                    ThreadStatus::Idle,
                    /*live_turn_id*/ None,
                );
                self.thread_watch_manager.upsert_thread(&thread).await;
                let config_snapshot = codex_thread.config_snapshot().await;
                let sandbox = thread_response_sandbox_policy(
                    &config_snapshot.permission_profile,
                    config_snapshot.cwd().as_path(),
                );
                let selected_environment = selected_thread_environment(&config_snapshot);
                let active_permission_profile = thread_response_active_permission_profile(
                    config_snapshot.active_permission_profile,
                );
                let permission_profile = config_snapshot.permission_profile.clone();
                let initial_turns_page = if let Some(mut page) = prepared_initial_turns_page {
                    normalize_thread_turns_status(&mut page.data, None);
                    Some(page)
                } else if let Some(params) = initial_turns_page.as_ref() {
                    let page = if include_turns {
                        build_thread_resume_initial_turns_page(&thread.turns, params)
                    } else {
                        match &response_history {
                            ResumeResponseHistory::Resumed(history) => {
                                build_thread_resume_initial_turns_page_from_history(
                                    history.get_rollout_items(),
                                    /*live_turn_id*/ None,
                                    /*active_turn*/ None,
                                    params,
                                )
                            }
                            ResumeResponseHistory::Forked { .. } => unreachable!(
                                "forked resume page is prepared before history is moved to core"
                            ),
                        }
                    };
                    match page {
                        Ok(page) => Some(page),
                        Err(error) => {
                            self.rollback_failed_resumed_thread(
                                thread_id,
                                &codex_thread,
                                was_already_running,
                            )
                            .await;
                            self.outgoing.send_error(request_id, error).await;
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                let thread_originator = config_snapshot.originator.clone();
                let response = ThreadResumeResponse {
                    thread,
                    model: session_configured.model,
                    model_provider: session_configured.model_provider_id,
                    service_tier: session_configured.service_tier,
                    cwd: session_configured.cwd,
                    selected_environment,
                    runtime_workspace_roots: config_snapshot.workspace_roots,
                    instruction_sources,
                    approval_policy: session_configured.approval_policy.into(),
                    approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
                    sandbox,
                    permission_profile: Some(permission_profile),
                    active_permission_profile,
                    reasoning_effort: session_configured.reasoning_effort,
                    initial_turns_page: initial_turns_page.map(omit_initial_turn_timing),
                };

                let connection_id = request_id.connection_id;
                if dynamic_tool_executor
                    && !self.outgoing.register_dynamic_tool_owner(thread_id, connection_id).await
                {
                    return Ok(());
                }
                // Setup is now committed. Keep the exact thread's delivery
                // ownership through the response, usage and idle finalization.
                let delivery = _thread_list_state_permit
                    .finish_with_delivery(&self.thread_list_state_permit, thread_id);
                let processor = self.clone();
                self.background_tasks
                    .spawn(async move {
                        let (_resume_identity, _delivery) = (_thread_list_state_permit, delivery);
                        processor
                            .outgoing
                            .send_response_with_thread_originator(
                                request_id,
                                response,
                                thread_originator,
                            )
                            .await;
                        // `excludeTurns` is explicitly the cheap resume path, so avoid
                        // rebuilding history only to attribute a replayed usage update.
                        if let Some(token_usage_snapshot) = token_usage_snapshot {
                            // The client needs restored usage before it starts another turn.
                            // Sending after the response preserves JSON-RPC request ordering while
                            // still filling the status line before the next turn lifecycle begins.
                            send_thread_token_usage_update_to_connection(
                                &processor.outgoing,
                                connection_id,
                                thread_id,
                                token_usage_snapshot,
                            )
                            .await;
                        }
                        codex_thread.emit_thread_idle_lifecycle_if_idle().await;
                    })
                    .await
                    .map_err(|error| {
                        internal_error(format!("resume finalization failed: {error}"))
                    })?;
            }
            Err(err @ CodexErr::ResumeParentNotLoaded(parent_id)) => {
                let mut error = thread_invalid_request(
                    format!("error resuming thread: {err}"),
                    ThreadErrorReason::ParentNotLoaded,
                );
                if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
                    data.insert("parentThreadId".to_string(), serde_json::json!(parent_id));
                }
                return Err(error);
            }
            Err(err) => {
                let error = internal_error(format!("error resuming thread: {err}"));
                self.outgoing.send_error(request_id, error).await;
            }
        }
        return Ok(());
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn resume_running_thread(
        &self,
        request_id: &ConnectionRequestId,
        params: &ThreadResumeParams,
        parsed_thread_id: &ParsedThreadId,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<RunningThreadResumeResult, JSONRPCErrorError> {
        let running_thread = if params.history.is_some() {
            if let Some(existing_thread_id) = parsed_thread_id.valid()
                && self
                    .thread_manager
                    .get_thread(existing_thread_id)
                    .await
                    .is_ok()
            {
                return Err(invalid_request(format!(
                    "cannot resume thread {existing_thread_id} with history while it is already running"
                )));
            }
            None
        } else if let Some(existing_thread_id) = parsed_thread_id.valid()
            && let Ok(existing_thread) = self.thread_manager.get_thread(existing_thread_id).await
        {
            let source_thread = self
                .read_stored_thread_for_resume(
                    parsed_thread_id,
                    /*path*/ None,
                    /*include_history*/ false,
                )
                .await?;
            Some((existing_thread_id, existing_thread, source_thread, None))
        } else {
            let source_thread = self
                .read_stored_thread_for_resume(
                    parsed_thread_id,
                    params.path.as_ref(),
                    /*include_history*/ false,
                )
                .await?;
            let existing_thread_id = source_thread.thread_id;
            match self.thread_manager.get_thread(existing_thread_id).await {
                Ok(existing_thread) => {
                    Some((existing_thread_id, existing_thread, source_thread, params.path.as_ref()))
                }
                Err(_) => {
                    // The running-thread probe deliberately avoids loading persisted history.
                    // A cold resume must go through the normal rollout read below, which reloads
                    // the same source with `include_history = true` before constructing
                    // `InitialHistory`.
                    return Ok(RunningThreadResumeResult::NotRunning);
                }
            }
        };

        if let Some((existing_thread_id, existing_thread, source_thread, history_path)) = running_thread {
            verify_prepared_thread_identity(prepared_thread_id, existing_thread_id)?;
            if !existing_thread.is_running() {
                // A stream may have failed while no listener was attached.
                // Reuse the listener's exact-instance retirement owner rather
                // than leaving an unhealthy loaded runtime permanently parked.
                let state = self.thread_state_manager.thread_state(existing_thread_id).await;
                self.ensure_listener_task_running(existing_thread_id, existing_thread.clone(), state).await?;
                return Err(invalid_request(format!(
                    "thread {existing_thread_id} is retiring; retry after shutdown completes"
                )));
            }
            let existing_thread_rollout_path = existing_thread.rollout_path();
            let active_path = existing_thread_rollout_path
                .as_ref()
                .or(source_thread.rollout_path.as_ref());
            if let (Some(requested_path), Some(active_path)) = (params.path.as_ref(), active_path) {
                let matches = if self
                    .thread_store
                    .as_any()
                    .is::<codex_thread_store::LocalThreadStore>()
                {
                    path_utils::paths_match_after_normalization(
                        codex_rollout::plain_rollout_path(requested_path),
                        codex_rollout::plain_rollout_path(active_path),
                    )
                } else {
                    path_utils::paths_match_after_normalization(requested_path, active_path)
                };
                if !matches {
                    return Err(invalid_request(format!(
                        "cannot resume running thread {existing_thread_id} with stale path: requested `{}`, active `{}`",
                        requested_path.display(),
                        active_path.display()
                    )));
                }
            }
            let config_snapshot = existing_thread.config_snapshot().await;
            let mismatch_details = collect_resume_override_mismatches(params, &config_snapshot);
            let base_instructions_match = match params.base_instructions.as_deref() {
                Some(requested) => existing_thread.base_instructions_match(requested).await,
                None => false,
            };
            let ignored_overrides =
                collect_resume_ignored_overrides(params, &config_snapshot, base_instructions_match);
            if !mismatch_details.is_empty() || !ignored_overrides.is_empty() {
                let has_subscribers = !self
                    .thread_state_manager
                    .subscribed_connection_ids(existing_thread_id)
                    .await
                    .is_empty();
                let loaded_status = self
                    .thread_watch_manager
                    .loaded_status_for_thread(&existing_thread_id.to_string())
                    .await;
                let is_running =
                    matches!(existing_thread.agent_status().await, AgentStatus::Running);

                if !has_subscribers && matches!(loaded_status, ThreadStatus::Idle) && !is_running {
                    // A loaded idle thread is only a cache entry. Shut it down
                    // before removing it so cold resume cannot duplicate a
                    // thread that timed out during shutdown.
                    match shutdown_idle_thread_for_resume(
                        &self.thread_manager,
                        &self.outgoing,
                        &self.pending_thread_unloads,
                        &self.thread_state_manager,
                        &self.thread_watch_manager,
                        self.thread_queue_processor.as_ref(),
                        existing_thread_id,
                        Arc::clone(&existing_thread),
                    )
                    .await
                    {
                        IdleThreadShutdownResult::ReadyForColdResume => {
                            // Shutdown can flush newer rollout items, so reload the
                            // stored thread before starting the replacement session.
                            return Ok(RunningThreadResumeResult::NotRunning);
                        }
                        IdleThreadShutdownResult::Closing => {
                            return Err(invalid_request(format!(
                                "thread {existing_thread_id} is closing; retry after the thread is closed"
                            )));
                        }
                    }
                }

                if !mismatch_details.is_empty() {
                    return Err(invalid_request(format!(
                        "cannot apply thread/resume overrides to loaded thread {existing_thread_id}: {}",
                        mismatch_details.join("; ")
                    )));
                }
                // Desktop can resend legacy permission hints, config and instructions
                // when attaching. These do not replace the live configuration.
                // Rejoin without mutating or interrupting the loaded session; cold
                // resume above still applies them when it is safe to replace it.
                warn!(
                    thread_id = %existing_thread_id,
                    ignored_overrides = ?ignored_overrides,
                    "rejoining loaded thread without applying legacy permission, config or instruction overrides"
                );
            }
            let thread_state = self
                .thread_state_manager
                .thread_state(existing_thread_id)
                .await;
            self.ensure_listener_task_running(
                existing_thread_id,
                existing_thread.clone(),
                thread_state.clone(),
            )
            .await?;
            Self::set_app_server_client_info(
                existing_thread.as_ref(),
                app_server_client_name,
                app_server_client_version,
            )
            .await?;

            let mut thread_summary = self.stored_thread_to_api_thread(
                source_thread,
                config_snapshot.model_provider_id.as_str(),
                /*include_turns*/ false,
            );
            thread_summary.session_id = existing_thread.session_configured().session_id.to_string();
            let instruction_sources = existing_thread.legacy_instruction_sources().await;

            let (
                listener_command_tx,
                listener_cancellation,
                listener_generation,
                resume_history_is_seeded,
                history_generation,
            ) = {
                let thread_state = thread_state.lock().await;
                let route = if thread_state.listener_matches(&existing_thread) {
                    thread_state.listener_command_route()
                } else {
                    None
                };
                let Some((listener_command_tx, cancellation)) = route else {
                    return Err(internal_error(format!(
                        "failed to enqueue running thread resume for thread {existing_thread_id}: thread listener is not running"
                    )));
                };
                (
                    listener_command_tx,
                    cancellation,
                    thread_state.listener_generation,
                    thread_state.resume_history_is_seeded_for_current_listener(),
                    thread_state.turn_index_history_generation(),
                )
            };
            let include_turns = !params.exclude_turns;
            let history_items = if include_turns || !resume_history_is_seeded {
                let history_source = self
                    .read_stored_thread_for_resume(
                        parsed_thread_id,
                        history_path,
                        /*include_history*/ true,
                    )
                    .await?;
                verify_prepared_thread_identity(Some(existing_thread_id), history_source.thread_id)?;
                Some(
                    history_source
                        .history
                        .map(|history| history.items)
                        .ok_or_else(|| {
                            internal_error(format!(
                                "thread {existing_thread_id} did not include persisted history"
                            ))
                        })?,
                )
            } else {
                None
            };

            let command = crate::thread_state::ThreadListenerCommand::SendThreadResumeResponse(
                Box::new(crate::thread_state::PendingThreadResumeRequest {
                    request_id: request_id.clone(),
                    history_items,
                    history_generation,
                    listener_generation,
                    dynamic_tool_executor: params.dynamic_tool_executor,
                    config_snapshot,
                    instruction_sources,
                    thread_summary,
                    include_turns,
                    initial_turns_page: params.initial_turns_page.clone(),
                }),
            );
            let admitted = tokio::select! {
                biased;
                _ = listener_cancellation.cancelled() => false,
                result = listener_command_tx.send(command) => result.is_ok(),
            };
            if !admitted {
                return Err(internal_error(format!(
                    "failed to enqueue running thread resume for thread {existing_thread_id}: thread listener command channel is closed"
                )));
            }
            // The listener owns the terminal outcome from here, including if
            // retirement wins before the queued command can be dequeued.
            return Ok(RunningThreadResumeResult::Handled);
        }
        Ok(RunningThreadResumeResult::NotRunning)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn resume_thread_from_history(
        &self,
        history: Vec<ResponseItem>,
    ) -> Result<InitialHistory, JSONRPCErrorError> {
        if history.is_empty() {
            return Err(invalid_request("history must not be empty"));
        }
        Ok(InitialHistory::Forked(
            history.into_iter().map(RolloutItem::ResponseItem).collect(),
        ))
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn resume_thread_from_rollout(
        &self,
        thread_id: &ParsedThreadId,
        path: Option<&PathBuf>,
    ) -> Result<(InitialHistory, StoredThread), JSONRPCErrorError> {
        let mut stored_thread = self
            .read_stored_thread_for_resume(thread_id, path, /*include_history*/ true)
            .await?;
        let history = self
            .stored_thread_to_initial_history(&mut stored_thread)
            .await?;
        Ok((history, stored_thread))
    }

    async fn read_stored_thread_for_resume(
        &self,
        thread_id: &ParsedThreadId,
        path: Option<&PathBuf>,
        include_history: bool,
    ) -> Result<StoredThread, JSONRPCErrorError> {
        let result = if let Some(path) = path {
            self.thread_store
                .read_thread_by_rollout_path(StoreReadThreadByRolloutPathParams {
                    rollout_path: path.clone(),
                    include_archived: true,
                    include_history,
                })
                .await
        } else {
            let existing_thread_id = thread_id.required()?;
            let params = StoreReadThreadParams {
                thread_id: existing_thread_id,
                include_archived: true,
                include_history,
            };
            self.thread_store.read_thread(params).await
        };

        let result = match result {
            Err(ThreadStoreError::ThreadNotFound { thread_id })
                if self.thread_manager.get_thread(thread_id).await.is_ok() =>
            {
                if self.thread_store.as_any().is::<codex_thread_store::LocalThreadStore>()
                    && let Ok(live_thread) = self.thread_manager.get_thread(thread_id).await
                    && !live_thread.config_snapshot().await.ephemeral
                {
                    // Explicit reattachment needs an authoritative history snapshot even
                    // before the first turn. Settle the existing writer, never create a
                    // replacement runtime or synthesize empty history on a failed read.
                    // The recorder refuses to recreate a vanished materialized file.
                    self.thread_store.persist_thread(thread_id).await
                        .map_err(thread_store_resume_read_error)?;
                    self.thread_store.read_thread(StoreReadThreadParams {
                        thread_id,
                        include_archived: true,
                        include_history,
                    }).await
                } else {
                    Err(ThreadStoreError::RolloutNotMaterialized {
                        path: PathBuf::from(thread_id.to_string()),
                        reason: "known live thread has not materialized its rollout".to_string(),
                    })
                }
            }
            other => other,
        };
        let stored_thread = result.map_err(thread_store_resume_read_error)?;
        if stored_thread.archived_at.is_some() {
            let thread_id = stored_thread.thread_id;
            return Err(invalid_request(format!(
                "session {thread_id} is archived. Unarchive it in Desktop or call `thread/unarchive` with this threadId before resuming."
            )));
        }

        Ok(stored_thread)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn stored_thread_to_initial_history(
        &self,
        stored_thread: &mut StoredThread,
    ) -> Result<InitialHistory, JSONRPCErrorError> {
        let thread_id = stored_thread.thread_id;
        let history = stored_thread
            .history
            .take()
            .ok_or_else(|| {
                internal_error(format!(
                    "thread {thread_id} did not include persisted history"
                ))
            })?;
        Ok(InitialHistory::Resumed(ResumedHistory {
            conversation_id: thread_id,
            history: Arc::new(history.items),
            rollout_path: stored_thread.rollout_path.clone(),
            diagnostic_origins: history.diagnostic_origins,
        }))
    }

    fn stored_thread_to_api_thread(
        &self,
        stored_thread: StoredThread,
        fallback_provider: &str,
        include_turns: bool,
    ) -> Thread {
        self.stored_thread_to_api_thread_with_token_usage(
            stored_thread,
            fallback_provider,
            include_turns,
        )
        .0
    }

    fn stored_thread_to_api_thread_with_token_usage(
        &self,
        stored_thread: StoredThread,
        fallback_provider: &str,
        include_turns: bool,
    ) -> (Thread, Option<TokenUsageReplaySnapshot>) {
        let (mut thread, history) =
            thread_from_stored_thread(stored_thread, fallback_provider, &self.config.cwd);
        let token_usage_snapshot = include_turns
            .then(|| {
                let items = history
                    .as_ref()
                    .map(|history| history.items.as_slice())
                    .unwrap_or_default();
                super::thread_lifecycle::populate_thread_turns_from_history_with_token_usage(
                    &mut thread,
                    items,
                    /*active_turn*/ None,
                )
            })
            .flatten();
        (thread, token_usage_snapshot)
    }

    async fn read_stored_thread_for_new_fork(
        &self,
        thread_id: ThreadId,
        include_history: bool,
    ) -> Result<StoredThread, JSONRPCErrorError> {
        self.thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history,
            })
            .await
            .map_err(thread_store_resume_read_error)
    }

    async fn load_thread_from_resume_source_or_send_internal(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        response_history: &mut ResumeResponseHistory,
        rollout_path: Option<&Path>,
        resume_source_thread: Option<StoredThread>,
        include_turns: bool,
    ) -> std::result::Result<(Thread, Option<TokenUsageReplaySnapshot>), String> {
        let config_snapshot = thread.config_snapshot().await;
        let session_id = thread.session_configured().session_id.to_string();
        let thread = match response_history {
            ResumeResponseHistory::Resumed(InitialHistory::Resumed(resumed)) => {
                let fallback_provider = config_snapshot.model_provider_id.as_str();
                if let Some(stored_thread) = resume_source_thread {
                    let source_updated_at = stored_thread.updated_at;
                    let source_recency_at = stored_thread.recency_at;
                    let mut stored_thread =
                        if let Some(rollout_path) = stored_thread.rollout_path.clone() {
                            self.thread_store
                                .read_thread_by_rollout_path(StoreReadThreadByRolloutPathParams {
                                    rollout_path,
                                    include_archived: true,
                                    include_history: false,
                                })
                                .await
                                .unwrap_or(StoredThread {
                                    history: None,
                                    ..stored_thread
                                })
                        } else {
                            self.thread_store
                                .read_thread(StoreReadThreadParams {
                                    thread_id: stored_thread.thread_id,
                                    include_archived: true,
                                    include_history: false,
                                })
                                .await
                                .unwrap_or(StoredThread {
                                    history: None,
                                    ..stored_thread
                                })
                        };
                    // Starting the resumed runtime can refresh the store before the response is
                    // assembled. Resume itself must not count as user activity, so preserve the
                    // timestamps observed by the initial read.
                    stored_thread.updated_at = source_updated_at;
                    stored_thread.recency_at = source_recency_at;
                    Ok(thread_from_stored_thread(
                        stored_thread,
                        fallback_provider,
                        &self.config.cwd,
                    )
                    .0)
                } else {
                    match self
                        .thread_store
                        .read_thread(StoreReadThreadParams {
                            thread_id: resumed.conversation_id,
                            include_archived: true,
                            include_history: false,
                        })
                        .await
                    {
                        Ok(stored_thread) => Ok(thread_from_stored_thread(
                            stored_thread,
                            fallback_provider,
                            &self.config.cwd,
                        )
                        .0),
                        Err(read_err) => {
                            Err(format!("failed to read thread from store: {read_err}"))
                        }
                    }
                }
            }
            ResumeResponseHistory::Forked { preview, .. } => {
                let mut thread = build_thread_from_snapshot(
                    thread_id,
                    session_id.clone(),
                    &config_snapshot,
                    rollout_path.map(Into::into),
                    thread.fallback_metadata_timestamps(),
                );
                thread.preview = preview.clone();
                Ok(thread)
            }
            ResumeResponseHistory::Resumed(
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_),
            ) => Err(format!(
                "failed to build resume response for thread {thread_id}: initial history missing"
            )),
        };
        let mut thread = thread?;
        thread.id = thread_id.to_string();
        thread.session_id = session_id;
        thread.path = rollout_path.map(Path::to_path_buf);
        let token_usage_snapshot = match (include_turns, &mut *response_history) {
            (true, ResumeResponseHistory::Resumed(history)) => {
                // Resumed history shares its rollout Vec through Arc. Preserve
                // token replay semantics without reducing it on an async worker.
                let history = history.clone();
                let (prepared_thread, snapshot) = tokio::task::spawn_blocking(move || {
                    let mut thread = thread;
                    let snapshot = super::thread_lifecycle::populate_thread_turns_from_history_with_token_usage(
                        &mut thread,
                        history.get_rollout_items(),
                        /*active_turn*/ None,
                    );
                    (thread, snapshot)
                })
                .await
                .map_err(|error| format!("thread resume history task failed: {error}"))?;
                thread = prepared_thread;
                snapshot
            }
            (
                true,
                ResumeResponseHistory::Forked {
                    turns,
                    token_usage_snapshot,
                    ..
                },
            ) => {
                thread.turns = turns.take().unwrap_or_default();
                token_usage_snapshot.take().map(|snapshot| *snapshot)
            }
            (false, _) => None,
        };
        if matches!(response_history, ResumeResponseHistory::Forked { .. }) {
            self.attach_thread_name(thread_id, &mut thread).await;
        }
        Ok((thread, token_usage_snapshot))
    }

    async fn attach_thread_name(&self, thread_id: ThreadId, thread: &mut Thread) {
        if let Ok(stored_thread) = self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            && let Some(title) = stored_thread.name.as_deref().map(str::trim)
            && !title.is_empty()
            && stored_thread.preview.trim() != title
        {
            set_thread_name_from_title(thread, title.to_string());
        }
    }

    pub(crate) async fn thread_fork(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadForkParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadForkParams {
            thread_id,
            last_turn_id,
            path,
            model,
            model_provider,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            config: cli_overrides,
            base_instructions,
            developer_instructions,
            ephemeral,
            thread_source,
            exclude_turns,
        } = params;
        let include_turns = !exclude_turns;
        let parsed_thread_id = ParsedThreadId::parse(&thread_id);
        if permissions.is_some() && (sandbox.is_some() || permission_profile.is_some()) {
            return Err(invalid_request(
                "`permissions` cannot be combined with `sandbox` or `permissionProfile`",
            ));
        }
        let mut source_thread = self
            .read_stored_thread_for_resume(
                &parsed_thread_id,
                path.as_ref(),
                /*include_history*/ true,
            )
            .await?;
        let source_thread_id = source_thread.thread_id;
        verify_prepared_thread_identity(prepared_thread_id, source_thread_id)?;
        let use_head_metadata_fallback = last_turn_id.is_none();
        let source_thread_name = source_thread
            .name
            .as_deref()
            .and_then(codex_thread_store::normalize_thread_name);
        let mut source_history = source_thread
            .history
            .take()
            .ok_or_else(|| {
                internal_error(format!(
                    "thread {source_thread_id} did not include persisted history"
                ))
            })?;
        if let Some(last_turn_id) = last_turn_id.as_deref() {
            source_history.items = truncate_rollout_after_turn_id(&source_history.items, last_turn_id)
                .map_err(|err| core_thread_write_error("truncate thread for fork", err))?;
            // Selection preserves a prefix and only appends synthetic response
            // notices. No diagnostic can move into a discarded index.
            source_history.diagnostic_origins.retain(|index, _| {
                source_history.items.get(*index).is_some_and(RolloutItem::is_origin_diagnostic)
            });
        }
        let history_items = Arc::new(source_history.items);
        let persisted_fallback = if use_head_metadata_fallback {
            persisted_settings_fallback(&source_thread)
        } else {
            Default::default()
        };
        let reduced_settings =
            reduce_persisted_thread_settings(&history_items, persisted_fallback.clone());
        let history_cwd = reduced_settings
            .environments
            .as_ref()
            .map(|environments| environments.legacy_fallback_cwd.to_path_buf())
            .or_else(|| use_head_metadata_fallback.then(|| source_thread.cwd.clone()));

        let request_overrides = cli_overrides;
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let mut typesafe_overrides = self.build_thread_config_overrides(
            model,
            model_provider,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            sandbox,
            permission_profile,
            permissions,
            base_instructions,
            developer_instructions,
            /*personality*/ None,
        );
        typesafe_overrides.ephemeral = ephemeral.then_some(true);
        let explicit_overrides = persisted_settings_override_mask(
            request_overrides.as_ref(),
            &typesafe_overrides,
            &self.config_manager.current_cli_overrides(),
        );
        seed_persisted_permission_overrides(
            &mut typesafe_overrides,
            &reduced_settings,
            &explicit_overrides,
        );
        // Derive a Config using the same logic as new conversation, honoring overrides if provided.
        let policy_generation = self.config_manager.policy_generation();
        let config = self
            .config_manager
            .load_for_cwd(request_overrides, typesafe_overrides, history_cwd)
            .await
            .map_config_load_error()?;

        let prepare_pathless_display = || {
            let display_source = Arc::clone(&history_items);
            let source_path = source_thread.rollout_path.clone();
            tokio::task::spawn_blocking(move || {
                let preview = preview_from_rollout_items(&display_source);
                let history = include_turns.then(|| {
                    let display_history = codex_core::interrupted_fork_history_for_display(
                        InitialHistory::Resumed(ResumedHistory {
                            conversation_id: source_thread_id,
                            history: display_source,
                            rollout_path: source_path,
                            diagnostic_origins: Default::default(),
                        }),
                    );
                    let (turns, usage_replay) =
                        super::token_usage_replay::build_turns_with_token_usage_replay(
                            display_history.get_rollout_items(),
                        );
                    let usage = usage_replay.into_snapshot(&turns);
                    (turns, usage)
                });
                (preview, history)
            })
        };
        let projection_error = |error| {
            internal_error(format!("fork history projection failed: {error}"))
        };
        // An ephemeral fork has no new rollout to read. Its full response
        // history depends only on the captured source, so build it before
        // holding project publication admission. Keep the existing path for
        // persistent forks and other pathless responses.
        let prepared_pathless_display =
            if config.ephemeral && include_turns && source_thread.project_id.is_some() {
                Some(prepare_pathless_display().await.map_err(projection_error)?)
            } else {
                None
            };

        // Preparation can overlap unrelated mutations. Revalidate the source
        // and inherited project under publication admission before activation.
        let project_permit = if let Some(id) = source_thread.project_id.as_ref() {
            let permit = self.thread_list_state_permit.acquire_publication().await;
            let current = self
                .read_stored_thread_for_resume(&parsed_thread_id, path.as_ref(), false)
                .await?;
            if current.thread_id != source_thread_id
                || current.rollout_path != source_thread.rollout_path
                || current.archived_at != source_thread.archived_at
                || current.project_id.as_ref() != Some(id)
            {
                return Err(invalid_request(
                    "fork source changed during preparation; retry the request",
                ));
            }
            if self
                .thread_store
                .read_project(id.clone())
                .await
                .map_err(|error| internal_error(error.to_string()))?
                .is_none()
            {
                return Err(invalid_request(format!("project not found: {id}")));
            }
            Some(permit)
        } else {
            None
        };

        let fallback_model_provider = config.model_provider_id.clone();
        self.config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;

        let NewThread {
            thread_id,
            thread: forked_thread,
            session_configured,
            ..
        } = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&self.outgoing),
            request_id.connection_id,
            self.thread_manager.fork_thread_from_history_with_settings(
                ForkSnapshot::Interrupted,
                config,
                InitialHistory::Resumed(ResumedHistory {
                    conversation_id: source_thread_id,
                    history: Arc::clone(&history_items),
                    rollout_path: source_thread.rollout_path.clone(),
                    diagnostic_origins: source_history.diagnostic_origins,
                }),
                thread_source,
                self.request_trace_context(&request_id).await,
                supports_openai_form_elicitation,
                codex_core::ThreadSettingsReconstruction {
                    fallback: persisted_fallback,
                    explicit_overrides,
                    precomputed: Some(reduced_settings),
                },
            ),
        )
        .await
        .map_err(|err| match err {
            CodexErr::Io(_) | CodexErr::Json(_) => {
                invalid_request(format!("failed to load thread {source_thread_id}: {err}"))
            }
            CodexErr::InvalidRequest(message) => invalid_request(message),
            err => internal_error(format!("error forking thread: {err}")),
        })?;

        if let Err(error) = self
            .config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()
        {
            if !self
                .thread_manager
                .rollback_thread_spawn(thread_id, &forked_thread)
                .await
            {
                return Err(internal_error(format!(
                    "{message}; failed to roll back forked thread {thread_id}; admission was not retried",
                    message = error.message,
                )));
            }
            self.finalize_thread_teardown(thread_id).await;
            return Err(error);
        }
        let fork_setup_result = async {
            Self::set_app_server_client_info(
                forked_thread.as_ref(),
                app_server_client_name,
                app_server_client_version,
            )
            .await?;
            if session_configured.rollout_path.is_some()
                && (source_thread.project_id.is_some() || source_thread_name.is_some())
            {
                self.thread_manager
                    .update_thread_metadata(
                        thread_id,
                        StoreThreadMetadataPatch {
                            project_id: source_thread.project_id.clone().map(Some),
                            name: source_thread_name.clone().map(Some),
                            ..Default::default()
                        },
                        /*include_archived*/ true,
                    )
                    .await
                    .map_err(|err| core_thread_write_error("inherit source thread metadata", err))?;
            }

            let instruction_sources = forked_thread.legacy_instruction_sources().await;

            // Persistent forks materialize their own rollout immediately. Ephemeral forks stay
            // pathless, so reconstruct the same interrupted snapshot for their visible history.
            let (thread, token_usage_snapshot, config_snapshot) = if session_configured
                .rollout_path
                .is_some()
            {
                let stored_thread = self
                    .read_stored_thread_for_new_fork(thread_id, include_turns)
                    .await?;
                let (thread, token_usage_snapshot) = if include_turns {
                    let processor = self.clone();
                    let provider = fallback_model_provider.clone();
                    tokio::task::spawn_blocking(move || {
                        processor.stored_thread_to_api_thread_with_token_usage(
                            stored_thread,
                            &provider,
                            true,
                        )
                    })
                    .await
                    .map_err(|error| internal_error(format!("fork history projection failed: {error}")))?
                } else {
                    self.stored_thread_to_api_thread_with_token_usage(
                        stored_thread,
                        &fallback_model_provider,
                        false,
                    )
                };
                (thread, token_usage_snapshot, None)
            } else {
                let config_snapshot = forked_thread.config_snapshot().await;
                let mut thread = build_thread_from_snapshot(
                    thread_id,
                    session_configured.session_id.to_string(),
                    &config_snapshot,
                    /*path*/ None,
                    forked_thread.fallback_metadata_timestamps(),
                );
                thread.forked_from_id = Some(source_thread_id.to_string());
                thread.project_id = source_thread.project_id.clone();
                let (preview, history) = match prepared_pathless_display {
                    Some(display) => display,
                    None => prepare_pathless_display().await.map_err(projection_error)?,
                };
                thread.preview = preview;
                let token_usage_snapshot = history.and_then(|(turns, usage)| {
                    thread.turns = turns;
                    usage
                });
                (thread, token_usage_snapshot, Some(config_snapshot))
            };
            Ok::<_, JSONRPCErrorError>((
                instruction_sources,
                thread,
                token_usage_snapshot,
                config_snapshot,
            ))
        }
        .await;
        let (instruction_sources, mut thread, token_usage_snapshot, config_snapshot) =
            match fork_setup_result {
                Ok(result) => result,
                Err(err) => {
                    let rollback_succeeded = self
                        .thread_manager
                        .rollback_thread_spawn(thread_id, &forked_thread)
                        .await;
                    let thread_id_still_loaded = !rollback_succeeded
                        && self.thread_manager.get_thread(thread_id).await.is_ok();
                    if should_finalize_failed_thread_setup(
                        rollback_succeeded,
                        thread_id_still_loaded,
                    ) {
                        self.finalize_thread_teardown(thread_id).await;
                    } else {
                        warn!(
                            "skipping app-server cleanup for failed fork {thread_id}: \
                         a different thread instance is loaded under that id"
                        );
                    }
                    return Err(err);
                }
            };
        let config_snapshot =
            reuse_or_capture_fork_snapshot(config_snapshot, || forked_thread.config_snapshot())
                .await;
        if let Some(name) = source_thread_name {
            set_thread_name_from_title(&mut thread, name);
        }
        thread.session_id = session_configured.session_id.to_string();
        thread.thread_source = config_snapshot.thread_source.clone();

        match self
            .ensure_conversation_listener(thread_id, request_id.connection_id, false)
            .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {}
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                super::thread_lifecycle::supervise_unsubscribed_thread(
                    self.listener_task_context(), thread_id, Arc::clone(&forked_thread),
                ).await?;
                return Err(invalid_request(
                    "thread/fork connection closed during setup",
                ));
            }
            Err(error) => {
                let rolled_back = self
                    .thread_manager
                    .rollback_thread_spawn(thread_id, &forked_thread)
                    .await;
                let still_loaded =
                    !rolled_back && self.thread_manager.get_thread(thread_id).await.is_ok();
                if should_finalize_failed_thread_setup(rolled_back, still_loaded) {
                    self.finalize_thread_teardown(thread_id).await;
                }
                return Err(error);
            }
        }

        if session_configured.rollout_path.is_none()
            && let Some(id) = source_thread.project_id.as_ref()
        {
            self.thread_state_manager
                .set_volatile_project(thread_id, &forked_thread, id.clone())
                .await;
        }
        self.thread_watch_manager
            .upsert_thread_silently(&thread)
            .await;

        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );
        let sandbox = thread_response_sandbox_policy(
            &config_snapshot.permission_profile,
            config_snapshot.cwd().as_path(),
        );
        let selected_environment = selected_thread_environment(&config_snapshot);
        let active_permission_profile =
            thread_response_active_permission_profile(config_snapshot.active_permission_profile);
        let permission_profile = config_snapshot.permission_profile.clone();
        let thread_originator = config_snapshot.originator.clone();

        let notif = thread_started_notification(&mut thread);
        let response = ThreadForkResponse {
            thread,
            model: session_configured.model,
            model_provider: session_configured.model_provider_id,
            service_tier: session_configured.service_tier,
            cwd: session_configured.cwd,
            selected_environment,
            runtime_workspace_roots: config_snapshot.workspace_roots,
            instruction_sources,
            approval_policy: session_configured.approval_policy.into(),
            approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
            sandbox,
            permission_profile: Some(permission_profile),
            active_permission_profile,
            reasoning_effort: session_configured.reasoning_effort,
        };

        // A project-bearing fork publishes both from its source and under its
        // new ID. The delivery handoff must exclude mutations of either thread.
        let _publication_delivery = project_permit.map(|permit| {
            self.thread_list_state_permit.into_publication_delivery(
                permit,
                thread_id,
                Some(source_thread_id),
            )
        });
        let connection_id = request_id.connection_id;
        self.outgoing
            .send_response_with_thread_originator(request_id, response, thread_originator)
            .await;
        // `excludeTurns` is the cheap fork path, so skip restored usage replay
        // instead of rebuilding history only to attribute a historical update.
        if let Some(mut token_usage_snapshot) = token_usage_snapshot {
            // Ephemeral forks reconstruct the source's display history rather
            // than reading the child's rewritten rollout. Apply the same cost
            // boundary while retaining the inherited context estimate.
            token_usage_snapshot.info = token_usage_snapshot.info.for_fork();
            // Mirror the resume contract for forks: the new thread is usable as soon
            // as the response arrives, so restored usage must follow immediately.
            send_thread_token_usage_update_to_connection(
                &self.outgoing,
                connection_id,
                thread_id,
                token_usage_snapshot,
            )
            .await;
        }

        self.outgoing
            .send_server_notification(ServerNotification::ThreadStarted(notif))
            .await;
        Ok(())
    }

    pub(crate) async fn conversation_summary(
        &self,
        params: GetConversationSummaryParams,
    ) -> Result<GetConversationSummaryResponse, JSONRPCErrorError> {
        let fallback_provider = self.config.model_provider_id.as_str();
        let read_result = match params {
            GetConversationSummaryParams::ThreadId { conversation_id } => self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: conversation_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(|err| conversation_summary_thread_id_read_error(conversation_id, err)),
            GetConversationSummaryParams::RolloutPath { rollout_path } => self
                .thread_store
                .read_thread_by_rollout_path(StoreReadThreadByRolloutPathParams {
                    rollout_path: rollout_path.clone(),
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(|err| conversation_summary_rollout_path_read_error(&rollout_path, err)),
        };

        let stored_thread = read_result?;
        let summary = summary_from_stored_thread(stored_thread, fallback_provider);
        Ok(GetConversationSummaryResponse { summary })
    }

    async fn list_threads_common(
        &self,
        requested_page_size: usize,
        cursor: Option<String>,
        sort_key: StoreThreadSortKey,
        sort_direction: SortDirection,
        filters: ThreadListFilters,
        diagnostic_operation: Option<&str>,
    ) -> Result<(Vec<StoredThread>, Option<String>, Option<String>), JSONRPCErrorError> {
        let ThreadListFilters {
            project_id,
            model_providers,
            source_kinds,
            archived,
            cwd_filters,
            search_term,
            use_state_db_only,
            relation_filter,
        } = filters;
        let mut cursor_obj = cursor;
        let mut remaining = requested_page_size;
        let mut items = Vec::with_capacity(requested_page_size);
        let mut next_cursor: Option<String> = None;
        let mut backwards_cursor: Option<String> = None;

        let model_provider_filter = match model_providers {
            Some(providers) => {
                if providers.is_empty() {
                    None
                } else {
                    Some(providers)
                }
            }
            None if relation_filter.is_some() => None,
            None => {
                let observation = request_phase_observation(diagnostic_operation, "thread_list_config_resolution");
                let result = self.config_manager.load_latest_config(None).await.map_config_load_error();
                if let Some(observation) = observation {
                    observation.finish(if result.is_ok() { "completed" } else { "error" }, serde_json::Value::Null);
                }
                Some(vec![result?.model_provider_id])
            }
        };
        let (allowed_sources_vec, source_kind_filter) =
            if relation_filter.is_some() && source_kinds.is_none() {
                (Vec::new(), None)
            } else {
                compute_source_filters(source_kinds)
            };
        let allowed_sources = allowed_sources_vec.as_slice();
        let store_sort_direction = thread_store_sort_direction(sort_direction);

        // Selective filters can discard every storage row. Preserve the exact
        // cursor rather than scanning the whole catalog to fill one RPC page.
        for _ in 0..MAX_STORAGE_PAGES_PER_LIST_RPC {
            let page_size = remaining.min(THREAD_PAGE_MAX_LIMIT);
            if let Some(operation) = diagnostic_operation {
                let _ = codex_protocol::timing::observations::record(
                    "thread_list_storage_selection", "", "", operation,
                    serde_json::json!({"page_size":page_size, "has_cursor":cursor_obj.is_some(),
                        "storage_mode":match use_state_db_only {
                            None => "prefer_state_db", Some(true) => "state_db_only", Some(false) => "scan_and_repair"
                        }}),
                );
            }
            let observation = request_phase_observation(diagnostic_operation, "thread_list_store_page");
            let page = self
                .thread_store
                .list_threads(StoreListThreadsParams {
                    project_id: project_id.clone(),
                    page_size,
                    cursor: cursor_obj.clone(),
                    sort_key,
                    sort_direction: store_sort_direction,
                    allowed_sources: allowed_sources.to_vec(),
                    model_providers: model_provider_filter.clone(),
                    cwd_filters: cwd_filters.clone(),
                    archived,
                    search_term: search_term.clone(),
                    storage_mode: match use_state_db_only {
                        None => StoreThreadListStorageMode::PreferStateDb,
                        Some(true) => StoreThreadListStorageMode::StateDbOnly,
                        Some(false) => StoreThreadListStorageMode::ScanAndRepair,
                    },
                    relation_filter,
                })
                .await
                .map_err(thread_store_list_error)
                .and_then(|page| {
                    ensure_thread_page_cursor_advances(
                        cursor_obj.as_deref(),
                        page.next_cursor.as_deref(),
                    )?;
                    Ok(page)
                });
            if let Some(observation) = observation {
                observation.finish(if page.is_ok() { "completed" } else { "error" }, serde_json::Value::Null);
            }
            let page = page?;

            let mut filtered = Vec::with_capacity(page.items.len());
            for it in page.items {
                let source = with_thread_spawn_agent_metadata(
                    it.source.clone(),
                    it.agent_nickname.clone(),
                    it.agent_role.clone(),
                );
                if source_kind_filter
                    .as_ref()
                    .is_none_or(|filter| source_kind_matches(&source, filter))
                {
                    if items.is_empty() && filtered.is_empty() {
                        backwards_cursor = page
                            .item_backwards_cursors
                            .get(&it.thread_id)
                            .cloned();
                    }
                    filtered.push(it);
                    if filtered.len() >= remaining {
                        break;
                    }
                }
            }
            items.extend(filtered);
            remaining = requested_page_size.saturating_sub(items.len());

            next_cursor = page.next_cursor;
            if remaining == 0 {
                break;
            }

            let Some(cursor_val) = next_cursor.clone() else {
                break;
            };
            cursor_obj = Some(cursor_val);
        }

        Ok((items, next_cursor, backwards_cursor))
    }
}

fn request_phase_observation(operation: Option<&str>, phase: &str) -> Option<codex_protocol::timing::observations::Span> {
    operation.map(|operation| {
        if phase.starts_with("thread_resume_") && !operation.starts_with("local:") {
            // Use the bounded mobile lane; a busy runtime lane must not hide remote resume phases.
            codex_protocol::timing::observations::Span::start(
                &format!("mobile_{phase}"), "", "", operation, serde_json::Value::Null,
            )
        } else {
            codex_protocol::timing::observations::Span::start(phase, "", "", operation, serde_json::Value::Null)
        }
    })
}

fn record_resume_restart(operation: Option<&str>, reason: &str) {
    if let Some(operation) = operation {
        let _ = codex_protocol::timing::observations::record(
            "thread_resume_restart", "", "", operation, serde_json::json!({ "reason": reason }),
        );
    }
}

fn finish_resume_phase(phase: Option<codex_protocol::timing::observations::Span>, outcome: &str) {
    if let Some(phase) = phase {
        phase.finish(outcome, serde_json::Value::Null);
    }
}

const MCP_ELICITATIONS_AUTO_DENY: bool = false;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReconstructedThreadItemsCursor {
    turn_id: String,
    item_id: String,
    include_anchor: bool,
}

fn serialize_reconstructed_thread_items_cursor(
    turn_id: &str,
    item_id: &str,
    include_anchor: bool,
) -> Result<String, JSONRPCErrorError> {
    serde_json::to_string(&ReconstructedThreadItemsCursor {
        turn_id: turn_id.to_string(),
        item_id: item_id.to_string(),
        include_anchor,
    })
    .map_err(|err| internal_error(format!("failed to serialize cursor: {err}")))
}

fn parse_reconstructed_thread_items_cursor(
    cursor: &str,
) -> Result<ReconstructedThreadItemsCursor, JSONRPCErrorError> {
    serde_json::from_str(cursor).map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
}

fn thread_backwards_cursor_for_sort_key(
    thread: &StoredThread,
    sort_key: StoreThreadSortKey,
    sort_direction: SortDirection,
) -> Option<String> {
    let timestamp = match sort_key {
        StoreThreadSortKey::CreatedAt => thread.created_at,
        StoreThreadSortKey::UpdatedAt => thread.updated_at,
        StoreThreadSortKey::RecencyAt => thread.recency_at,
    };
    // The state DB stores unique millisecond timestamps. Offset the reverse cursor by one
    // millisecond so the opposite-direction query includes the page anchor.
    let timestamp = match sort_direction {
        SortDirection::Asc => timestamp.checked_add_signed(chrono::Duration::milliseconds(1))?,
        SortDirection::Desc => timestamp.checked_sub_signed(chrono::Duration::milliseconds(1))?,
    };
    Some(timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
}

struct ThreadTurnsPage {
    pub(super) turns: Vec<Turn>,
    pub(super) next_cursor: Option<String>,
    pub(super) backwards_cursor: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadTurnsCursor {
    turn_id: String,
    include_anchor: bool,
}

fn paginate_thread_turns(
    turns: Vec<Turn>,
    cursor: Option<&str>,
    limit: Option<u32>,
    sort_direction: SortDirection,
) -> Result<ThreadTurnsPage, JSONRPCErrorError> {
    let anchor = cursor.map(parse_thread_turns_cursor).transpose()?;
    let page_size = thread_page_size(limit);

    let anchor_index = anchor
        .as_ref()
        .and_then(|anchor| turns.iter().position(|turn| turn.id == anchor.turn_id));
    if anchor.is_some() && anchor_index.is_none() {
        return Err(invalid_request(
            "invalid cursor: anchor turn is no longer present",
        ));
    }

    let mut keyed_turns: Vec<_> = turns.into_iter().enumerate().collect();
    match sort_direction {
        SortDirection::Asc => {
            if let (Some(anchor), Some(anchor_index)) = (anchor.as_ref(), anchor_index) {
                keyed_turns.retain(|(index, _)| {
                    if anchor.include_anchor {
                        *index >= anchor_index
                    } else {
                        *index > anchor_index
                    }
                });
            }
        }
        SortDirection::Desc => {
            keyed_turns.reverse();
            if let (Some(anchor), Some(anchor_index)) = (anchor.as_ref(), anchor_index) {
                keyed_turns.retain(|(index, _)| {
                    if anchor.include_anchor {
                        *index <= anchor_index
                    } else {
                        *index < anchor_index
                    }
                });
            }
        }
    }

    let more_turns_available = keyed_turns.len() > page_size;
    keyed_turns.truncate(page_size);
    let backwards_cursor = keyed_turns
        .first()
        .map(|(_, turn)| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
        .transpose()?;
    let next_cursor = if more_turns_available {
        keyed_turns
            .last()
            .map(|(_, turn)| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
            .transpose()?
    } else {
        None
    };
    let turns = keyed_turns.into_iter().map(|(_, turn)| turn).collect();

    Ok(ThreadTurnsPage {
        turns,
        next_cursor,
        backwards_cursor,
    })
}

pub(super) fn serialize_thread_turns_cursor(
    turn_id: &str,
    include_anchor: bool,
) -> Result<String, JSONRPCErrorError> {
    serde_json::to_string(&ThreadTurnsCursor {
        turn_id: turn_id.to_string(),
        include_anchor,
    })
    .map_err(|err| internal_error(format!("failed to serialize cursor: {err}")))
}

fn parse_thread_turns_cursor(cursor: &str) -> Result<ThreadTurnsCursor, JSONRPCErrorError> {
    serde_json::from_str(cursor).map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
}

struct ThreadTurnsPageOptions<'a> {
    cursor: Option<&'a str>,
    limit: Option<u32>,
    sort_direction: SortDirection,
    items_view: TurnItemsView,
}

fn build_thread_turns_page_response(
    items: &[RolloutItem],
    live_turn_id: Option<&str>,
    active_turn: Option<Turn>,
    options: ThreadTurnsPageOptions<'_>,
) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
    let mut turns = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
        items.iter().filter(|item| codex_rollout::is_persisted_rollout_item(
            item, codex_protocol::protocol::ThreadHistoryMode::Legacy,
        )),
        options.items_view,
    );
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn);
    }
    normalize_thread_turns_status(&mut turns, live_turn_id);
    let mut page =
        paginate_thread_turns(turns, options.cursor, options.limit, options.sort_direction)?;
    apply_thread_turns_items_view(&mut page.turns, options.items_view);
    Ok(ThreadTurnsListResponse {
        data: page.turns,
        next_cursor: page.next_cursor,
        backwards_cursor: page.backwards_cursor,
    })
}

pub(super) fn omit_initial_turn_timing(
    mut page: codex_app_server_protocol_types::TurnsPage,
) -> codex_app_server_protocol_types::TurnsPage {
    // The resume preview is for opening history, not transferring potentially
    // multi-megabyte diagnostic evidence. Explicit full turn reads retain it.
    for turn in &mut page.data {
        turn.timing = None;
    }
    page
}

pub(super) fn build_thread_resume_initial_turns_page(
    turns: &[Turn],
    params: &ThreadResumeInitialTurnsPageParams,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    let page_size = thread_page_size(params.limit);
    let sort_direction = params.sort_direction.unwrap_or(SortDirection::Desc);
    let more_turns_available = turns.len() > page_size;
    let items_view = params.items_view.unwrap_or(TurnItemsView::Summary);
    let page_turns = match sort_direction {
        SortDirection::Asc => turns
            .iter()
            .take(page_size)
            .map(|turn| clone_turn_with_items_view(turn, items_view))
            .collect::<Vec<_>>(),
        SortDirection::Desc => turns
            .iter()
            .rev()
            .take(page_size)
            .map(|turn| clone_turn_with_items_view(turn, items_view))
            .collect::<Vec<_>>(),
    };
    finish_initial_turns_page(page_turns, more_turns_available)
}

fn finish_initial_turns_page(
    page_turns: Vec<Turn>,
    more_turns_available: bool,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    let backwards_cursor = page_turns
        .first()
        .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
        .transpose()?;
    let next_cursor = if more_turns_available {
        page_turns
            .last()
            .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
            .transpose()?
    } else {
        None
    };
    Ok(codex_app_server_protocol_types::TurnsPage {
        data: page_turns,
        next_cursor,
        backwards_cursor,
    })
}

pub(super) fn build_thread_resume_initial_turns_page_from_history(
    items: &[RolloutItem],
    live_turn_id: Option<&str>,
    active_turn: Option<Turn>,
    params: &ThreadResumeInitialTurnsPageParams,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    if active_turn.is_none() {
        let (mut turns, has_more) =
            codex_app_server_protocol_projection::build_first_turns_page_from_rollout_items(
                items.iter().filter(|item| codex_rollout::is_persisted_rollout_item(
                    item, codex_protocol::protocol::ThreadHistoryMode::Legacy,
                )),
                params.items_view.unwrap_or(TurnItemsView::Summary),
                thread_page_size(params.limit),
                params.sort_direction.unwrap_or(SortDirection::Desc) == SortDirection::Desc,
            );
        normalize_thread_turns_status(&mut turns, live_turn_id);
        return finish_initial_turns_page(turns, has_more);
    }
    build_thread_turns_page_response(
        items,
        live_turn_id,
        active_turn,
        ThreadTurnsPageOptions {
            cursor: None,
            limit: params.limit,
            sort_direction: params.sort_direction.unwrap_or(SortDirection::Desc),
            items_view: params.items_view.unwrap_or(TurnItemsView::Summary),
        },
    )
    .map(Into::into)
}

fn apply_thread_turns_items_view(turns: &mut [Turn], items_view: TurnItemsView) {
    for turn in turns {
        if items_view != TurnItemsView::Full {
            turn.timing = None;
        }
        match items_view {
            TurnItemsView::NotLoaded => {
                turn.items.clear();
                turn.items_view = TurnItemsView::NotLoaded;
            }
            TurnItemsView::Summary => {
                let (user_index, agent_index) = turn_summary_item_indices(&turn.items);
                let (mut user, mut agent) = (None, None);
                for (index, item) in std::mem::take(&mut turn.items).into_iter().enumerate() {
                    if Some(index) == user_index {
                        user = Some(item);
                    } else if Some(index) == agent_index {
                        agent = Some(item);
                    }
                }
                turn.items = user.into_iter().chain(agent).collect();
                turn.items_view = TurnItemsView::Summary;
            }
            TurnItemsView::Full => {
                turn.items_view = TurnItemsView::Full;
            }
        }
    }
}


pub(crate) fn normalize_thread_turns_status(
    turns: &mut [Turn],
    live_turn_id: Option<&str>,
) {
    for turn in turns {
        if matches!(turn.status, TurnStatus::InProgress) && Some(turn.id.as_str()) != live_turn_id {
            turn.status = TurnStatus::Interrupted;
        }
    }
}

enum ThreadReadViewError {
    InvalidRequest(String),
    ClassifiedInvalidRequest {
        message: String,
        reason: ThreadErrorReason,
    },
    Unsupported(&'static str),
    Internal(String),
}

async fn project_thread_read_turns(items: Vec<RolloutItem>) -> Result<Vec<Turn>, ThreadReadViewError> {
    tokio::task::spawn_blocking(move || {
        codex_rollout::ensure_rollout_source_integrity(&items)
            .map_err(|error| ThreadReadViewError::Internal(error.to_string()))?;
        Ok(build_legacy_api_turns_from_rollout_items(&items))
    })
    .await
    .map_err(|error| ThreadReadViewError::Internal(format!("thread history projection failed: {error}")))?
}

fn thread_read_view_error(err: ThreadReadViewError) -> JSONRPCErrorError {
    match err {
        ThreadReadViewError::InvalidRequest(message) => invalid_request(message),
        ThreadReadViewError::ClassifiedInvalidRequest { message, reason } => {
            thread_invalid_request(message, reason)
        }
        ThreadReadViewError::Unsupported(operation) => {
            unsupported_thread_store_operation(operation)
        }
        ThreadReadViewError::Internal(message) => internal_error(message),
    }
}

fn thread_invalid_request(
    message: impl Into<String>,
    reason: ThreadErrorReason,
) -> JSONRPCErrorError {
    let mut error = invalid_request(message);
    match serde_json::to_value(ThreadErrorData { reason }) {
        Ok(data) => error.data = Some(data),
        Err(err) => warn!("failed to serialize thread error data: {err}"),
    }
    error
}

pub(super) fn unsupported_thread_store_operation(operation: &'static str) -> JSONRPCErrorError {
    method_not_found(format!("{operation} is not supported yet"))
}

fn thread_store_list_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!("failed to list threads: {err}")),
    }
}

fn thread_store_resume_read_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            format!("no rollout found for thread id {thread_id}"),
            ThreadErrorReason::NotFound,
        ),
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            thread_invalid_request(err.to_string(), ThreadErrorReason::NotMaterialized)
        }
        err => internal_error(format!("failed to read thread: {err}")),
    }
}

fn resume_parent_dependency(error: &JSONRPCErrorError) -> Option<ThreadId> {
    let data = error.data.as_ref()?;
    let classified: ThreadErrorData = serde_json::from_value(data.clone()).ok()?;
    if classified.reason != ThreadErrorReason::ParentNotLoaded {
        return None;
    }
    ThreadId::from_string(data.get("parentThreadId")?.as_str()?).ok()
}

fn thread_list_history_load_error(
    thread_id: ThreadId,
    operation: &'static str,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    match err {
        ThreadStoreError::RolloutNotMaterialized { .. } => {
            ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!(
                    "thread {thread_id} is not materialized yet; {operation} is unavailable before first user message"
                ),
                reason: ThreadErrorReason::NotMaterialized,
            }
        }
        ThreadStoreError::ThreadNotFound { .. } => ThreadReadViewError::ClassifiedInvalidRequest {
            message: format!(
                "thread {thread_id} was not found; check the thread ID and selected session store before retrying {operation}"
            ),
            reason: ThreadErrorReason::NotFound,
        },
        ThreadStoreError::InvalidRequest { message } => {
            ThreadReadViewError::InvalidRequest(message)
        }
        ThreadStoreError::Unsupported { operation } => ThreadReadViewError::Unsupported(operation),
        err => ThreadReadViewError::Internal(format!(
            "failed to load thread history for thread {thread_id}: {err}"
        )),
    }
}

fn thread_read_history_load_error(
    thread_id: ThreadId,
    err: ThreadStoreError,
) -> ThreadReadViewError {
    match err {
        ThreadStoreError::RolloutNotMaterialized { .. } => {
            ThreadReadViewError::ClassifiedInvalidRequest {
                message: format!(
                    "thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"
                ),
                reason: ThreadErrorReason::NotMaterialized,
            }
        }
        ThreadStoreError::ThreadNotFound {
            thread_id: missing_thread_id,
        } if missing_thread_id == thread_id => ThreadReadViewError::ClassifiedInvalidRequest {
            message: format!(
                "thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"
            ),
            reason: ThreadErrorReason::NotMaterialized,
        },
        ThreadStoreError::InvalidRequest { message } => {
            ThreadReadViewError::InvalidRequest(message)
        }
        ThreadStoreError::Unsupported { operation } => ThreadReadViewError::Unsupported(operation),
        err => ThreadReadViewError::Internal(format!(
            "failed to load thread history for thread {thread_id}: {err}"
        )),
    }
}

fn conversation_summary_thread_id_read_error(
    conversation_id: ThreadId,
    err: ThreadStoreError,
) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        ThreadStoreError::ThreadNotFound { thread_id } if thread_id == conversation_id => {
            conversation_summary_not_found_error(conversation_id)
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        err => internal_error(format!(
            "failed to load conversation summary for {conversation_id}: {err}"
        )),
    }
}

fn conversation_summary_not_found_error(conversation_id: ThreadId) -> JSONRPCErrorError {
    thread_invalid_request(
        format!("no rollout found for conversation id {conversation_id}"),
        ThreadErrorReason::NotFound,
    )
}

fn conversation_summary_rollout_path_read_error(
    path: &Path,
    err: ThreadStoreError,
) -> JSONRPCErrorError {
    match err {
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            thread_invalid_request(err.to_string(), ThreadErrorReason::NotMaterialized)
        }
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!(
            "failed to load conversation summary from {}: {}",
            path.display(),
            err
        )),
    }
}

fn ensure_thread_page_cursor_advances(
    request: Option<&str>,
    continuation: Option<&str>,
) -> Result<(), JSONRPCErrorError> {
    // A repeated cursor is not exhaustion. Reject it even on a full page so
    // clients cannot mistake it for a usable continuation.
    if continuation.is_some() && request == continuation {
        return Err(internal_error("thread pagination did not advance"));
    }
    Ok(())
}

pub(super) fn core_thread_write_error(operation: &str, err: CodexErr) -> JSONRPCErrorError {
    match err {
        CodexErr::ThreadNotFound(thread_id) => thread_invalid_request(
            format!("thread not found: {thread_id}"),
            ThreadErrorReason::NotFound,
        ),
        CodexErr::InvalidRequest(message) => invalid_request(message),
        CodexErr::UnsupportedOperation(message) => method_not_found(message),
        CodexErr::GitCompatibilityPending {
            thread_id,
            intent_id,
            outcome_unknown,
        } => {
            let message = if outcome_unknown {
                "Thread metadata committed; Git compatibility write outcome is unknown."
            } else {
                "Thread metadata committed; Git compatibility write is pending."
            };
            let mut error = internal_error(message);
            error.data = Some(serde_json::json!({
                "reason": "gitCompatibilityPending",
                "threadId": thread_id.to_string(),
                // Keep the full SQLite i64 exact even for JavaScript clients.
                "intentId": intent_id.to_string(),
                "outcomeUnknown": outcome_unknown,
                "metadataCommitted": true,
                "retryable": false,
            }));
            error
        }
        err => internal_error(format!("failed to {operation}: {err}")),
    }
}

fn thread_store_archive_error(operation: &str, err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => thread_invalid_request(
            format!("no rollout found for thread id {thread_id}"),
            ThreadErrorReason::NotFound,
        ),
        ThreadStoreError::InvalidRequest { message } => invalid_request(message),
        ThreadStoreError::Unsupported {
            operation: unsupported_operation,
        } => unsupported_thread_store_operation(unsupported_operation),
        err => internal_error(format!("failed to {operation} session: {err}")),
    }
}

fn set_thread_name_from_title(thread: &mut Thread, title: String) {
    if title.trim().is_empty() || thread.preview.trim() == title.trim() {
        return;
    }
    thread.name = Some(title);
}

pub(crate) fn thread_from_stored_thread(
    thread: StoredThread,
    fallback_provider: &str,
    fallback_cwd: &AbsolutePathBuf,
) -> (Thread, Option<codex_thread_store::StoredThreadHistory>) {
    let path = thread.rollout_path;
    let git_info = thread.git_info.map(|info| ApiGitInfo {
        sha: info.commit_hash.map(|sha| sha.0),
        branch: info.branch,
        origin_url: info.repository_url,
    });
    let cwd = AbsolutePathBuf::relative_to_current_dir(path_utils::normalize_for_native_workdir(
        thread.cwd,
    ))
    .unwrap_or_else(|err| {
        warn!("failed to normalize thread cwd while reading stored thread: {err}");
        fallback_cwd.clone()
    });
    let source = with_thread_spawn_agent_metadata(
        thread.source,
        thread.agent_nickname.clone(),
        thread.agent_role.clone(),
    );
    let history = thread.history;
    let thread_id = thread.thread_id.to_string();
    let name = thread.name.map(|name| {
        let title = name.trim();
        if !title.is_empty() && thread.preview.trim() != title {
            title.to_string()
        } else {
            name
        }
    });
    let thread = Thread {
        project_id: thread.project_id,
        id: thread_id.clone(),
        extra: None,
        session_id: thread
            .session_id
            .map(|id| id.to_string())
            .unwrap_or(thread_id),
        forked_from_id: thread.forked_from_id.map(|id| id.to_string()),
        parent_thread_id: thread.parent_thread_id.map(|id| id.to_string()),
        preview: thread.preview,
        ephemeral: false,
        history_mode: thread.history_mode,
        model_provider: if thread.model_provider.is_empty() {
            fallback_provider.to_string()
        } else {
            thread.model_provider
        },
        created_at: thread.created_at.timestamp(),
        updated_at: thread.updated_at.timestamp(),
        recency_at: Some(thread.recency_at.timestamp()),
        status: ThreadStatus::NotLoaded,
        path,
        cwd,
        cli_version: thread.cli_version,
        agent_nickname: source.get_nickname(),
        agent_role: source.get_agent_role(),
        source: source.into(),
        thread_source: thread.thread_source,
        git_info,
        name,
        turns: Vec::new(),
    };
    (thread, history)
}

fn summary_from_stored_thread(
    thread: StoredThread,
    fallback_provider: &str,
) -> ConversationSummary {
    let path = thread.rollout_path.unwrap_or_default();
    let source = with_thread_spawn_agent_metadata(
        thread.source,
        thread.agent_nickname.clone(),
        thread.agent_role.clone(),
    );
    let git_info = thread.git_info.map(|git| ConversationGitInfo {
        sha: git.commit_hash.map(|sha| sha.0),
        branch: git.branch,
        origin_url: git.repository_url,
    });
    ConversationSummary {
        conversation_id: thread.thread_id,
        path,
        preview: thread.preview,
        // Preserve millisecond precision from the thread store so thread/list cursors
        // round-trip the same ordering key used by pagination queries.
        timestamp: Some(
            thread
                .created_at
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        updated_at: Some(
            thread
                .updated_at
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        model_provider: if thread.model_provider.is_empty() {
            fallback_provider.to_string()
        } else {
            thread.model_provider
        },
        cwd: path_utils::normalize_for_native_workdir(thread.cwd.as_path()),
        cli_version: thread.cli_version,
        source,
        git_info,
    }
}

pub(super) fn preview_from_rollout_items(items: &[RolloutItem]) -> String {
    items
        .iter()
        .find_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::UserMessage(user)) => Some(user.message.clone()),
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => match &event.item {
                codex_protocol::items::TurnItem::UserMessage(user) => Some(user.message()),
                _ => None,
            },
            RolloutItem::ResponseItem(item) => match codex_core::parse_turn_item(item) {
                Some(codex_protocol::items::TurnItem::UserMessage(user)) => Some(user.message()),
                _ => None,
            },
            _ => None,
        })
        .map(|preview| strip_user_message_prefix(preview.as_str()).to_string())
        .unwrap_or_default()
}

fn build_thread_from_snapshot(
    thread_id: ThreadId,
    session_id: String,
    config_snapshot: &ThreadConfigSnapshot,
    path: Option<PathBuf>,
    timestamps: (i64, i64),
) -> Thread {
    let (created_at, updated_at) = timestamps;
    Thread {
        project_id: None,
        id: thread_id.to_string(),
        extra: None,
        session_id,
        forked_from_id: None,
        parent_thread_id: config_snapshot.parent_thread_id.map(|id| id.to_string()),
        preview: String::new(),
        ephemeral: config_snapshot.ephemeral,
        history_mode: config_snapshot.history_mode,
        model_provider: config_snapshot.model_provider_id.clone(),
        created_at,
        updated_at,
        recency_at: Some(updated_at),
        status: ThreadStatus::NotLoaded,
        path,
        cwd: config_snapshot.cwd().clone(),
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
        agent_nickname: config_snapshot.session_source.get_nickname(),
        agent_role: config_snapshot.session_source.get_agent_role(),
        source: config_snapshot.session_source.clone().into(),
        thread_source: config_snapshot.thread_source.clone(),
        git_info: None,
        name: None,
        turns: Vec::new(),
    }
}

fn paginate_background_terminals(
    terminals: &[ThreadBackgroundTerminal],
    cursor: Option<String>,
    limit: Option<u32>,
) -> Result<(Vec<ThreadBackgroundTerminal>, Option<String>), JSONRPCErrorError> {
    let start = match cursor {
        Some(cursor) => {
            let cursor = cursor
                .parse::<u32>()
                .map_err(|err| invalid_request(format!("invalid cursor: {err}")))?;
            terminals
                .iter()
                .position(|terminal| {
                    terminal
                        .process_id
                        .parse::<u32>()
                        .is_ok_and(|process_id| process_id > cursor)
                })
                .unwrap_or(terminals.len())
        }
        None => 0,
    };
    let effective_limit = limit.unwrap_or(terminals.len() as u32).max(1) as usize;
    let end = start.saturating_add(effective_limit).min(terminals.len());
    let next_cursor = (end < terminals.len()).then(|| terminals[end - 1].process_id.clone());
    Ok((terminals[start..end].to_vec(), next_cursor))
}

fn build_thread_from_loaded_snapshot(
    thread_id: ThreadId,
    config_snapshot: &ThreadConfigSnapshot,
    loaded_thread: &CodexThread,
) -> Thread {
    build_thread_from_snapshot(
        thread_id,
        loaded_thread.session_configured().session_id.to_string(),
        config_snapshot,
        loaded_thread.rollout_path(),
        loaded_thread.fallback_metadata_timestamps(),
    )
}



