use crate::dispatch::DispatchEvents;
use crate::accepted_lines::AcceptedLineFingerprintEventInput;
use crate::accepted_lines::accepted_line_fingerprint_event_request;
use crate::events::AppServerRpcTransport;
use crate::events::CodexAppMentionedEventRequest;
use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexAppUsedEventRequest;
use crate::events::CodexCollabAgentToolCallEventParams;
use crate::events::CodexCollabAgentToolCallEventRequest;
use crate::events::CodexCommandExecutionEventParams;
use crate::events::CodexCommandExecutionEventRequest;
use crate::events::CodexCompactionEventRequest;
use crate::events::CodexDynamicToolCallEventParams;
use crate::events::CodexDynamicToolCallEventRequest;
use crate::events::CodexFileChangeEventParams;
use crate::events::CodexFileChangeEventRequest;

use crate::events::CodexHookRunEventRequest;
use crate::events::CodexImageGenerationEventParams;
use crate::events::CodexImageGenerationEventRequest;
use crate::events::CodexMcpToolCallEventParams;
use crate::events::CodexMcpToolCallEventRequest;
use crate::events::CodexPluginEventRequest;
use crate::events::CodexPluginInstallFailedEventRequest;
use crate::events::CodexPluginInstallFailedMetadata;
use crate::events::CodexPluginInstallRequestedEventRequest;
use crate::events::CodexPluginUsedEventRequest;
use crate::events::CodexReviewEventParams;
use crate::events::CodexReviewEventRequest;
use crate::events::CodexRuntimeMetadata;
use crate::events::CodexToolItemEventBase;
use crate::events::CodexTurnDeliveryEventRequest;
use crate::events::CodexTurnEventParams;
use crate::events::CodexTurnEventRequest;
use crate::events::CodexTurnSteerEventParams;
use crate::events::CodexTurnSteerEventRequest;
use crate::events::CodexWebSearchEventParams;
use crate::events::CodexWebSearchEventRequest;
use crate::events::FinalApprovalOutcome;
use crate::events::ReviewResolution;
use crate::events::ReviewStatus;
use crate::events::ReviewSubjectKind;
use crate::events::ReviewTrigger;
use crate::events::Reviewer;
use crate::events::SkillInvocationEventParams;
use crate::events::SkillInvocationEventRequest;
use crate::events::ThreadInitializedEvent;
use crate::events::ThreadInitializedEventParams;
use crate::events::ToolItemFailureKind;
use crate::events::ToolItemTerminalStatus;
use crate::events::TrackEventRequest;
use crate::events::WebSearchActionKind;
use crate::events::codex_app_metadata;
use crate::events::codex_compaction_event_params;

use crate::events::codex_hook_run_metadata;
use crate::events::codex_plugin_install_requested_metadata;
use crate::events::codex_plugin_metadata;
use crate::events::codex_plugin_used_metadata;
use crate::events::plugin_state_event_type;
use crate::events::subagent_source_name;
use crate::events::subagent_thread_started_event_request;
use crate::facts::AnalyticsFact;
use crate::facts::AnalyticsNotification;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::AppMentionedInput;
use crate::facts::AppUsedInput;
use crate::facts::CodexCompactionEvent;

use crate::facts::CustomAnalyticsFact;
use crate::facts::HookRunInput;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginStateChangedInput;
use crate::facts::PluginUsedInput;
use crate::facts::SkillInvokedInput;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::ThreadInitializationMode;
use crate::facts::TurnCodexError;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnProfile;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnStatus;
use crate::facts::TurnSteerRejectionReason;
use crate::facts::TurnSteerResult;
use crate::facts::TurnTokenUsageFact;
use crate::now_unix_seconds;
use crate::option_i64_to_u64;
use crate::serialize_enum_as_string;
use crate::usize_to_u64;
use codex_app_server_protocol::ClientResponse;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::CollabAgentStatus;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandAction;
use codex_app_server_protocol::CommandExecutionApprovalDecision;
use codex_app_server_protocol::CommandExecutionSource;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::FileChangeApprovalDecision;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::NetworkPolicyRuleAction;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ServerResponse;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnSteerResponse;
use codex_app_server_protocol::UserInput;
use codex_app_server_protocol::WebSearchAction;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SkillScope;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTiming;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionsResponse as CoreRequestPermissionsResponse;
use sha1::Digest;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

// Terminal facts can be dropped by the bounded analytics queue. Keep pending
// correlation state bounded even when those facts never reach the reducer.
const MAX_PENDING_ANALYTICS_ITEMS: usize = 4096;
// Core normally queues profile and usage before terminal publication.
// Give incomplete terminals a bounded catch-up window for reordered producers.
const TURN_ENRICHMENT_GRACE: Duration = Duration::from_millis(250);

// A global capacity limit with per-turn lookup/drop work.
struct ToolCorrelations<V> {
    by_turn: HashMap<String, HashMap<ToolItemKey, V>>,
    len: usize,
}

impl<V> Default for ToolCorrelations<V> {
    fn default() -> Self {
        Self { by_turn: HashMap::new(), len: 0 }
    }
}

impl<V> ToolCorrelations<V> {
    fn get_mut(&mut self, key: &ToolItemKey) -> Option<&mut V> {
        self.by_turn.get_mut(&key.turn_id)?.get_mut(key)
    }

    fn try_insert(&mut self, key: ToolItemKey, value: V) -> bool {
        if self.len >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.by_turn.get(&key.turn_id).is_some_and(|items| items.contains_key(&key))
        {
            tracing::warn!("dropping analytics tool correlation at capacity");
            return false;
        }
        let replaces = self.by_turn.entry(key.turn_id.clone()).or_default()
            .insert(key, value).is_some();
        if !replaces {
            self.len += 1;
        }
        true
    }

    fn remove(&mut self, key: &ToolItemKey) -> Option<V> {
        let items = self.by_turn.get_mut(&key.turn_id)?;
        let value = items.remove(key)?;
        self.len -= 1;
        if items.is_empty() {
            self.by_turn.remove(&key.turn_id);
        }
        Some(value)
    }

    fn take_turn(&mut self, turn_id: &str) -> HashMap<ToolItemKey, V> {
        let items = self.by_turn.remove(turn_id).unwrap_or_default();
        self.len -= items.len();
        items
    }

    fn keys(&self) -> impl Iterator<Item = &ToolItemKey> {
        self.by_turn.values().flat_map(HashMap::keys)
    }
}

#[derive(Default)]
pub(crate) struct AnalyticsReducer {
    retirement_pending: bool,
    retirement_dirty: bool,
    delivery_loss_epoch: u64,
    delivery_gap_active: bool,
    requests: HashMap<(u64, RequestId), (Instant, RequestState)>,
    pending_steers_by_turn: HashMap<String, usize>,
    turns: HashMap<String, TurnState>,
    turn_order: VecDeque<String>,
    pending_completions: HashSet<String>,
    connections: HashMap<u64, ConnectionState>,
    threads: HashMap<String, ThreadAnalyticsState>,
    tool_items_in_progress: ToolCorrelations<PendingToolItem>,
    pending_reviews: HashMap<RequestId, PendingReviewState>,
    pending_review_ids_by_turn: HashMap<String, HashSet<RequestId>>,
    pending_review_ids_by_item: HashMap<ToolItemKey, HashSet<RequestId>>,
    item_review_summaries: ToolCorrelations<ItemReviewSummary>,
}

struct ConnectionState {
    closed: bool,
    app_server_client: CodexAppServerClientMetadata,
    runtime: CodexRuntimeMetadata,
}

#[derive(Default)]
struct ThreadAnalyticsState {
    retire_when_unreferenced: bool,
    connection_id: Option<u64>,
    metadata: Option<ThreadMetadataState>,
    originator: Option<String>,
}

impl ThreadAnalyticsState {
    fn app_server_client(
        &self,
        connection_state: &ConnectionState,
    ) -> CodexAppServerClientMetadata {
        let mut app_server_client = connection_state.app_server_client.clone();
        if let Some(originator) = self.originator.as_ref() {
            app_server_client.product_client_id.clone_from(originator);
        }
        app_server_client
    }
}

#[derive(Clone, Copy)]
struct AnalyticsDropSite<'a> {
    event_name: &'static str,
    thread_id: &'a str,
    turn_id: Option<&'a str>,
    review_id: Option<&'a str>,
    item_id: Option<&'a str>,
}

impl<'a> AnalyticsDropSite<'a> {
    fn review(input: &'a PendingReviewState) -> Self {
        Self {
            event_name: "review",
            thread_id: &input.thread_id,
            turn_id: Some(&input.turn_id),
            review_id: Some(&input.review_id),
            item_id: input.item_id.as_deref(),
        }
    }

    fn compaction(input: &'a CodexCompactionEvent) -> Self {
        Self {
            event_name: "compaction",
            thread_id: &input.thread_id,
            turn_id: Some(&input.turn_id),
            review_id: None,
            item_id: None,
        }
    }



    fn tool_item_parts(thread_id: &'a str, turn_id: &'a str, item_id: &'a str) -> Self {
        Self {
            event_name: "tool item",
            thread_id,
            turn_id: Some(turn_id),
            review_id: None,
            item_id: Some(item_id),
        }
    }

    fn turn_steer(thread_id: &'a str) -> Self {
        Self {
            event_name: "turn steer",
            thread_id,
            turn_id: None,
            review_id: None,
            item_id: None,
        }
    }

    fn turn(thread_id: &'a str, turn_id: &'a str) -> Self {
        Self {
            event_name: "turn",
            thread_id,
            turn_id: Some(turn_id),
            review_id: None,
            item_id: None,
        }
    }
}

enum MissingAnalyticsContext {
    ThreadConnection,
    Connection { connection_id: u64 },
    ThreadMetadata,
}

#[derive(Clone)]
pub(crate) struct PendingReviewState {
    thread_id: String,
    turn_id: String,
    item_id: Option<String>,
    review_id: String,
    subject_kind: ReviewSubjectKind,
    subject_name: String,
    trigger: ReviewTrigger,
    started_at_ms: u64,
    requested_additional_permissions: bool,
    requested_network_access: bool,
}

#[derive(Clone, Default)]
struct ItemReviewSummary {
    review_count: u64,
    user_review_count: u64,
    final_approval_outcome: Option<FinalApprovalOutcome>,
    final_failure_kind: Option<ToolItemFailureKind>,
    requested_additional_permissions: bool,
    requested_network_access: bool,
}

#[derive(Clone)]
struct ThreadMetadataState {
    session_id: String,
    thread_source: Option<ThreadSource>,
    initialization_mode: ThreadInitializationMode,
    subagent_source: Option<String>,
    parent_thread_id: Option<String>,
}

impl ThreadMetadataState {
    fn from_thread_metadata(
        session_id: String,
        session_source: &SessionSource,
        thread_source: Option<ThreadSource>,
        parent_thread_id: Option<String>,
        initialization_mode: ThreadInitializationMode,
    ) -> Self {
        let subagent_source = match session_source {
            SessionSource::SubAgent(subagent_source) => Some(subagent_source_name(subagent_source)),
            SessionSource::Cli
            | SessionSource::VSCode
            | SessionSource::Exec
            | SessionSource::Mcp
            | SessionSource::Custom(_)
            | SessionSource::Internal(_)
            | SessionSource::Unknown => None,
        };
        Self {
            session_id,
            thread_source,
            initialization_mode,
            subagent_source,
            parent_thread_id,
        }
    }
}

enum RequestState {
    TurnStart(PendingTurnStartState),
    TurnSteer(PendingTurnSteerState),
}

struct PendingTurnStartState {
    thread_id: String,
    num_input_images: usize,
}

struct PendingTurnSteerState {
    thread_id: String,
    expected_turn_id: String,
    num_input_images: usize,
    created_at: u64,
}

#[derive(Clone)]
struct CompletedTurnState {
    finalize_after: Instant,
    abandoned_tools: Option<(ToolItemTerminalStatus, u64)>,
    status: Option<TurnStatus>,
    turn_error: Option<CodexErrorInfo>,
    completed_at: Option<u64>,
    duration_ms: Option<u64>,
}

#[derive(Default)]
struct TurnState {
    start_baseline_seen: bool,
    steer_history_incomplete: bool,
    tool_counts_incomplete: bool,
    review_history_incomplete: bool,
    emitted: bool,
    connection_id: Option<u64>,
    thread_id: Option<String>,
    num_input_images: Option<usize>,
    resolved_config: Option<TurnResolvedConfigFact>,
    started_at: Option<u64>,
    token_usage: Option<TokenUsage>,
    profile: Option<TurnProfile>,
    timing: Option<TurnTiming>,
    completed: Option<CompletedTurnState>,
    codex_error: Option<TurnCodexError>,
    accepted_line_counts: Option<crate::accepted_lines::AcceptedLineCounts>,
    steer_count: usize,
    tool_counts: TurnToolCounts,
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct ToolItemKey {
    thread_id: String,
    turn_id: String,
    item_id: String,
}

struct PendingToolItem {
    started_at_ms: u64,
    item: AnalyticsToolItem,
}

#[derive(Default)]
struct TurnToolCounts {
    total: usize,
    shell_command: usize,
    file_change: usize,
    mcp_tool_call: usize,
    dynamic_tool_call: usize,
    subagent_tool_call: usize,
    web_search: usize,
    image_generation: usize,
}

impl TurnToolCounts {
    fn record(&mut self, item: &AnalyticsToolItem) {
        match &item.kind {
            ToolAnalyticsKind::Command { .. } => self.shell_command += 1,
            ToolAnalyticsKind::FileChange { .. } => self.file_change += 1,
            ToolAnalyticsKind::Mcp { .. } => self.mcp_tool_call += 1,
            ToolAnalyticsKind::Dynamic { .. } => self.dynamic_tool_call += 1,
            ToolAnalyticsKind::Collab { .. } => self.subagent_tool_call += 1,
            ToolAnalyticsKind::WebSearch { .. } => self.web_search += 1,
            ToolAnalyticsKind::ImageGeneration { .. } => self.image_generation += 1,
        }
        self.total += 1;
    }
}

impl AnalyticsReducer {
    pub(crate) fn reset_for_auth_transition(&mut self) {
        // Connection capabilities/runtime are account-independent. Everything
        // tied to threads, turns, approvals and pending requests is retired.
        let mut connections = std::mem::take(&mut self.connections);
        connections.retain(|_, connection| !connection.closed);
        let loss_epoch = self.delivery_loss_epoch;
        let gap_active = self.delivery_gap_active;
        *self = Self::default();
        self.connections = connections;
        self.delivery_loss_epoch = loss_epoch;
        self.delivery_gap_active = gap_active;
    }
    fn retire_closed_metadata(&mut self) {
        if !self.retirement_pending || !std::mem::take(&mut self.retirement_dirty) {
            return;
        }
        let mut protected = self
            .turns
            .values()
            .filter(|turn| !turn.emitted)
            .filter_map(|turn| turn.thread_id.clone())
            .collect::<std::collections::HashSet<_>>();
        protected.extend(self.requests.values().map(|(_, request)| match request {
            RequestState::TurnStart(request) => request.thread_id.clone(),
            RequestState::TurnSteer(request) => request.thread_id.clone(),
        }));
        protected.extend(
            self.pending_reviews
                .values()
                .map(|review| review.thread_id.clone()),
        );
        protected.extend(
            self.tool_items_in_progress
                .keys()
                .map(|key| key.thread_id.clone()),
        );
        protected.extend(
            self.item_review_summaries
                .keys()
                .map(|key| key.thread_id.clone()),
        );
        protected.extend(
            self.threads
                .iter()
                .filter(|(_, thread)| !thread.retire_when_unreferenced)
                .map(|(id, _)| id.clone()),
        );
        let mut ancestors = protected.iter().cloned().collect::<Vec<_>>();
        while let Some(id) = ancestors.pop() {
            if let Some(parent) = self
                .threads
                .get(&id)
                .and_then(|thread| thread.metadata.as_ref())
                .and_then(|metadata| metadata.parent_thread_id.as_ref())
                && protected.insert(parent.clone())
            {
                ancestors.push(parent.clone());
            }
        }
        self.threads
            .retain(|id, thread| !thread.retire_when_unreferenced || protected.contains(id));
        let mut connections = self
            .requests
            .keys()
            .map(|(id, _)| *id)
            .collect::<std::collections::HashSet<_>>();
        connections.extend(
            self.turns
                .values()
                .filter(|turn| !turn.emitted)
                .filter_map(|turn| turn.connection_id),
        );
        connections.extend(
            self.threads
                .values()
                .filter_map(|thread| thread.connection_id),
        );
        self.connections
            .retain(|id, connection| !connection.closed || connections.contains(id));
        self.retirement_pending = self
            .connections
            .values()
            .any(|connection| connection.closed)
            || self
                .threads
                .values()
                .any(|thread| thread.retire_when_unreferenced);
    }

    fn admit_thread_metadata(&mut self, thread_id: &str) -> bool {
        if self.threads.contains_key(thread_id) || self.threads.len() < MAX_PENDING_ANALYTICS_ITEMS
        {
            return true;
        }
        self.retire_closed_metadata();
        if self.threads.len() < MAX_PENDING_ANALYTICS_ITEMS {
            return true;
        }
        tracing::warn!(
            thread_id,
            "analytics context unavailable: thread metadata capacity reached"
        );
        false
    }

    fn ingest_connection_closed(&mut self, connection_id: u64) {
        if let Some(connection) = self.connections.get_mut(&connection_id) {
            connection.closed = true;
            self.retirement_pending = true;
            self.retirement_dirty = true;
        }
        // A closed connection cannot produce a new acknowledged RPC response.
        let requests = self.requests.keys()
            .filter(|(id, _)| *id == connection_id)
            .cloned().collect::<Vec<_>>();
        for key in requests {
            if let Some(RequestState::TurnSteer(request)) = self.remove_request(&key)
                && let Some(turn) = self.turns.get_mut(&request.expected_turn_id)
            {
                turn.steer_history_incomplete = true;
            }
        }
        let affected_threads = self.threads.keys().filter(|thread_id| {
            self.thread_connection_id(thread_id) == Some(connection_id)
        }).cloned().collect::<Vec<_>>();
        for thread_id in affected_threads {
            if let Some(thread) = self.threads.get_mut(&thread_id) {
                thread.retire_when_unreferenced = true;
                self.retirement_pending = true;
            self.retirement_dirty = true;
            }
        }
    }

    pub(crate) fn observe_delivery_loss(&mut self, epoch: u64) {
        if epoch == self.delivery_loss_epoch && epoch != u64::MAX {
            return;
        }
        self.delivery_loss_epoch = epoch;
        self.delivery_gap_active = true;
        for turn in self.turns.values_mut() {
            turn.tool_counts_incomplete = true;
            turn.steer_history_incomplete = true;
            turn.review_history_incomplete = true;
        }
    }

    pub(crate) fn delivery_queue_drained(&mut self, epoch: u64) {
        self.observe_delivery_loss(epoch);
        // Pending turns retain their gap. Only a later accepted baseline can
        // establish a fresh complete observation window after a real drain.
        self.delivery_gap_active = epoch == u64::MAX;
    }

    // Keep recent completed IDs as lightweight markers so late facts cannot
    // recreate their payloads. Retain the same FIFO horizon for all turn IDs.
    async fn turn_state(
        &mut self,
        turn_id: &str,
        out: &mut DispatchEvents,
    ) -> Option<&mut TurnState> {
        if !self.turns.contains_key(turn_id) {
            if self.turns.len() >= MAX_PENDING_ANALYTICS_ITEMS
                && let Some(oldest) = self.turn_order.pop_front()
            {
                if self.turns.get(&oldest).is_some_and(|turn| turn.completed.is_some()) {
                    // A terminal fact already accepted by the reducer must
                    // get the drain fallback before its state is retired.
                    // Leave metadata retirement to the normal ingest boundary:
                    // the incoming fact has not attached its thread yet.
                    self.emit_turn_event(&oldest, out, true).await;
                }
                self.turns.remove(&oldest);
                self.pending_completions.remove(&oldest);
                self.clear_turn_items(&oldest);
                self.clear_pending_reviews(&oldest);
                self.retirement_dirty = true;
            }
            self.turn_order.push_back(turn_id.to_string());
            self.turns.insert(
                turn_id.to_string(),
                TurnState {
                    tool_counts_incomplete: self.delivery_gap_active,
                    steer_history_incomplete: self.delivery_gap_active,
                    review_history_incomplete: self.delivery_gap_active,
                    ..TurnState::default()
                },
            );
        }
        self.turns.get_mut(turn_id).filter(|turn| !turn.emitted)
    }

    fn clear_turn_items(&mut self, turn_id: &str) {
        self.tool_items_in_progress.take_turn(turn_id);
        self.item_review_summaries.take_turn(turn_id);
    }

    pub(crate) async fn ingest(&mut self, input: AnalyticsFact, out: &mut DispatchEvents) {
        match input {
            AnalyticsFact::AuthBound { .. } => {
                // Queue admission owns unbinding; never ingest a nested or
                // unverified authority envelope as ordinary telemetry.
                return;
            }
            AnalyticsFact::ConnectionClosed { connection_id } => {
                self.ingest_connection_closed(connection_id)
            }
            AnalyticsFact::Initialize {
                connection_id,
                params,
                product_client_id,
                runtime,
                rpc_transport,
            } => {
                self.ingest_initialize(
                    connection_id,
                    params,
                    product_client_id,
                    runtime,
                    rpc_transport,
                );
            }
            AnalyticsFact::TurnRequest { connection_id, request_id, request } => {
                self.ingest_turn_request(connection_id, request_id, request, out).await;
            }
            AnalyticsFact::ClientResponse {
                connection_id,
                request_id,
                response,
                thread_originator,
            } => {
                if let Some(response) = response.into_client_response(request_id) {
                    self.ingest_response(connection_id, response, thread_originator, out)
                        .await;
                }
            }
            AnalyticsFact::ErrorResponse {
                connection_id,
                request_id,
                error_type,
            } => {
                self.ingest_error_response(connection_id, request_id, error_type, out);
            }
            AnalyticsFact::Notification(notification) => {
                self.ingest_notification(*notification, out).await;
            }
            AnalyticsFact::ServerRequest { request_id, review } => {
                self.insert_pending_review(request_id, *review, out).await;
            }
            AnalyticsFact::ServerResponse {
                completed_at_ms,
                response,
            } => {
                self.ingest_server_response(completed_at_ms, *response, out);
            }
            AnalyticsFact::EffectivePermissionsApprovalResponse {
                completed_at_ms,
                request_id,
                response,
            } => {
                self.ingest_effective_permissions_approval_response(
                    completed_at_ms,
                    request_id,
                    *response,
                    out,
                );
            }
            AnalyticsFact::ServerRequestAborted {
                completed_at_ms,
                request_id,
            } => {
                self.ingest_server_request_aborted(completed_at_ms, request_id, out);
            }
            AnalyticsFact::Custom(input) => match input {
                CustomAnalyticsFact::SubAgentThreadStarted(input) => {
                    self.ingest_subagent_thread_started(input, out);
                }
                CustomAnalyticsFact::Compaction(input) => {
                    self.ingest_compaction(*input, out);
                }

                CustomAnalyticsFact::TurnResolvedConfig(input) => {
                    self.ingest_turn_resolved_config(*input, out).await;
                }
                CustomAnalyticsFact::TurnTokenUsage(input) => {
                    self.ingest_turn_token_usage(*input, out).await;
                }
                CustomAnalyticsFact::TurnProfile(input) => {
                    self.ingest_turn_profile(*input, out).await;
                }
                CustomAnalyticsFact::TurnDelivery(input) => {
                    out.push(TrackEventRequest::TurnDelivery(Box::new(
                        CodexTurnDeliveryEventRequest {
                            event_type: "codex_turn_delivery",
                            event_params: *input,
                        },
                    )));
                }
                CustomAnalyticsFact::TurnCodexError(input) => {
                    self.ingest_turn_codex_error(*input, out).await;
                }
                CustomAnalyticsFact::SkillInvoked(input) => {
                    self.ingest_skill_invoked(input, out);
                }
                CustomAnalyticsFact::AppMentioned(input) => {
                    self.ingest_app_mentioned(input, out);
                }
                CustomAnalyticsFact::AppUsed(input) => {
                    self.ingest_app_used(input, out);
                }
                CustomAnalyticsFact::HookRun(input) => {
                    self.ingest_hook_run(input, out);
                }
                CustomAnalyticsFact::PluginUsed(input) => {
                    self.ingest_plugin_used(input, out);
                }
                CustomAnalyticsFact::PluginInstallRequested(input) => {
                    self.ingest_plugin_install_requested(input, out);
                }
                CustomAnalyticsFact::PluginStateChanged(input) => {
                    self.ingest_plugin_state_changed(input, out);
                }
                CustomAnalyticsFact::PluginInstallFailed(input) => {
                    self.ingest_plugin_install_failed(input, out);
                }
            },
        }
        self.retire_closed_metadata();
    }

    fn ingest_initialize(
        &mut self,
        connection_id: u64,
        params: InitializeParams,
        product_client_id: String,
        runtime: CodexRuntimeMetadata,
        rpc_transport: AppServerRpcTransport,
    ) {
        if self.connections.len() >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.connections.contains_key(&connection_id)
        {
            self.retire_closed_metadata();
            if self.connections.len() >= MAX_PENDING_ANALYTICS_ITEMS {
                tracing::warn!(
                    connection_id,
                    "analytics context unavailable: connection metadata capacity reached"
                );
                return;
            }
        }
        self.connections.insert(
            connection_id,
            ConnectionState {
                closed: false,
                app_server_client: CodexAppServerClientMetadata {
                    product_client_id,
                    client_name: Some(params.client_info.name),
                    client_version: Some(params.client_info.version),
                    rpc_transport,
                    experimental_api_enabled: params
                        .capabilities
                        .map(|capabilities| capabilities.experimental_api),
                },
                runtime,
            },
        );
    }

    fn ingest_subagent_thread_started(
        &mut self,
        input: SubAgentThreadStartedInput,
        out: &mut DispatchEvents,
    ) {
        if !self.admit_thread_metadata(&input.thread_id) {
            return;
        }
        let parent_thread_id = input.parent_thread_id.clone();
        let inherited = parent_thread_id.as_deref().and_then(|id| self.thread_connection_id(id));
        let thread_state = self.threads.entry(input.thread_id.clone()).or_default();
        if thread_state.connection_id.is_none() {
            thread_state.connection_id = inherited;
        }
        thread_state.retire_when_unreferenced = false;
        thread_state
            .originator
            .get_or_insert_with(|| input.product_client_id.clone());
        thread_state
            .metadata
            .get_or_insert_with(|| ThreadMetadataState {
                session_id: input.session_id.clone(),
                thread_source: Some(ThreadSource::Subagent),
                initialization_mode: ThreadInitializationMode::New,
                subagent_source: Some(subagent_source_name(&input.subagent_source)),
                parent_thread_id,
            });
        out.push(TrackEventRequest::ThreadInitialized(
            subagent_thread_started_event_request(input),
        ));
    }

    async fn ingest_turn_request(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        request: crate::facts::TurnRequestFact,
        out: &mut DispatchEvents,
    ) {
        let state = match request {
            crate::facts::TurnRequestFact::Start { thread_id, num_input_images } => RequestState::TurnStart(
                PendingTurnStartState { thread_id, num_input_images }),
            crate::facts::TurnRequestFact::Steer { thread_id, expected_turn_id, num_input_images } => RequestState::TurnSteer(
                PendingTurnSteerState { thread_id, expected_turn_id, num_input_images, created_at: now_unix_seconds() }),
        };
        let key = (connection_id, request_id);
        if self.requests.len() >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.requests.contains_key(&key)
        {
            let oldest = self.requests.iter().min_by_key(|(_, (admitted_at, state))| {
                let known_finished = match state {
                    RequestState::TurnStart(_) => false,
                    RequestState::TurnSteer(request) => self.turns.get(&request.expected_turn_id)
                        .is_some_and(|turn| turn.completed.is_some() || turn.emitted),
                };
                (!known_finished, *admitted_at)
            }).map(|(key, _)| key.clone());
            if let Some(oldest) = oldest
                && let Some(RequestState::TurnSteer(request)) = self.remove_request(&oldest)
                && let Some(turn) = self.turn_state(&request.expected_turn_id, out).await
            {
                turn.steer_history_incomplete = true;
            }
            tracing::warn!("retiring analytics RPC correlation at capacity");
        }
        self.remove_request(&key);
        if let RequestState::TurnSteer(request) = &state {
            *self.pending_steers_by_turn.entry(request.expected_turn_id.clone()).or_default() += 1;
        }
        self.requests.insert(key, (Instant::now(), state));
    }

    fn remove_request(&mut self, key: &(u64, RequestId)) -> Option<RequestState> {
        let (_, state) = self.requests.remove(key)?;
        if let RequestState::TurnSteer(request) = &state
            && let Some(count) = self.pending_steers_by_turn.get_mut(&request.expected_turn_id)
        {
            *count -= 1;
            if *count == 0 {
                self.pending_steers_by_turn.remove(&request.expected_turn_id);
            }
        }
        self.retirement_dirty = true;
        Some(state)
    }


    async fn ingest_turn_resolved_config(
        &mut self,
        input: TurnResolvedConfigFact,
        out: &mut DispatchEvents,
    ) {
        let turn_id = input.turn_id.clone();
        let thread_id = input.thread_id.clone();
        let num_input_images = input.num_input_images;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id = Some(thread_id);
        turn_state.num_input_images = Some(num_input_images);
        turn_state.resolved_config = Some(input);
    }

    async fn ingest_turn_token_usage(
        &mut self,
        input: TurnTokenUsageFact,
        out: &mut DispatchEvents,
    ) {
        let turn_id = input.turn_id.clone();
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id = Some(input.thread_id);
        turn_state.token_usage = Some(input.token_usage);
    }

    async fn ingest_turn_profile(
        &mut self,
        input: TurnProfileFact,
        out: &mut DispatchEvents,
    ) {
        let TurnProfileFact {
            turn_id,
            profile,
            timing,
        } = input;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.profile = Some(profile);
        if let Some(timing) = timing {
            turn_state.timing = Some(timing);
        }
    }

    async fn ingest_turn_codex_error(
        &mut self,
        input: TurnCodexErrorFact,
        out: &mut DispatchEvents,
    ) {
        let TurnCodexErrorFact {
            turn_id,
            thread_id,
            error,
        } = input;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id.get_or_insert(thread_id);
        turn_state.codex_error = Some(error);
    }

    fn ingest_skill_invoked(&mut self, input: SkillInvokedInput, out: &mut DispatchEvents) {
        let SkillInvokedInput { tracking, invocations } = input;
        for invocation in invocations {
            if out.is_full() {
                out.dropped = true;
                break;
            }
            let skill_scope = match invocation.skill_scope {
                SkillScope::User => "user",
                SkillScope::Repo => "repo",
                SkillScope::System => "system",
                SkillScope::Admin => "admin",
            };
            out.push_with_repo(TrackEventRequest::SkillInvocation(SkillInvocationEventRequest {
                event_type: "skill_invocation",
                skill_id: String::new(), // filled only after repository resolution
                skill_name: invocation.skill_name,
                event_params: SkillInvocationEventParams {
                    thread_id: Some(tracking.thread_id.clone()),
                    turn_id: Some(tracking.turn_id.clone()),
                    invoke_type: Some(invocation.invocation_type),
                    model_slug: Some(tracking.model_slug.clone()),
                    product_client_id: Some(tracking.product_client_id.clone()),
                    repo_url: None,
                    skill_scope: Some(skill_scope.to_string()),
                    plugin_id: invocation.plugin_id,
                },
            }), Some(invocation.skill_path));
        }
    }

    fn ingest_app_mentioned(&mut self, input: AppMentionedInput, out: &mut DispatchEvents) {
        let AppMentionedInput { tracking, mentions } = input;
        for mention in mentions {
            if out.is_full() {
                out.dropped = true;
                break;
            }
            out.push(TrackEventRequest::AppMentioned(CodexAppMentionedEventRequest {
                event_type: "codex_app_mentioned",
                event_params: codex_app_metadata(&tracking, mention),
            }));
        }
    }

    fn ingest_app_used(&mut self, input: AppUsedInput, out: &mut DispatchEvents) {
        let AppUsedInput { tracking, app } = input;
        let event_params = codex_app_metadata(&tracking, app);
        out.push(TrackEventRequest::AppUsed(CodexAppUsedEventRequest {
            event_type: "codex_app_used",
            event_params,
        }));
    }

    fn ingest_hook_run(&mut self, input: HookRunInput, out: &mut DispatchEvents) {
        let HookRunInput { tracking, hook } = input;
        out.push(TrackEventRequest::HookRun(CodexHookRunEventRequest {
            event_type: "codex_hook_run",
            event_params: codex_hook_run_metadata(&tracking, hook),
        }));
    }

    fn ingest_plugin_used(&mut self, input: PluginUsedInput, out: &mut DispatchEvents) {
        let PluginUsedInput { tracking, plugin } = input;
        out.push(TrackEventRequest::PluginUsed(CodexPluginUsedEventRequest {
            event_type: "codex_plugin_used",
            event_params: codex_plugin_used_metadata(&tracking, plugin),
        }));
    }

    fn ingest_plugin_install_requested(
        &mut self,
        input: PluginInstallRequestedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginInstallRequestedInput { tracking, request } = input;
        out.push(TrackEventRequest::PluginInstallRequested(
            CodexPluginInstallRequestedEventRequest {
                event_type: "codex_plugin_install_requested",
                event_params: codex_plugin_install_requested_metadata(&tracking, request),
            },
        ));
    }

    fn ingest_plugin_state_changed(
        &mut self,
        input: PluginStateChangedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginStateChangedInput { plugin, state } = input;
        let event = CodexPluginEventRequest {
            event_type: plugin_state_event_type(state),
            event_params: codex_plugin_metadata(plugin),
        };
        out.push(TrackEventRequest::PluginStateChanged(event));
    }

    fn ingest_plugin_install_failed(
        &mut self,
        input: PluginInstallFailedInput,
        out: &mut DispatchEvents,
    ) {
        let PluginInstallFailedInput {
            plugin,
            source,
            error_type,
        } = input;
        out.push(TrackEventRequest::PluginInstallFailed(
            CodexPluginInstallFailedEventRequest {
                event_type: "codex_plugin_install_failed",
                event_params: CodexPluginInstallFailedMetadata {
                    plugin: codex_plugin_metadata(plugin),
                    source,
                    error_type,
                },
            },
        ));
    }



    async fn ingest_response(
        &mut self,
        connection_id: u64,
        response: ClientResponse,
        thread_originator: Option<String>,
        out: &mut DispatchEvents,
    ) {
        match response {
            ClientResponse::ThreadStart { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::New,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::ThreadResume { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::Resumed,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::ThreadFork { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::Forked,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::TurnStart {
                request_id,
                response,
            } => {
                let turn_id = response.turn.id;
                let Some(RequestState::TurnStart(pending_request)) =
                    self.remove_request(&(connection_id, request_id))
                else {
                    return;
                };
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.connection_id = Some(connection_id);
                turn_state.thread_id = Some(pending_request.thread_id);
                turn_state.num_input_images = Some(pending_request.num_input_images);
            }
            ClientResponse::TurnSteer {
                request_id,
                response,
            } => {
                self.ingest_turn_steer_response(connection_id, request_id, response, out);
            }
            _ => {}
        }
    }

    async fn insert_pending_review(
        &mut self,
        request_id: RequestId,
        review: PendingReviewState,
        out: &mut DispatchEvents,
    ) {
        // Seed state before retaining the review, so summary pressure can
        // qualify the turn even if its normal baseline has not arrived yet.
        if self.turn_state(&review.turn_id, out).await.is_none() {
            return;
        }
        if self.pending_reviews.len() >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.pending_reviews.contains_key(&request_id)
        {
            tracing::warn!("dropping analytics review correlation at capacity");
            if let Some(turn) = self.turns.get_mut(&review.turn_id) {
                turn.review_history_incomplete = true;
            }
            return;
        }
        self.remove_pending_review(&request_id);
        self.pending_review_ids_by_turn.entry(review.turn_id.clone())
            .or_default().insert(request_id.clone());
        if let Some(key) = item_review_summary_key(&review) {
            self.pending_review_ids_by_item.entry(key).or_default().insert(request_id.clone());
        }
        self.pending_reviews.insert(request_id, review);
    }

    fn remove_pending_review(&mut self, request_id: &RequestId) -> Option<PendingReviewState> {
        let review = self.pending_reviews.remove(request_id)?;
        if let Some(ids) = self.pending_review_ids_by_turn.get_mut(&review.turn_id) {
            ids.remove(request_id);
            if ids.is_empty() {
                self.pending_review_ids_by_turn.remove(&review.turn_id);
            }
        }
        if let Some(key) = item_review_summary_key(&review)
            && let Some(ids) = self.pending_review_ids_by_item.get_mut(&key)
        {
            ids.remove(request_id);
            if ids.is_empty() {
                self.pending_review_ids_by_item.remove(&key);
            }
        }
        self.retirement_dirty = true;
        Some(review)
    }

    fn clear_pending_reviews(&mut self, turn_id: &str) {
        if let Some(reviews) = self.pending_review_ids_by_turn.remove(turn_id) {
            for request_id in reviews {
                self.remove_pending_review(&request_id);
            }
        }
    }

    fn review_at_tool_terminal(
        &self,
        key: &ToolItemKey,
        mut summary: Option<ItemReviewSummary>,
    ) -> (Option<ItemReviewSummary>, bool) {
        let mut pending = false;
        for request in self.pending_review_ids_by_item.get(key).into_iter().flatten() {
            let Some(review) = self.pending_reviews.get(request) else { continue };
            pending = true;
            let summary = summary.get_or_insert_with(ItemReviewSummary::default);
            summary.requested_additional_permissions |= review.requested_additional_permissions;
            summary.requested_network_access |= review.requested_network_access;
        }
        (summary, pending)
    }

    fn ingest_server_response(
        &mut self,
        completed_at_ms: u64,
        response: ServerResponse,
        out: &mut DispatchEvents,
    ) {
        match response {
            ServerResponse::CommandExecutionRequestApproval {
                request_id,
                response,
            } => {
                let Some(pending_review) = self.remove_pending_review(&request_id) else {
                    return;
                };
                let (status, resolution) = command_execution_review_result(response.decision);
                self.emit_review_event(
                    pending_review,
                    Reviewer::User,
                    status,
                    resolution,
                    completed_at_ms,
                    out,
                );
            }
            ServerResponse::FileChangeRequestApproval {
                request_id,
                response,
            } => {
                let Some(pending_review) = self.remove_pending_review(&request_id) else {
                    return;
                };
                let (status, resolution) = file_change_review_result(response.decision);
                self.emit_review_event(
                    pending_review,
                    Reviewer::User,
                    status,
                    resolution,
                    completed_at_ms,
                    out,
                );
            }
            _ => {}
        }
    }

    fn ingest_effective_permissions_approval_response(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        response: CoreRequestPermissionsResponse,
        out: &mut DispatchEvents,
    ) {
        let Some(pending_review) = self.remove_pending_review(&request_id) else {
            return;
        };
        let (status, resolution) = effective_permissions_review_result(&response);
        self.emit_review_event(
            pending_review,
            Reviewer::User,
            status,
            resolution,
            completed_at_ms,
            out,
        );
    }

    fn ingest_server_request_aborted(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        out: &mut DispatchEvents,
    ) {
        let Some(pending_review) = self.remove_pending_review(&request_id) else {
            return;
        };
        self.emit_review_event(
            pending_review,
            Reviewer::User,
            ReviewStatus::Aborted,
            ReviewResolution::None,
            completed_at_ms,
            out,
        );
    }

    fn ingest_error_response(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut DispatchEvents,
    ) {
        let Some(request) = self.remove_request(&(connection_id, request_id)) else {
            return;
        };
        self.ingest_request_error_response(connection_id, request, error_type, out);
    }

    fn ingest_request_error_response(
        &mut self,
        connection_id: u64,
        request: RequestState,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut DispatchEvents,
    ) {
        match request {
            RequestState::TurnStart(_) => {}
            RequestState::TurnSteer(pending_request) => {
                self.ingest_turn_steer_error_response(
                    connection_id,
                    pending_request,
                    error_type,
                    out,
                );
            }
        }
    }

    fn ingest_turn_steer_error_response(
        &mut self,
        connection_id: u64,
        pending_request: PendingTurnSteerState,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut DispatchEvents,
    ) {
        self.emit_turn_steer_event(
            connection_id,
            pending_request,
            /*accepted_turn_id*/ None,
            TurnSteerResult::Rejected,
            rejection_reason_from_error_type(error_type),
            out,
        );
    }

    async fn ingest_notification(
        &mut self,
        notification: AnalyticsNotification,
        out: &mut DispatchEvents,
    ) {
        match notification {
            AnalyticsNotification::Protocol(ServerNotification::ThreadClosed(notification)) => {
                if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                    thread.retire_when_unreferenced = true;
                    self.retirement_pending = true;
                    self.retirement_dirty = true;
                }
            }
            AnalyticsNotification::Protocol(ServerNotification::ThreadArchived(notification)) => {
                if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                    thread.retire_when_unreferenced = true;
                    self.retirement_pending = true;
                    self.retirement_dirty = true;
                }
            }
            AnalyticsNotification::Protocol(ServerNotification::ThreadUnarchived(notification)) => {
                if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                    thread.retire_when_unreferenced = false;
                }
            }
            AnalyticsNotification::ToolStarted { item, thread_id, turn_id, started_at_ms } => {
                let Some(started_at_ms) = option_i64_to_u64(Some(started_at_ms))
                else {
                    return;
                };
                let item_id = item.id.clone();
                if self
                    .turns
                    .get(&turn_id)
                    .is_some_and(|turn| turn.emitted || turn.completed.is_some())
                {
                    return;
                }
                let key = ToolItemKey {
                    thread_id,
                    turn_id: turn_id.clone(),
                    item_id,
                };
                if !self.tool_items_in_progress.try_insert(key, PendingToolItem {
                    started_at_ms,
                    item,
                }) && let Some(turn) = self.turn_state(&turn_id, out).await
                {
                    turn.tool_counts_incomplete = true;
                }
            }
            AnalyticsNotification::ToolCompleted { item, thread_id, turn_id, completed_at_ms } => {
                let item_id = item.id.as_str();
                let key = ToolItemKey {
                    thread_id: thread_id.clone(),
                    turn_id: turn_id.clone(),
                    item_id: item_id.to_string(),
                };
                let pending_item = self.tool_items_in_progress.remove(&key);
                let review_summary = self.item_review_summaries.remove(&key);
                self.retirement_dirty |= pending_item.is_some() || review_summary.is_some();
                let Some(turn_state) = self.turns.get_mut(&turn_id) else {
                    tracing::warn!(
                        thread_id = %thread_id,
                        turn_id = %turn_id,
                        item_id,
                        "dropping turn tool count update: missing turn state"
                    );
                    return;
                };
                if turn_state.emitted {
                    return;
                }
                turn_state.tool_counts.record(&item);
                let Some(pending_item) = pending_item else {
                    tracing::warn!(
                        thread_id = %thread_id,
                        turn_id = %turn_id,
                        item_id,
                        "dropping tool item analytics event: missing item started notification"
                    );
                    return;
                };
                let Some(completed_at_ms) = option_i64_to_u64(Some(completed_at_ms))
                else {
                    return;
                };
                let approval_policy = self
                    .turns
                    .get(&turn_id)
                    .and_then(|turn| turn.resolved_config.as_ref())
                    .map(|config| &config.approval_policy);
                let (review_summary, pending_review) = self.review_at_tool_terminal(&key, review_summary);
                let review_history_complete = !pending_review && self.turns.get(&turn_id)
                    .is_some_and(|turn| !turn.review_history_incomplete);
                let Some((connection_state, thread_state, thread_metadata)) = self
                    .thread_context_or_warn(AnalyticsDropSite::tool_item_parts(&thread_id, &turn_id, item_id))
                else {
                    return;
                };
                if let Some(event) = tool_item_event(ToolItemEventInput {
                    thread_id: &thread_id,
                    turn_id: &turn_id,
                    item: &item,
                    started_at_ms: pending_item.started_at_ms,
                    completed_at_ms,
                    terminal_status_override: None,
                    review_history_complete,
                    approval_policy,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary: review_summary.as_ref(),
                }) {
                    out.push(event);
                }
            }
            AnalyticsNotification::SubAgentActivityCompleted { turn_id } => {
                if let Some(turn) = self.turns.get_mut(&turn_id)
                    && !turn.emitted
                {
                    turn.tool_counts.subagent_tool_call += 1;
                    turn.tool_counts.total += 1;
                }
            }
            AnalyticsNotification::TurnStarted { thread_id, turn_id, started_at } => {
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                turn_state.start_baseline_seen = true;
                if let Some(started_at) = option_i64_to_u64(started_at) {
                    turn_state.started_at = Some(started_at);
                }
            }
            AnalyticsNotification::TurnDiffUpdated { thread_id, turn_id, counts } => {
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                turn_state.accepted_line_counts = Some(counts);
            }
            AnalyticsNotification::TurnCompleted {
                thread_id, turn_id, status, error, started_at, completed_at, duration_ms,
                timing, timing_completed_at_ms,
            } => {
                let abandoned_tool_status = match &status {
                    codex_app_server_protocol::TurnStatus::Interrupted => {
                        Some(ToolItemTerminalStatus::Interrupted)
                    }
                    codex_app_server_protocol::TurnStatus::Failed => {
                        Some(ToolItemTerminalStatus::Failed)
                    }
                    codex_app_server_protocol::TurnStatus::Completed
                    | codex_app_server_protocol::TurnStatus::InProgress => None,
                };
                let timing_completed_at_ms = option_i64_to_u64(timing_completed_at_ms);
                let completed_at = option_i64_to_u64(completed_at)
                    .or_else(|| timing_completed_at_ms.map(|ms| ms / 1000));
                // Prefer core's millisecond timing so items in the final
                // second keep a valid duration.
                let completed_at_ms = timing_completed_at_ms
                    .or_else(|| completed_at.and_then(|seconds| seconds.checked_mul(1000)));
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                if turn_state.timing.is_none() {
                    turn_state.timing = timing;
                }
                if turn_state.started_at.is_none() {
                    turn_state.started_at = option_i64_to_u64(started_at);
                }
                let finalize_after = turn_state.completed.as_ref().map_or_else(
                    || Instant::now() + TURN_ENRICHMENT_GRACE,
                    |terminal| terminal.finalize_after,
                );
                turn_state.completed = Some(CompletedTurnState {
                    finalize_after,
                    abandoned_tools: abandoned_tool_status.zip(completed_at_ms),
                    status: analytics_turn_status(status),
                    turn_error: error,
                    completed_at,
                    duration_ms: option_i64_to_u64(duration_ms),
                });
                self.pending_completions.insert(turn_id);
            }
            _ => {}
        }
    }

    fn emit_thread_initialized(
        &mut self,
        connection_id: u64,
        thread: codex_app_server_protocol::Thread,
        model: String,
        initialization_mode: ThreadInitializationMode,
        thread_originator: Option<String>,
        out: &mut DispatchEvents,
    ) {
        let session_source: SessionSource = thread.source.into();
        let session_id = thread.session_id;
        let thread_id = thread.id;
        let parent_thread_id = thread.parent_thread_id;
        let forked_from_thread_id = thread.forked_from_id;
        if !self.admit_thread_metadata(&thread_id) {
            return;
        }
        let Some(connection_state) = self.connections.get(&connection_id) else {
            return;
        };
        let thread_metadata = ThreadMetadataState::from_thread_metadata(
            session_id.clone(),
            &session_source,
            thread.thread_source,
            parent_thread_id,
            initialization_mode,
        );
        let thread_state = self.threads.entry(thread_id.clone()).or_default();
        thread_state.retire_when_unreferenced = false;
        if let Some(originator) = thread_originator {
            thread_state.originator = Some(originator);
        }
        self.retirement_dirty |= thread_state.connection_id.is_some() || thread_state.metadata.is_some();
        thread_state.connection_id = Some(connection_id);
        thread_state.metadata = Some(thread_metadata.clone());
        let app_server_client = thread_state.app_server_client(connection_state);
        out.push(TrackEventRequest::ThreadInitialized(
            ThreadInitializedEvent {
                event_type: "codex_thread_initialized",
                event_params: ThreadInitializedEventParams {
                    thread_id,
                    session_id,
                    app_server_client,
                    runtime: connection_state.runtime.clone(),
                    model,
                    ephemeral: thread.ephemeral,
                    thread_source: thread_metadata.thread_source,
                    initialization_mode,
                    subagent_source: thread_metadata.subagent_source.clone(),
                    parent_thread_id: thread_metadata.parent_thread_id,
                    forked_from_thread_id,
                    created_at: u64::try_from(thread.created_at).unwrap_or_default(),
                },
            },
        ));
    }

    fn ingest_compaction(&mut self, input: CodexCompactionEvent, out: &mut DispatchEvents) {
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::compaction(&input))
        else {
            return;
        };
        out.push(TrackEventRequest::Compaction(Box::new(
            CodexCompactionEventRequest {
                event_type: "codex_compaction_event",
                event_params: codex_compaction_event_params(
                    input,
                    thread_metadata.session_id.clone(),
                    thread_state.app_server_client(connection_state),
                    connection_state.runtime.clone(),
                    thread_metadata.thread_source.clone(),
                    thread_metadata.subagent_source.clone(),
                    thread_metadata.parent_thread_id.clone(),
                ),
            },
        )));
    }



    fn ingest_turn_steer_response(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        response: TurnSteerResponse,
        out: &mut DispatchEvents,
    ) {
        let Some(RequestState::TurnSteer(pending_request)) =
            self.remove_request(&(connection_id, request_id))
        else {
            return;
        };
        if let Some(turn_state) = self.turns.get_mut(&response.turn_id)
            && !turn_state.emitted
        {
            turn_state.steer_count += 1;
        }
        self.emit_turn_steer_event(
            connection_id,
            pending_request,
            Some(response.turn_id),
            TurnSteerResult::Accepted,
            /*rejection_reason*/ None,
            out,
        );
    }

    fn emit_turn_steer_event(
        &mut self,
        connection_id: u64,
        pending_request: PendingTurnSteerState,
        accepted_turn_id: Option<String>,
        result: TurnSteerResult,
        rejection_reason: Option<TurnSteerRejectionReason>,
        out: &mut DispatchEvents,
    ) {
        let Some(connection_state) = self.connections.get(&connection_id) else {
            return;
        };
        let drop_site = AnalyticsDropSite::turn_steer(&pending_request.thread_id);
        let Some(thread_state) = self.threads.get(drop_site.thread_id) else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return;
        };
        let Some(thread_metadata) = thread_state.metadata.as_ref() else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return;
        };
        out.push(TrackEventRequest::TurnSteer(CodexTurnSteerEventRequest {
            event_type: "codex_turn_steer_event",
            event_params: CodexTurnSteerEventParams {
                thread_id: pending_request.thread_id,
                session_id: thread_metadata.session_id.clone(),
                expected_turn_id: Some(pending_request.expected_turn_id),
                accepted_turn_id,
                app_server_client: thread_state.app_server_client(connection_state),
                runtime: connection_state.runtime.clone(),
                thread_source: thread_metadata.thread_source.clone(),
                subagent_source: thread_metadata.subagent_source.clone(),
                parent_thread_id: thread_metadata.parent_thread_id.clone(),
                num_input_images: pending_request.num_input_images,
                result,
                rejection_reason,
                created_at: pending_request.created_at,
            },
        }));
    }

    fn emit_review_event(
        &mut self,
        pending_review: PendingReviewState,
        reviewer: Reviewer,
        status: ReviewStatus,
        resolution: ReviewResolution,
        completed_at_ms: u64,
        out: &mut DispatchEvents,
    ) {
        if let Some(item_key) = item_review_summary_key(&pending_review) {
            self.record_item_review_summary(
                item_key,
                reviewer,
                status,
                resolution,
                &pending_review,
            );
        }
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::review(&pending_review))
        else {
            return;
        };
        out.push(TrackEventRequest::ReviewEvent(CodexReviewEventRequest {
            event_type: "codex_review_event",
            event_params: CodexReviewEventParams {
                thread_id: pending_review.thread_id,
                turn_id: pending_review.turn_id,
                item_id: pending_review.item_id,
                review_id: pending_review.review_id,
                app_server_client: thread_state.app_server_client(connection_state),
                runtime: connection_state.runtime.clone(),
                thread_source: thread_metadata.thread_source.clone(),
                subagent_source: thread_metadata.subagent_source.clone(),
                parent_thread_id: thread_metadata.parent_thread_id.clone(),
                subject_kind: pending_review.subject_kind,
                subject_name: pending_review.subject_name,
                reviewer,
                trigger: pending_review.trigger,
                status,
                resolution,
                started_at_ms: pending_review.started_at_ms,
                completed_at_ms,
                duration_ms: observed_duration_ms(pending_review.started_at_ms, completed_at_ms),
            },
        }));
    }

    fn record_item_review_summary(
        &mut self,
        item_key: ToolItemKey,
        reviewer: Reviewer,
        status: ReviewStatus,
        resolution: ReviewResolution,
        pending_review: &PendingReviewState,
    ) {
        if self
            .turns
            .get(&item_key.turn_id)
            .is_some_and(|turn| turn.emitted)
        {
            return;
        }
        if self.item_review_summaries.get_mut(&item_key).is_none()
            && !self.item_review_summaries.try_insert(item_key.clone(), ItemReviewSummary::default())
        {
            if let Some(turn) = self.turns.get_mut(&item_key.turn_id) {
                turn.review_history_incomplete = true;
            }
            return;
        }
        let Some(summary) = self.item_review_summaries.get_mut(&item_key) else {
            return;
        };
        summary.review_count += 1;
        match reviewer {
            Reviewer::User => summary.user_review_count += 1,
        }
        summary.final_approval_outcome = Some(final_approval_outcome(reviewer, status, resolution));
        summary.final_failure_kind =
            review_failure_kind(status, resolution, pending_review.trigger);
        summary.requested_additional_permissions |= pending_review.requested_additional_permissions;
        summary.requested_network_access |= pending_review.requested_network_access;
    }

    fn emit_abandoned_tool_items(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        completed_at_ms: u64,
        terminal_status: ToolItemTerminalStatus,
        out: &mut DispatchEvents,
    ) {
        for (key, pending_item) in self.tool_items_in_progress.take_turn(turn_id) {
            if key.thread_id != thread_id {
                if let Some(turn) = self.turns.get_mut(turn_id) {
                    turn.tool_counts_incomplete = true;
                }
                continue;
            }
            let review_summary = self.item_review_summaries.remove(&key);
            let (review_summary, pending_review) = self.review_at_tool_terminal(&key, review_summary);
            let (approval_policy, review_history_complete) = {
                let Some(turn_state) = self.turns.get_mut(turn_id) else {
                    continue;
                };
                turn_state.tool_counts.record(&pending_item.item);
                let policy = turn_state
                    .resolved_config
                    .as_ref()
                    .map(|config| config.approval_policy);
                (policy, !pending_review && !turn_state.review_history_incomplete)
            };
            let Some((connection_state, thread_state, thread_metadata)) = self
                .thread_context_or_warn(AnalyticsDropSite::tool_item_parts(
                    thread_id,
                    turn_id,
                    &key.item_id,
                ))
            else {
                continue;
            };
            if let Some(event) = tool_item_event(ToolItemEventInput {
                thread_id,
                turn_id,
                item: &pending_item.item,
                started_at_ms: pending_item.started_at_ms,
                completed_at_ms,
                terminal_status_override: Some(terminal_status),
                review_history_complete,
                approval_policy: approval_policy.as_ref(),
                connection_state,
                thread_state,
                thread_metadata,
                review_summary: review_summary.as_ref(),
            }) {
                out.push(event);
            }
        }
    }

    pub(crate) async fn flush_completed_turns(
        &mut self,
        out: &mut DispatchEvents,
        caught_up: bool,
        expired_prefix_drained: bool,
        closing: bool,
    ) -> Option<Instant> {
        let now = Instant::now();
        let mut next_deadline = None;
        let pending = self.pending_completions.iter().cloned().collect::<Vec<_>>();
        for turn_id in pending {
            let Some(terminal) = self.turns.get(&turn_id).and_then(|turn| turn.completed.as_ref()) else {
                continue;
            };
            let deadline = terminal.finalize_after;
            if closing || (deadline <= now && (caught_up || expired_prefix_drained)) {
                self.emit_turn_event(&turn_id, out, true).await;
            } else if !caught_up || !self.emit_turn_event(&turn_id, out, false).await {
                next_deadline = Some(next_deadline.map_or(deadline, |prior: Instant| prior.min(deadline)));
            }
        }
        self.retire_closed_metadata();
        next_deadline
    }

    async fn emit_turn_event(
        &mut self,
        turn_id: &str,
        out: &mut DispatchEvents,
        allow_incomplete: bool,
    ) -> bool {
        let Some(turn_state) = self.turns.get(turn_id) else {
            return false;
        };
        let Some(terminal) = turn_state.completed.as_ref() else {
            return false;
        };
        let steer_pending = self.pending_steers_by_turn.contains_key(turn_id);
        if !allow_incomplete
            && (steer_pending
                || turn_state.num_input_images.is_none()
                || turn_state.resolved_config.is_none()
                || turn_state.profile.is_none()
                || turn_state.token_usage.is_none())
        {
            return false;
        }
        let Some(thread_id) = turn_state.thread_id.clone() else {
            return false;
        };
        let abandoned_tools = terminal.abandoned_tools;
        let drop_site = AnalyticsDropSite::turn(&thread_id, turn_id);
        let connection_id = turn_state.connection_id.or_else(|| self.thread_connection_id(&thread_id));
        let Some(connection_id) = connection_id else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadConnection);
            return false;
        };
        let Some(connection_state) = self.connections.get(&connection_id) else {
            warn_missing_analytics_context(
                &drop_site,
                MissingAnalyticsContext::Connection { connection_id },
            );
            return false;
        };
        let Some(thread_state) = self.threads.get(drop_site.thread_id) else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return false;
        };
        let Some(thread_metadata) = thread_state.metadata.as_ref() else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return false;
        };
        let app_server_client = thread_state.app_server_client(connection_state);
        let runtime = connection_state.runtime.clone();
        let thread_metadata = thread_metadata.clone();
        // A real completion reduced before publication consumes its start,
        // so it cannot also be counted as a synthetic abandonment.
        let remaining_tools = if let Some((status, completed_at_ms)) = abandoned_tools {
            self.emit_abandoned_tool_items(&thread_id, turn_id, completed_at_ms, status, out);
            false
        } else {
            !self.tool_items_in_progress.take_turn(turn_id).is_empty()
        };
        let Some(turn_state) = self.turns.get_mut(turn_id) else {
            return false;
        };
        turn_state.tool_counts_incomplete |= remaining_tools;
        turn_state.steer_history_incomplete |= steer_pending;
        let turn_event = TrackEventRequest::TurnEvent(Box::new(CodexTurnEventRequest {
            event_type: "codex_turn_event",
            event_params: codex_turn_event_params(
                app_server_client,
                runtime,
                turn_id.to_string(),
                turn_state,
                &thread_metadata,
            ),
        }));
        let accepted_line_event = accepted_line_event_input(turn_id, turn_state);

        out.push(turn_event);
        if let Some((input, cwd)) = accepted_line_event {
            out.push_with_repo(accepted_line_fingerprint_event_request(input), Some(cwd));
        }
        self.item_review_summaries.take_turn(turn_id);
        self.pending_completions.remove(turn_id);
        self.retirement_dirty = true;
        self.turns.insert(
            turn_id.to_string(),
            TurnState {
                emitted: true,
                ..TurnState::default()
            },
        );
        true
    }

    fn thread_connection_id<'a>(&'a self, mut thread_id: &'a str) -> Option<u64> {
        // Even malformed ancestry cannot loop. Existing direct bindings win.
        for _ in 0..self.threads.len() {
            let thread = self.threads.get(thread_id)?;
            if thread.connection_id.is_some() {
                return thread.connection_id;
            }
            thread_id = thread.metadata.as_ref()?.parent_thread_id.as_deref()?;
        }
        None
    }

    fn thread_connection_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
    ) -> Option<&ConnectionState> {
        let Some(connection_id) = self.thread_connection_id(drop_site.thread_id) else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadConnection);
            return None;
        };
        let Some(connection_state) = self.connections.get(&connection_id) else {
            warn_missing_analytics_context(
                &drop_site,
                MissingAnalyticsContext::Connection { connection_id },
            );
            return None;
        };
        Some(connection_state)
    }

    fn thread_context_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
    ) -> Option<(
        &ConnectionState,
        &ThreadAnalyticsState,
        &ThreadMetadataState,
    )> {
        let connection_state = self.thread_connection_or_warn(drop_site)?;
        let thread_state = self.threads.get(drop_site.thread_id)?;
        let Some(thread_metadata) = thread_state.metadata.as_ref() else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return None;
        };
        Some((connection_state, thread_state, thread_metadata))
    }
}

pub(crate) fn analytics_review_request(request: &ServerRequest) -> Option<(RequestId, PendingReviewState)> {
    match request {
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            let is_network_access_review = params.network_approval_context.is_some();
            let requested_network_access = is_network_access_review
                || params
                    .proposed_network_policy_amendments
                    .as_ref()
                    .is_some_and(|amendments| !amendments.is_empty())
                || params
                    .additional_permissions
                    .as_ref()
                    .and_then(|permissions| permissions.network.as_ref())
                    .and_then(|network| network.enabled)
                    .unwrap_or(false);
            let requested_additional_permissions = params.additional_permissions.is_some();
            let trigger = if params.approval_id.is_some() {
                ReviewTrigger::ExecveIntercept
            } else if requested_network_access {
                ReviewTrigger::NetworkPolicyDenial
            } else if requested_additional_permissions {
                ReviewTrigger::SandboxDenial
            } else {
                ReviewTrigger::Initial
            };
            let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                return None;
            };
            let review = PendingReviewState {
                    thread_id: params.thread_id.clone(),
                    turn_id: params.turn_id.clone(),
                    item_id: Some(params.item_id.clone()),
                    review_id: user_review_id(request_id),
                    subject_kind: if is_network_access_review {
                        ReviewSubjectKind::NetworkAccess
                    } else {
                        ReviewSubjectKind::CommandExecution
                    },
                    subject_name: if is_network_access_review {
                        "network_access".to_string()
                    } else {
                        "command_execution".to_string()
                    },
                    trigger,
                    started_at_ms,
                    requested_additional_permissions,
                    requested_network_access,
            };
            Some((request_id.clone(), review))
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => {
            let requested_additional_permissions = params.grant_root.is_some();
            let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                return None;
            };
            let review = PendingReviewState {
                    thread_id: params.thread_id.clone(),
                    turn_id: params.turn_id.clone(),
                    item_id: Some(params.item_id.clone()),
                    review_id: user_review_id(request_id),
                    subject_kind: ReviewSubjectKind::FileChange,
                    subject_name: "apply_patch".to_string(),
                    trigger: if requested_additional_permissions {
                        ReviewTrigger::SandboxDenial
                    } else {
                        ReviewTrigger::Initial
                    },
                    started_at_ms,
                    requested_additional_permissions,
                    requested_network_access: false,
            };
            Some((request_id.clone(), review))
        }
        ServerRequest::PermissionsRequestApproval { request_id, params } => {
            let requested_network_access = params
                .permissions
                .network
                .as_ref()
                .and_then(|network| network.enabled)
                .unwrap_or(false);
            let requested_additional_permissions =
                requested_network_access || params.permissions.file_system.is_some();
            let trigger = if requested_network_access {
                ReviewTrigger::NetworkPolicyDenial
            } else if requested_additional_permissions {
                ReviewTrigger::SandboxDenial
            } else {
                ReviewTrigger::Initial
            };
            let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                return None;
            };
            let review = PendingReviewState {
                    thread_id: params.thread_id.clone(),
                    turn_id: params.turn_id.clone(),
                    item_id: Some(params.item_id.clone()),
                    review_id: user_review_id(request_id),
                    subject_kind: ReviewSubjectKind::Permissions,
                    subject_name: "permissions".to_string(),
                    trigger,
                    started_at_ms,
                    requested_additional_permissions,
                    requested_network_access,
            };
            Some((request_id.clone(), review))
        }
        _ => None
    }
}

fn warn_missing_analytics_context(
    drop_site: &AnalyticsDropSite<'_>,
    missing: MissingAnalyticsContext,
) {
    let (missing_context, connection_id) = match missing {
        MissingAnalyticsContext::ThreadConnection => ("thread_connection", None),
        MissingAnalyticsContext::Connection { connection_id } => {
            ("connection", Some(connection_id))
        }
        MissingAnalyticsContext::ThreadMetadata => ("thread_metadata", None),
    };
    tracing::warn!(
        thread_id = %drop_site.thread_id,
        turn_id = ?drop_site.turn_id,
        review_id = ?drop_site.review_id,
        item_id = ?drop_site.item_id,
        missing_context,
        connection_id,
        "dropping {} analytics event: missing analytics context",
        drop_site.event_name
    );
}

pub(crate) fn tracked_tool_item_id(item: &ThreadItem) -> Option<&str> {
    match item {
        ThreadItem::CommandExecution { id, .. }
        | ThreadItem::FileChange { id, .. }
        | ThreadItem::McpToolCall { id, .. }
        | ThreadItem::DynamicToolCall { id, .. }
        | ThreadItem::CollabAgentToolCall { id, .. } => Some(id),
        ThreadItem::WebSearch(item) => Some(&item.id),
        ThreadItem::ImageGeneration(item) => Some(&item.id),
        ThreadItem::UserMessage { .. }
        | ThreadItem::HookPrompt { .. }
        | ThreadItem::AgentMessage { .. }
        | ThreadItem::Plan { .. }
        | ThreadItem::Reasoning { .. }
        | ThreadItem::SubAgentActivity { .. }
        | ThreadItem::ImageView { .. }
        | ThreadItem::Sleep { .. }
        | ThreadItem::EnteredReviewMode { .. }
        | ThreadItem::ExitedReviewMode { .. }
        | ThreadItem::ContextCompaction { .. } => None,
    }
}

pub(crate) struct AnalyticsToolItem {
    id: String,
    outcome: Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)>,
    execution_duration_ms: Option<u64>,
    kind: ToolAnalyticsKind,
}

enum ToolAnalyticsKind {
    Command { source: CommandExecutionSource, exit_code: Option<i32>, actions: CommandActionCounts },
    FileChange { total: u64, counts: FileChangeCounts },
    Mcp { server: String, tool: String, error_present: bool, plugin_id: Option<String> },
    Dynamic { tool: String, success: Option<bool>, counts: Option<DynamicContentCounts> },
    Collab {
        tool: CollabAgentTool,
        sender_thread_id: String,
        receiver_thread_ids: Vec<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        agent_state_count: u64,
        completed_agent_count: u64,
        failed_agent_count: u64,
    },
    WebSearch { action: Option<WebSearchActionKind>, query_present: bool, query_count: Option<u64> },
    ImageGeneration { revised_prompt_present: bool, saved_path_present: bool },
}

pub(crate) fn analytics_tool_item(item: &ThreadItem) -> Option<AnalyticsToolItem> {
    let id = tracked_tool_item_id(item)?.to_string();
    let (outcome, duration_ms, kind) = match item {
        ThreadItem::CommandExecution { source, status, command_actions, exit_code, duration_ms, .. } => (
            command_execution_outcome(status), *duration_ms,
            ToolAnalyticsKind::Command { source: *source, exit_code: *exit_code, actions: command_action_counts(command_actions) },
        ),
        ThreadItem::FileChange { changes, status, .. } => (
            patch_apply_outcome(status), None,
            ToolAnalyticsKind::FileChange { total: usize_to_u64(changes.len()), counts: file_change_counts(changes) },
        ),
        ThreadItem::McpToolCall { server, tool, status, plugin_id, error, duration_ms, .. } => (
            mcp_tool_call_outcome(status), *duration_ms,
            ToolAnalyticsKind::Mcp { server: server.clone(), tool: tool.clone(), error_present: error.is_some(), plugin_id: plugin_id.clone() },
        ),
        ThreadItem::DynamicToolCall { tool, status, content_items, success, duration_ms, .. } => (
            dynamic_tool_call_outcome(status), *duration_ms,
            ToolAnalyticsKind::Dynamic { tool: tool.clone(), success: *success, counts: content_items.as_deref().map(dynamic_content_counts) },
        ),
        ThreadItem::CollabAgentToolCall { tool, status, sender_thread_id, receiver_thread_ids, model, reasoning_effort, agents_states, .. } => {
            let mut completed_agent_count = 0;
            let mut failed_agent_count = 0;
            for state in agents_states.values() {
                match state.status {
                    CollabAgentStatus::Completed => completed_agent_count += 1,
                    CollabAgentStatus::Errored | CollabAgentStatus::Shutdown | CollabAgentStatus::NotFound => failed_agent_count += 1,
                    _ => {}
                }
            }
            (collab_tool_call_outcome(status), None, ToolAnalyticsKind::Collab {
                tool: tool.clone(),
                sender_thread_id: sender_thread_id.clone(),
                receiver_thread_ids: receiver_thread_ids.clone(),
                model: model.clone(),
                reasoning_effort: reasoning_effort.as_ref().and_then(serialize_enum_as_string),
                agent_state_count: usize_to_u64(agents_states.len()),
                completed_agent_count,
                failed_agent_count,
            })
        }
        ThreadItem::WebSearch(item) => (
            Some(match item.status.as_deref() {
                Some("failed") => (ToolItemTerminalStatus::Failed, Some(ToolItemFailureKind::ToolError)),
                Some("cancelled") => (ToolItemTerminalStatus::Interrupted, None),
                _ => (ToolItemTerminalStatus::Completed, None),
            }), None,
            ToolAnalyticsKind::WebSearch {
                action: item.action.as_ref().map(web_search_action_kind),
                query_present: !item.query.trim().is_empty(),
                query_count: web_search_query_count(&item.query, item.action.as_ref()),
            },
        ),
        ThreadItem::ImageGeneration(item) => (
            Some(image_generation_outcome(item.status.as_str())), None,
            ToolAnalyticsKind::ImageGeneration {
                revised_prompt_present: item.revised_prompt.is_some(),
                saved_path_present: item.saved_path.is_some(),
            },
        ),
        _ => return None,
    };
    Some(AnalyticsToolItem { id, outcome, execution_duration_ms: option_i64_to_u64(duration_ms), kind })
}

fn item_review_summary_key(pending_review: &PendingReviewState) -> Option<ToolItemKey> {
    match pending_review.subject_kind {
        ReviewSubjectKind::CommandExecution
        | ReviewSubjectKind::FileChange
        | ReviewSubjectKind::NetworkAccess => Some(ToolItemKey {
            thread_id: pending_review.thread_id.clone(),
            turn_id: pending_review.turn_id.clone(),
            item_id: pending_review.item_id.clone()?,
        }),
        ReviewSubjectKind::Permissions => None,
    }
}

struct ToolItemEventInput<'a> {
    thread_id: &'a str,
    turn_id: &'a str,
    item: &'a AnalyticsToolItem,
    started_at_ms: u64,
    completed_at_ms: u64,
    terminal_status_override: Option<ToolItemTerminalStatus>,
    review_history_complete: bool,
    approval_policy: Option<&'a AskForApproval>,
    connection_state: &'a ConnectionState,
    thread_state: &'a ThreadAnalyticsState,
    thread_metadata: &'a ThreadMetadataState,
    review_summary: Option<&'a ItemReviewSummary>,
}

fn tool_item_event(input: ToolItemEventInput<'_>) -> Option<TrackEventRequest> {
    let ToolItemEventInput {
        thread_id,
        turn_id,
        item,
        started_at_ms,
        completed_at_ms,
        terminal_status_override,
        review_history_complete,
        approval_policy,
        connection_state,
        thread_state,
        thread_metadata,
        review_summary,
    } = input;
    let context = ToolItemContext {
        started_at_ms,
        completed_at_ms,
        connection_state,
        thread_state,
        thread_metadata,
        review_summary,
        review_history_complete,
        approval_policy,
    };
    let (terminal_status, failure_kind) = override_tool_item_outcome(item.outcome, terminal_status_override)?;
    let id = &item.id;
    match &item.kind {
        ToolAnalyticsKind::Command { source, exit_code, actions: action_counts } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                command_execution_tool_name(*source).to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::CommandExecution(
                CodexCommandExecutionEventRequest {
                    event_type: "codex_command_execution_event",
                    event_params: CodexCommandExecutionEventParams {
                        base,
                        command_execution_source: *source,
                        exit_code: *exit_code,
                        command_total_action_count: action_counts.total,
                        command_read_action_count: action_counts.read,
                        command_list_files_action_count: action_counts.list_files,
                        command_search_action_count: action_counts.search,
                        command_unknown_action_count: action_counts.unknown,
                    },
                },
            ))
        }
        ToolAnalyticsKind::FileChange { total, counts } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                "apply_patch".to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::FileChange(CodexFileChangeEventRequest {
                event_type: "codex_file_change_event",
                event_params: CodexFileChangeEventParams {
                    base,
                    file_change_count: *total,
                    file_add_count: counts.add,
                    file_update_count: counts.update,
                    file_delete_count: counts.delete,
                    file_move_count: counts.move_,
                },
            }))
        }
        ToolAnalyticsKind::Mcp { server, tool, error_present, plugin_id } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                tool.clone(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::McpToolCall(
                CodexMcpToolCallEventRequest {
                    event_type: "codex_mcp_tool_call_event",
                    event_params: CodexMcpToolCallEventParams {
                        base,
                        mcp_server_name: server.clone(),
                        mcp_tool_name: tool.clone(),
                        mcp_error_present: *error_present,
                        plugin_id: plugin_id.clone(),
                    },
                },
            ))
        }
        ToolAnalyticsKind::Dynamic { tool, success, counts } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                tool.clone(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::DynamicToolCall(
                CodexDynamicToolCallEventRequest {
                    event_type: "codex_dynamic_tool_call_event",
                    event_params: CodexDynamicToolCallEventParams {
                        base,
                        dynamic_tool_name: tool.clone(),
                        success: *success,
                        output_content_item_count: counts.map(|counts| counts.total),
                        output_text_item_count: counts.map(|counts| counts.text),
                        output_image_item_count: counts.map(|counts| counts.image),
                    },
                },
            ))
        }
        ToolAnalyticsKind::Collab { tool, sender_thread_id, receiver_thread_ids, model, reasoning_effort, agent_state_count, completed_agent_count, failed_agent_count } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                collab_agent_tool_name(tool).to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::CollabAgentToolCall(
                CodexCollabAgentToolCallEventRequest {
                    event_type: "codex_collab_agent_tool_call_event",
                    event_params: CodexCollabAgentToolCallEventParams {
                        base,
                        sender_thread_id: sender_thread_id.clone(),
                        receiver_thread_count: usize_to_u64(receiver_thread_ids.len()),
                        receiver_thread_ids: Some(receiver_thread_ids.clone()),
                        requested_model: model.clone(),
                        requested_reasoning_effort: reasoning_effort.clone(),
                        agent_state_count: Some(*agent_state_count),
                        completed_agent_count: Some(*completed_agent_count),
                        failed_agent_count: Some(*failed_agent_count),
                    },
                },
            ))
        }
        ToolAnalyticsKind::WebSearch { action, query_present, query_count } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                "web_search".to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::WebSearch(CodexWebSearchEventRequest {
                event_type: "codex_web_search_event",
                event_params: CodexWebSearchEventParams {
                    base,
                    web_search_action: action.clone(),
                    query_present: *query_present,
                    query_count: *query_count,
                },
            }))
        }
        ToolAnalyticsKind::ImageGeneration { revised_prompt_present, saved_path_present } => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                "image_generation".to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: item.execution_duration_ms,
                },
                context,
            );
            Some(TrackEventRequest::ImageGeneration(
                CodexImageGenerationEventRequest {
                    event_type: "codex_image_generation_event",
                    event_params: CodexImageGenerationEventParams {
                        base,
                        revised_prompt_present: *revised_prompt_present,
                        saved_path_present: *saved_path_present,
                    },
                },
            ))
        }
    }
}

struct ToolItemOutcome {
    terminal_status: ToolItemTerminalStatus,
    failure_kind: Option<ToolItemFailureKind>,
    execution_duration_ms: Option<u64>,
}

#[derive(Default)]
struct CommandActionCounts {
    total: u64,
    read: u64,
    list_files: u64,
    search: u64,
    unknown: u64,
}

fn command_action_counts(command_actions: &[CommandAction]) -> CommandActionCounts {
    let mut counts = CommandActionCounts {
        total: usize_to_u64(command_actions.len()),
        ..Default::default()
    };
    for action in command_actions {
        match action {
            CommandAction::Read { .. } => counts.read += 1,
            CommandAction::ListFiles { .. } => counts.list_files += 1,
            CommandAction::Search { .. } => counts.search += 1,
            CommandAction::Unknown { .. } => counts.unknown += 1,
        }
    }
    counts
}

#[derive(Clone, Copy)]
struct ToolItemContext<'a> {
    started_at_ms: u64,
    completed_at_ms: u64,
    connection_state: &'a ConnectionState,
    thread_state: &'a ThreadAnalyticsState,
    thread_metadata: &'a ThreadMetadataState,
    review_summary: Option<&'a ItemReviewSummary>,
    review_history_complete: bool,
    approval_policy: Option<&'a AskForApproval>,
}

fn tool_item_base(
    thread_id: &str,
    turn_id: &str,
    item_id: String,
    tool_name: String,
    outcome: ToolItemOutcome,
    context: ToolItemContext<'_>,
) -> CodexToolItemEventBase {
    let thread_metadata = context.thread_metadata;
    let review_summary = context.review_summary.cloned().unwrap_or_default();
    let terminal_status = outcome.terminal_status;
    let final_approval_outcome = if !context.review_history_complete {
        FinalApprovalOutcome::Unknown
    } else { review_summary.final_approval_outcome.unwrap_or_else(|| {
        final_approval_outcome_without_review(context.approval_policy, terminal_status)
    }) };
    let failure_kind = if matches!(terminal_status, ToolItemTerminalStatus::Completed) {
        None
    } else if !context.review_history_complete {
        outcome.failure_kind
    } else {
        review_summary
            .final_failure_kind
            .or_else(|| {
                (review_summary.review_count == 0)
                    .then(|| failure_kind_without_review(context.approval_policy, terminal_status))
                    .flatten()
            })
            .or(outcome.failure_kind)
    };
    CodexToolItemEventBase {
        thread_id: thread_id.to_string(),
        turn_id: turn_id.to_string(),
        item_id,
        app_server_client: context
            .thread_state
            .app_server_client(context.connection_state),
        runtime: context.connection_state.runtime.clone(),
        thread_source: thread_metadata.thread_source.clone(),
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        tool_name,
        started_at_ms: context.started_at_ms,
        completed_at_ms: context.completed_at_ms,
        // duration_ms reflects item lifecycle observed by app-server. For web
        // search and image generation in particular, that can be narrower than
        // full upstream execution time.
        duration_ms: observed_duration_ms(context.started_at_ms, context.completed_at_ms),
        execution_duration_ms: outcome.execution_duration_ms,
        review_history_complete: context.review_history_complete,
        review_count: review_summary.review_count,
        user_review_count: review_summary.user_review_count,
        final_approval_outcome,
        terminal_status,
        failure_kind,
        requested_additional_permissions: review_summary.requested_additional_permissions,
        requested_network_access: review_summary.requested_network_access,
    }
}

fn observed_duration_ms(started_at_ms: u64, completed_at_ms: u64) -> Option<u64> {
    completed_at_ms.checked_sub(started_at_ms)
}

fn user_review_id(request_id: &RequestId) -> String {
    format!("user:{request_id}")
}

fn command_execution_review_result(
    decision: CommandExecutionApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        CommandExecutionApprovalDecision::Accept => {
            (ReviewStatus::Approved, ReviewResolution::None)
        }
        CommandExecutionApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment { .. } => (
            ReviewStatus::Approved,
            ReviewResolution::ExecPolicyAmendment,
        ),
        CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment {
            network_policy_amendment,
        } => match network_policy_amendment.action {
            NetworkPolicyRuleAction::Allow => (
                ReviewStatus::Approved,
                ReviewResolution::NetworkPolicyAmendment,
            ),
            NetworkPolicyRuleAction::Deny => (
                ReviewStatus::Denied,
                ReviewResolution::NetworkPolicyAmendment,
            ),
        },
        CommandExecutionApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        CommandExecutionApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

fn file_change_review_result(
    decision: FileChangeApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        FileChangeApprovalDecision::Accept => (ReviewStatus::Approved, ReviewResolution::None),
        FileChangeApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        FileChangeApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        FileChangeApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

fn effective_permissions_review_result(
    response: &CoreRequestPermissionsResponse,
) -> (ReviewStatus, ReviewResolution) {
    if response.permissions.is_empty() {
        return (ReviewStatus::Denied, ReviewResolution::None);
    }

    match response.scope {
        CorePermissionGrantScope::Turn => (ReviewStatus::Approved, ReviewResolution::None),
        CorePermissionGrantScope::Session => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
    }
}

fn final_approval_outcome(
    reviewer: Reviewer,
    status: ReviewStatus,
    resolution: ReviewResolution,
) -> FinalApprovalOutcome {
    match (reviewer, status, resolution) {
        (Reviewer::User, ReviewStatus::Approved, ReviewResolution::SessionApproval) => {
            FinalApprovalOutcome::UserApprovedForSession
        }
        (Reviewer::User, ReviewStatus::Approved, _) => FinalApprovalOutcome::UserApproved,
        (Reviewer::User, ReviewStatus::Denied, ReviewResolution::NetworkPolicyAmendment) => {
            FinalApprovalOutcome::PolicyForbidden
        }
        (Reviewer::User, ReviewStatus::Denied, _) => FinalApprovalOutcome::UserDenied,
        (Reviewer::User, _, _) => FinalApprovalOutcome::UserAborted,
    }
}

fn review_failure_kind(
    status: ReviewStatus,
    resolution: ReviewResolution,
    trigger: ReviewTrigger,
) -> Option<ToolItemFailureKind> {
    match (status, resolution, trigger) {
        (ReviewStatus::Approved, _, _) => None,
        (ReviewStatus::Aborted, _, _) => Some(ToolItemFailureKind::ApprovalAborted),
        (ReviewStatus::Denied, ReviewResolution::NetworkPolicyAmendment, _) => {
            Some(ToolItemFailureKind::PolicyForbidden)
        }
        (ReviewStatus::Denied, _, ReviewTrigger::SandboxDenial) => {
            Some(ToolItemFailureKind::SandboxDenied)
        }
        (ReviewStatus::Denied, _, _) => Some(ToolItemFailureKind::ApprovalDenied),
    }
}

fn final_approval_outcome_without_review(
    approval_policy: Option<&AskForApproval>,
    terminal_status: ToolItemTerminalStatus,
) -> FinalApprovalOutcome {
    match (approval_policy, terminal_status) {
        (Some(AskForApproval::Never), ToolItemTerminalStatus::Rejected) => {
            FinalApprovalOutcome::PolicyForbidden
        }
        (Some(AskForApproval::Never), _) => FinalApprovalOutcome::ConfigAllowed,
        (Some(_), _) => FinalApprovalOutcome::NotNeeded,
        (None, _) => FinalApprovalOutcome::Unknown,
    }
}

fn failure_kind_without_review(
    approval_policy: Option<&AskForApproval>,
    terminal_status: ToolItemTerminalStatus,
) -> Option<ToolItemFailureKind> {
    match (approval_policy, terminal_status) {
        (Some(AskForApproval::Never), ToolItemTerminalStatus::Rejected) => {
            Some(ToolItemFailureKind::PolicyForbidden)
        }
        _ => None,
    }
}

fn override_tool_item_outcome(
    outcome: Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)>,
    terminal_status_override: Option<ToolItemTerminalStatus>,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    terminal_status_override
        .map(|terminal_status| (terminal_status, None))
        .or(outcome)
}

fn command_execution_tool_name(source: CommandExecutionSource) -> &'static str {
    match source {
        CommandExecutionSource::UnifiedExecStartup
        | CommandExecutionSource::UnifiedExecInteraction => "unified_exec",
        CommandExecutionSource::UserShell => "user_shell",
        CommandExecutionSource::Agent => "shell",
    }
}

fn command_execution_outcome(
    status: &CommandExecutionStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        CommandExecutionStatus::InProgress => None,
        CommandExecutionStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        CommandExecutionStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
        CommandExecutionStatus::Declined => Some((
            ToolItemTerminalStatus::Rejected,
            Some(ToolItemFailureKind::ApprovalDenied),
        )),
    }
}

fn patch_apply_outcome(
    status: &PatchApplyStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        PatchApplyStatus::InProgress => None,
        PatchApplyStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        PatchApplyStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
        PatchApplyStatus::Declined => Some((
            ToolItemTerminalStatus::Rejected,
            Some(ToolItemFailureKind::ApprovalDenied),
        )),
    }
}

fn mcp_tool_call_outcome(
    status: &McpToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        McpToolCallStatus::InProgress => None,
        McpToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        McpToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn dynamic_tool_call_outcome(
    status: &DynamicToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        DynamicToolCallStatus::InProgress => None,
        DynamicToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        DynamicToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn collab_tool_call_outcome(
    status: &CollabAgentToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        CollabAgentToolCallStatus::InProgress => None,
        CollabAgentToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        CollabAgentToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn image_generation_outcome(status: &str) -> (ToolItemTerminalStatus, Option<ToolItemFailureKind>) {
    match status {
        "failed" | "error" => (
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        ),
        _ => (ToolItemTerminalStatus::Completed, None),
    }
}

fn collab_agent_tool_name(tool: &CollabAgentTool) -> &'static str {
    match tool {
        CollabAgentTool::SpawnAgent => "spawn_agent",
        CollabAgentTool::SendInput => "send_input",
        CollabAgentTool::ResumeAgent => "resume_agent",
        CollabAgentTool::Wait => "wait_agent",
        CollabAgentTool::CloseAgent => "close_agent",
    }
}

#[derive(Default)]
struct FileChangeCounts {
    add: u64,
    update: u64,
    delete: u64,
    move_: u64,
}

fn file_change_counts(changes: &[codex_app_server_protocol::FileUpdateChange]) -> FileChangeCounts {
    let mut counts = FileChangeCounts::default();
    for change in changes {
        match &change.kind {
            PatchChangeKind::Add => counts.add += 1,
            PatchChangeKind::Delete => counts.delete += 1,
            PatchChangeKind::Update {
                move_path: Some(_), ..
            }
            | PatchChangeKind::Update {
                move_path_uri: Some(_), ..
            } => counts.move_ += 1,
            PatchChangeKind::Update { .. } => counts.update += 1,
        }
    }
    counts
}

#[derive(Clone, Copy)]
struct DynamicContentCounts {
    total: u64,
    text: u64,
    image: u64,
}

fn dynamic_content_counts(items: &[DynamicToolCallOutputContentItem]) -> DynamicContentCounts {
    let mut text = 0;
    let mut image = 0;
    for item in items {
        match item {
            DynamicToolCallOutputContentItem::InputText { .. } => text += 1,
            DynamicToolCallOutputContentItem::InputImage { .. } => image += 1,
        }
    }
    DynamicContentCounts {
        total: usize_to_u64(items.len()),
        text,
        image,
    }
}

fn web_search_action_kind(action: &WebSearchAction) -> WebSearchActionKind {
    match action {
        WebSearchAction::Search { .. } => WebSearchActionKind::Search,
        WebSearchAction::OpenPage { .. } => WebSearchActionKind::OpenPage,
        WebSearchAction::FindInPage { .. } => WebSearchActionKind::FindInPage,
        WebSearchAction::Other => WebSearchActionKind::Other,
    }
}

fn web_search_query_count(query: &str, action: Option<&WebSearchAction>) -> Option<u64> {
    match action {
        Some(WebSearchAction::Search { query, queries }) => queries
            .as_ref()
            .map(|queries| usize_to_u64(queries.len()))
            .or_else(|| query.as_ref().map(|_| 1)),
        Some(WebSearchAction::OpenPage { .. })
        | Some(WebSearchAction::FindInPage { .. })
        | Some(WebSearchAction::Other) => None,
        None => (!query.trim().is_empty()).then_some(1),
    }
}

fn accepted_line_event_input(
    turn_id: &str,
    turn_state: &TurnState,
) -> Option<(AcceptedLineFingerprintEventInput, PathBuf)> {
    let summary = turn_state.accepted_line_counts?;
    if summary.accepted_added_lines == 0 && summary.accepted_deleted_lines == 0 {
        return None;
    }

    let thread_id = turn_state.thread_id.clone()?;
    let resolved_config = turn_state.resolved_config.as_ref()?;

    Some((
        AcceptedLineFingerprintEventInput {
            event_type: "codex.accepted_line_fingerprints",
            turn_id: turn_id.to_string(),
            thread_id,
            product_surface: Some("codex".to_string()),
            model_slug: Some(resolved_config.model.clone()),
            // The receiving field is required; without an authoritative
            // completion timestamp don't substitute the reducer wall clock.
            completed_at: turn_completed_at(turn_state, turn_state.completed.as_ref()?)?,
            repo_hash: None,
            accepted_added_lines: summary.accepted_added_lines,
            accepted_deleted_lines: summary.accepted_deleted_lines,
        },
        resolved_config.permission_profile_cwd.clone(),
    ))
}

fn turn_completed_at(turn_state: &TurnState, completed: &CompletedTurnState) -> Option<u64> {
    completed.completed_at.or_else(|| {
        let ms = turn_state.timing.as_ref()?.completed_at_unix_ms;
        option_i64_to_u64(ms).map(|ms| ms / 1000)
    })
}

fn codex_turn_event_params(
    app_server_client: CodexAppServerClientMetadata,
    runtime: CodexRuntimeMetadata,
    turn_id: String,
    turn_state: &TurnState,
    thread_metadata: &ThreadMetadataState,
) -> CodexTurnEventParams {
    let (Some(thread_id), Some(completed)) =
        (turn_state.thread_id.clone(), turn_state.completed.as_ref())
    else {
        unreachable!("turn event params require thread and terminal authority");
    };
    let config = turn_state.resolved_config.as_ref();
    let profile = turn_state.profile.as_ref();
    let token_usage = turn_state.token_usage.as_ref();
    let codex_error = turn_state.codex_error.as_ref();
    let tool_counts_complete =
        turn_state.start_baseline_seen && !turn_state.tool_counts_incomplete;
    let mut missing_facts = Vec::new();
    if config.is_none() {
        missing_facts.push("resolved_config");
    }
    if profile.is_none() {
        missing_facts.push("turn_profile");
    }
    if token_usage.is_none() {
        missing_facts.push("token_usage");
    }
    CodexTurnEventParams {
        thread_id,
        session_id: thread_metadata.session_id.clone(),
        turn_id,
        app_server_client,
        runtime,
        submission_type: config.and_then(|config| config.submission_type),
        ephemeral: config.map(|config| config.ephemeral),
        thread_source: thread_metadata.thread_source.clone(),
        initialization_mode: thread_metadata.initialization_mode,
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        model: config.map(|config| config.model.clone()),
        model_provider: config.map(|config| config.model_provider.clone()),
        sandbox_policy: config.map(|config| {
            sandbox_policy_mode(&config.permission_profile, config.permission_profile_cwd.as_path())
        }),
        reasoning_effort: config.and_then(|config| config.reasoning_effort.as_ref().map(ToString::to_string)),
        reasoning_summary: config.and_then(|config| reasoning_summary_mode(config.reasoning_summary)),
        service_tier: config.map(|config| {
            config.service_tier.map(|value| value.to_string()).unwrap_or_else(|| "default".to_string())
        }),
        approval_policy: config.map(|config| config.approval_policy.to_string()),
        sandbox_network_access: config.map(|config| config.sandbox_network_access),
        collaboration_mode: config.map(|config| collaboration_mode_mode(config.collaboration_mode)),
        personality: config.and_then(|config| personality_mode(config.personality)),
        workspace_kind: config.and_then(|config| config.workspace_kind.clone()),
        num_input_images: turn_state.num_input_images,
        is_first_turn: config.map(|config| config.is_first_turn),
        status: completed.status,
        turn_error: completed.turn_error.clone(),
        codex_error_kind: codex_error.map(|error| error.kind),
        codex_error_http_status_code: codex_error.and_then(|error| error.http_status_code),
        steer_count: (turn_state.start_baseline_seen && !turn_state.steer_history_incomplete)
            .then_some(turn_state.steer_count),
        total_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.total),
        shell_command_count: tool_counts_complete.then_some(turn_state.tool_counts.shell_command),
        file_change_count: tool_counts_complete.then_some(turn_state.tool_counts.file_change),
        mcp_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.mcp_tool_call),
        dynamic_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.dynamic_tool_call),
        subagent_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.subagent_tool_call),
        web_search_count: tool_counts_complete.then_some(turn_state.tool_counts.web_search),
        image_generation_count: tool_counts_complete.then_some(turn_state.tool_counts.image_generation),
        token_usage_scope: "turn",
        token_usage_coverage: token_usage.and_then(|usage| usage.coverage),
        input_tokens: token_usage.map(|usage| usage.input_tokens),
        cached_input_tokens: token_usage.map(|usage| usage.cached_input_tokens),
        output_tokens: token_usage.map(|usage| usage.output_tokens),
        reasoning_output_tokens: token_usage.map(|usage| usage.reasoning_output_tokens),
        total_tokens: token_usage.map(|usage| usage.total_tokens),
        before_first_sampling_ms: profile.map(|profile| profile.before_first_sampling_ms),
        sampling_ms: profile.map(|profile| profile.sampling_ms),
        between_sampling_overhead_ms: profile.map(|profile| profile.between_sampling_overhead_ms),
        tool_blocking_ms: profile.map(|profile| profile.tool_blocking_ms),
        after_last_sampling_ms: profile.map(|profile| profile.after_last_sampling_ms),
        sampling_request_count: profile.map(|profile| profile.sampling_request_count),
        sampling_retry_count: profile.map(|profile| profile.sampling_retry_count),
        compaction: profile.map(|profile| profile.compaction),
        tool_result: profile.map(|profile| profile.tool_result),
        server_end_turn_false: profile.map(|profile| profile.server_end_turn_false),
        pending_input: profile.map(|profile| profile.pending_input),
        stop_hook: profile.map(|profile| profile.stop_hook),
        invalid_image_recovery: profile.map(|profile| profile.invalid_image_recovery),
        timing: turn_state.timing.clone(),
        duration_ms: completed.duration_ms,
        started_at: turn_state.started_at,
        completed_at: turn_completed_at(turn_state, completed),
        missing_facts,
    }
}

fn sandbox_policy_mode(permission_profile: &PermissionProfile, cwd: &Path) -> &'static str {
    match permission_profile {
        PermissionProfile::Disabled => "full_access",
        PermissionProfile::External { .. } => "external_sandbox",
        PermissionProfile::Managed { .. } => {
            let file_system_policy = permission_profile.file_system_sandbox_policy();
            if file_system_policy.has_full_disk_write_access() {
                if permission_profile.network_sandbox_policy().is_enabled() {
                    "full_access"
                } else {
                    "external_sandbox"
                }
            } else if file_system_policy
                .get_writable_roots_with_cwd(cwd)
                .is_empty()
            {
                "read_only"
            } else {
                "workspace_write"
            }
        }
    }
}

fn collaboration_mode_mode(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::Plan => "plan",
        ModeKind::Default | ModeKind::PairProgramming | ModeKind::Execute => "default",
    }
}

fn reasoning_summary_mode(summary: Option<ReasoningSummary>) -> Option<String> {
    match summary {
        Some(ReasoningSummary::None) | None => None,
        Some(summary) => Some(summary.to_string()),
    }
}

fn personality_mode(personality: Option<Personality>) -> Option<String> {
    match personality {
        Some(Personality::None) | None => None,
        Some(personality) => Some(personality.to_string()),
    }
}

fn analytics_turn_status(status: codex_app_server_protocol::TurnStatus) -> Option<TurnStatus> {
    match status {
        codex_app_server_protocol::TurnStatus::Completed => Some(TurnStatus::Completed),
        codex_app_server_protocol::TurnStatus::Failed => Some(TurnStatus::Failed),
        codex_app_server_protocol::TurnStatus::Interrupted => Some(TurnStatus::Interrupted),
        codex_app_server_protocol::TurnStatus::InProgress => None,
    }
}

pub(crate) fn num_input_images(input: &[UserInput]) -> usize {
    input
        .iter()
        .filter(|item| matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. }))
        .count()
}

fn rejection_reason_from_error_type(
    error_type: Option<AnalyticsJsonRpcError>,
) -> Option<TurnSteerRejectionReason> {
    match error_type? {
        AnalyticsJsonRpcError::TurnSteer(error) => Some(error.into()),
        AnalyticsJsonRpcError::Input(error) => Some(error.into()),
    }
}

pub(crate) fn skill_id_for_local_skill(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &Path,
    skill_name: &str,
) -> String {
    let path = normalize_path_for_skill_id(repo_url, repo_root, skill_path);
    let mut hasher = sha1::Sha1::new();
    hasher.update(b"skill-identity-v2\0");
    if let Some(url) = repo_url {
        hasher.update(b"repo\0");
        hash_skill_identity_component(&mut hasher, url);
    } else {
        hasher.update(b"personal\0");
    }
    hash_skill_identity_component(&mut hasher, &path);
    hash_skill_identity_component(&mut hasher, skill_name);
    hex::encode(sha1::Digest::finalize(hasher))
}

fn hash_skill_identity_component(hasher: &mut sha1::Sha1, component: &str) {
    hasher.update((component.len() as u64).to_be_bytes());
    hasher.update(component.as_bytes());
}

/// Returns a normalized path for skill ID construction.
///
/// - Repo-scoped skills use a path relative to the repo root.
/// - User/admin/system skills use an absolute path.
pub(crate) fn normalize_path_for_skill_id(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &Path,
) -> String {
    let resolved_path =
        std::fs::canonicalize(skill_path).unwrap_or_else(|_| skill_path.to_path_buf());
    match (repo_url, repo_root) {
        (Some(_), Some(root)) => {
            let resolved_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            resolved_path
                .strip_prefix(&resolved_root)
                .unwrap_or(resolved_path.as_path())
                .to_string_lossy()
                .replace('\\', "/")
        }
        _ => resolved_path.to_string_lossy().replace('\\', "/"),
    }
}

