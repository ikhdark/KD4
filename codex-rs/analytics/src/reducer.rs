mod client_rpc;
mod notifications;
mod reviews;
mod thread_context;
mod tool_items;
mod turn_events;

pub(crate) use reviews::analytics_review_request;
pub(crate) use tool_items::AnalyticsToolItem;
pub(crate) use tool_items::analytics_tool_item;
pub(crate) use tool_items::tracked_tool_item_id;

use crate::dispatch::DispatchEvents;
use crate::events::CodexAppMentionedEventRequest;
use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexAppUsedEventRequest;
use crate::events::CodexCompactionEventRequest;
use crate::events::CodexHookRunEventRequest;
use crate::events::CodexPluginEventRequest;
use crate::events::CodexPluginInstallFailedEventRequest;
use crate::events::CodexPluginInstallFailedMetadata;
use crate::events::CodexPluginInstallRequestedEventRequest;
use crate::events::CodexPluginUsedEventRequest;
use crate::events::CodexRuntimeMetadata;
use crate::events::CodexTurnDeliveryEventRequest;
use crate::events::FinalApprovalOutcome;
use crate::events::ReviewSubjectKind;
use crate::events::ReviewTrigger;
use crate::events::SkillInvocationEventParams;
use crate::events::SkillInvocationEventRequest;
use crate::events::ToolItemFailureKind;
use crate::events::ToolItemTerminalStatus;
use crate::events::TrackEventRequest;
use crate::events::codex_app_metadata;
use crate::events::codex_compaction_event_params;
use crate::events::codex_hook_run_metadata;
use crate::events::codex_plugin_install_requested_metadata;
use crate::events::codex_plugin_metadata;
use crate::events::codex_plugin_used_metadata;
use crate::events::plugin_state_event_type;
use crate::facts::AnalyticsFact;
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
use crate::facts::ThreadInitializationMode;
use crate::facts::TurnCodexError;
use crate::facts::TurnProfile;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnStatus;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::UserInput;
use codex_protocol::protocol::SkillScope;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTiming;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use tokio::time::Instant;

// Keep the original tracing target for warnings emitted by reducer children.
const REDUCER_TARGET: &str = module_path!();

// Terminal facts can be dropped by the bounded analytics queue. Keep pending
// correlation state bounded even when those facts never reach the reducer.
const MAX_PENDING_ANALYTICS_ITEMS: usize = 4096;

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

fn observed_duration_ms(started_at_ms: u64, completed_at_ms: u64) -> Option<u64> {
    completed_at_ms.checked_sub(started_at_ms)
}

pub(crate) fn num_input_images(input: &[UserInput]) -> usize {
    input
        .iter()
        .filter(|item| matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. }))
        .count()
}
