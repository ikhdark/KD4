use crate::events::AppServerRpcTransport;
use crate::accepted_lines::accepted_line_counts_from_unified_diff;
use crate::dispatch::DISPATCH_QUEUE_BATCHES;
use crate::dispatch::DispatchEvent;
use crate::dispatch::DispatchEvents;
use crate::dispatch::MAX_BATCH_BYTES;
use crate::dispatch::MAX_BATCH_EVENTS;
use crate::dispatch::RepositoryEnricher;
use crate::events::current_runtime_metadata;
use crate::facts::AnalyticsFact;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::AnalyticsNotification;
use crate::facts::AppInvocation;
use crate::facts::AppMentionedInput;
use crate::facts::AppUsedInput;

use crate::facts::CustomAnalyticsFact;
use crate::facts::HookRunFact;
use crate::facts::HookRunInput;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequested;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginInstallSource;
use crate::facts::PluginState;
use crate::facts::PluginStateChangedInput;
use crate::facts::SkillInvocation;
use crate::facts::SkillInvokedInput;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::TrackEventsContext;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnDeliveryFact;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnTokenUsageFact;
use crate::reducer::AnalyticsReducer;
use crate::reducer::analytics_review_request;
use crate::reducer::analytics_tool_item;
use crate::reducer::tracked_tool_item_id;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ClientResponsePayload;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadItem;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::default_client::create_client_pool;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;

const ANALYTICS_EVENTS_QUEUE_SIZE: usize = 256;
const ANALYTICS_EVENTS_TIMEOUT: Duration = Duration::from_secs(10);
const ANALYTICS_EVENT_DEDUPE_MAX_KEYS: usize = 4096;
const ANALYTICS_EVENTS_BATCH_SIZE: usize = MAX_BATCH_EVENTS;

type UsageEventKey = (String, String, String);

#[derive(Default)]
struct UsageEventDedupe {
    epoch: Option<u64>,
    keys: HashSet<Arc<UsageEventKey>>,
    order: VecDeque<Arc<UsageEventKey>>,
}

#[derive(Clone)]
pub(crate) struct AnalyticsEventsQueue {
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) loss_epoch: Arc<AtomicU64>,
    pub(crate) sender: mpsc::Sender<AnalyticsFact>,
    app_used_emitted_keys: Arc<Mutex<UsageEventDedupe>>,
    plugin_used_emitted_keys: Arc<Mutex<UsageEventDedupe>>,
}

struct AnalyticsPermit<'a> {
    permit: mpsc::Permit<'a, AnalyticsFact>,
    epoch: u64,
}

impl AnalyticsPermit<'_> {
    fn send(self, fact: AnalyticsFact) {
        self.permit.send(bind_analytics_fact(self.epoch, fact));
    }
}

fn bind_analytics_fact(epoch: u64, fact: AnalyticsFact) -> AnalyticsFact {
    AnalyticsFact::AuthBound { epoch, fact: Box::new(fact) }
}

struct AnalyticsDispatchGuard { auth_manager: Arc<AuthManager>, epoch: u64 }
impl codex_http_client::RequestDispatchGuard for AnalyticsDispatchGuard {
    fn admit(&self, dispatch: &mut dyn FnMut()) -> Result<(), String> {
        self.auth_manager.with_policy_auth_epoch(self.epoch, dispatch)
            .map_err(|_| "analytics authentication changed before dispatch".into())
    }
}

async fn ingest_bound_fact(
    input: AnalyticsFact, reducer: &mut AnalyticsReducer, auth: &AuthManager,
    reducer_epoch: &mut Option<u64>, events: &mut DispatchEvents,
) {
    let AnalyticsFact::AuthBound { epoch, fact } = input else { return; };
    let Ok((current_epoch, _)) = auth.policy_auth_snapshot() else { return; };
    if *reducer_epoch != Some(current_epoch) {
        reducer.reset_for_auth_transition();
        events.clear();
        *reducer_epoch = Some(current_epoch);
    }
    if epoch == current_epoch { reducer.ingest(*fact, events).await; }
}

#[derive(Clone)]
pub struct AnalyticsEventsClient {
    queue: Option<AnalyticsEventsQueue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AnalyticsEventsDestination {
    Http {
        url: String,
    },
    #[cfg(debug_assertions)]
    CaptureFile {
        path: PathBuf,
    },
}

impl AnalyticsEventsDestination {
    fn from_base_url(base_url: String) -> Self {
        let capture_file = analytics_capture_file_from_env();
        #[cfg(debug_assertions)]
        if let Some(path) = capture_file {
            tracing::warn!(
                path = %path.display(),
                "analytics event capture enabled; network delivery is disabled"
            );
            return Self::CaptureFile { path };
        }

        #[cfg(not(debug_assertions))]
        let _ = capture_file;

        let base_url = base_url.trim_end_matches('/');
        Self::Http {
            url: format!("{base_url}/codex/analytics-events/events"),
        }
    }
}

fn analytics_capture_file_from_env() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        std::env::var_os(crate::analytics_capture::ANALYTICS_EVENTS_CAPTURE_FILE_ENV_VAR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    #[cfg(not(debug_assertions))]
    None
}

impl AnalyticsEventsQueue {
    fn new(
        auth_manager: Arc<AuthManager>,
        destination: AnalyticsEventsDestination,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel(ANALYTICS_EVENTS_QUEUE_SIZE);
        let http_clients = create_client_pool(http_client_factory, ClientRouteClass::Api);
        let loss_epoch = Arc::new(AtomicU64::new(0));
        let worker_loss_epoch = Arc::clone(&loss_epoch);
        let queue_auth_manager = Arc::clone(&auth_manager);
        // Keep reduction responsive while a single ordered HTTP owner is slow.
        // Bound queued dispatch batches to the original fact queue's scale.
        let (dispatch, mut dispatches) = mpsc::channel::<(u64, Vec<DispatchEvent>)>(DISPATCH_QUEUE_BATCHES);
        let dispatch_auth = Arc::clone(&auth_manager);
        let dispatch_loss_epoch = Arc::clone(&loss_epoch);
        tokio::spawn(async move {
            #[cfg(debug_assertions)]
            if let AnalyticsEventsDestination::CaptureFile { path } = &destination {
                let path = path.clone();
                run_capture_io(path, "initialize", |path| crate::analytics_capture::initialize(path)).await;
            }
            let enricher = RepositoryEnricher::default();
            while let Some((epoch, events)) = dispatches.recv().await {
                send_track_events(&dispatch_auth, epoch, &destination, &http_clients,
                    &enricher, &dispatch_loss_epoch, events).await;
            }
        });
        tokio::spawn(async move {
            let mut reducer = AnalyticsReducer::default();
            let mut reducer_epoch = None;
            let mut next_finalization = None;
            loop {
                // None as the outer value means a grace timer fired; None
                // from recv means the last producer and all permits are gone.
                let received = if let Some(deadline) = next_finalization {
                    tokio::select! {
                        input = receiver.recv() => Some(input),
                        () = tokio::time::sleep_until(deadline) => None,
                    }
                } else {
                    Some(receiver.recv().await)
                };
                let closing = matches!(received, Some(None));
                let mut events = DispatchEvents::default();
                if let Some(Some(input)) = received {
                    reducer.observe_delivery_loss(worker_loss_epoch.load(Ordering::Acquire));
                    ingest_bound_fact(input, &mut reducer, &auth_manager, &mut reducer_epoch, &mut events).await;
                }
                // A grace expiry must not jump ahead of facts already
                // accepted into the queue. Drain the bounded FIFO prefix in
                // front of us before attempting its fallback.
                let expired_prefix_drained = next_finalization
                    .is_some_and(|deadline| deadline <= tokio::time::Instant::now());
                let remaining = if expired_prefix_drained {
                    receiver.len()
                } else {
                    ANALYTICS_EVENTS_BATCH_SIZE - 1
                };
                for _ in 0..remaining {
                    let Ok(input) = receiver.try_recv() else {
                        break;
                    };
                    reducer.observe_delivery_loss(worker_loss_epoch.load(Ordering::Acquire));
                    ingest_bound_fact(input, &mut reducer, &auth_manager, &mut reducer_epoch, &mut events).await;
                }
                // Read the epoch before checking queue emptiness: a newer
                // loss must not be absorbed ahead of its earlier-queued fact.
                let drained_epoch = worker_loss_epoch.load(Ordering::Acquire);
                // Outstanding permits are not an empty producer window, even
                // if their payloads have not reached the receiver yet.
                let caught_up = receiver.capacity() == ANALYTICS_EVENTS_QUEUE_SIZE;
                if caught_up {
                    reducer.delivery_queue_drained(drained_epoch);
                }
                next_finalization = reducer.flush_completed_turns(
                    &mut events, caught_up, expired_prefix_drained, closing,
                ).await;
                if let Some(epoch) = reducer_epoch {
                    let mut dropped = events.dropped;
                    for batch in events.into_batches() {
                        if dispatch.try_send((epoch, batch)).is_err() {
                            dropped = true;
                            break;
                        }
                    }
                    if dropped {
                        record_delivery_loss(&worker_loss_epoch);
                        tracing::warn!("dropping analytics dispatch: event, byte, or queue budget exhausted");
                    }
                }
                if closing {
                    break;
                }
            }
        });
        Self {
            auth_manager: queue_auth_manager,
            sender,
            loss_epoch,
            app_used_emitted_keys: Arc::new(Mutex::new(UsageEventDedupe::default())),
            plugin_used_emitted_keys: Arc::new(Mutex::new(UsageEventDedupe::default())),
        }
    }

    fn try_send(&self, input: AnalyticsFact) {
        let epoch = match self.admission_epoch() { Ok(epoch) => epoch, Err(()) => return };
        if self.sender.try_send(bind_analytics_fact(epoch, input)).is_err() {
            self.record_delivery_loss();
            tracing::warn!("dropping analytics events: queue is full");
        }
    }

    fn admission_epoch(&self) -> Result<u64, ()> {
        self.auth_manager.policy_auth_snapshot()
            .map(|(epoch, _)| epoch).map_err(|_| ())
    }

    fn try_reserve(&self) -> Option<AnalyticsPermit<'_>> {
        let epoch = self.admission_epoch().ok()?;
        self.sender
            .try_reserve()
            .map(|permit| AnalyticsPermit { permit, epoch })
            .map_err(|err| {
                self.record_delivery_loss();
                tracing::warn!("dropping analytics events: {err}");
            })
            .ok()
    }

    fn record_delivery_loss(&self) {
        record_delivery_loss(&self.loss_epoch);
    }

    fn try_reserve_usage(
        &self,
        emitted: &Mutex<UsageEventDedupe>,
        key: Option<UsageEventKey>,
    ) -> Option<AnalyticsPermit<'_>> {
        let Some(key) = key else { return self.try_reserve(); };
        let mut emitted = emitted.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let epoch = self.admission_epoch().ok()?;
        if emitted.epoch != Some(epoch) {
            *emitted = UsageEventDedupe {
                epoch: Some(epoch),
                ..UsageEventDedupe::default()
            };
        }
        if emitted.keys.contains(&key) {
            return None;
        }
        // Admission and deduplication are one synchronous operation. A
        // duplicate at capacity is not delivery loss, and a rejected first
        // emission must remain retryable.
        let permit = self.sender.try_reserve().map_err(|_| self.record_delivery_loss()).ok()?;
        let permit = AnalyticsPermit { permit, epoch };
        // Keep the last distinct admitted keys in this auth epoch. A
        // duplicate does not displace another identity from the FIFO horizon.
        if emitted.keys.len() >= ANALYTICS_EVENT_DEDUPE_MAX_KEYS
            && let Some(oldest) = emitted.order.pop_front()
        {
            emitted.keys.remove(&oldest);
        }
        let key = Arc::new(key);
        emitted.order.push_back(Arc::clone(&key));
        emitted.keys.insert(key);
        Some(permit)
    }
}

fn record_delivery_loss(epoch: &AtomicU64) {
    let _ = epoch.try_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
        Some(epoch.saturating_add(1))
    });
}

fn bounded_invocations<T>(
    queue: &AnalyticsEventsQueue,
    tracking: &TrackEventsContext,
    items: Vec<T>,
    item_bytes: impl Fn(&T) -> usize,
) -> Vec<T> {
    let mut accepted = Vec::new();
    let tracking_bytes = [
        &tracking.thread_id, &tracking.turn_id, &tracking.model_slug, &tracking.product_client_id,
    ].iter().fold(0usize, |total, value| total.saturating_add(value.capacity()));
    let mut remaining = MAX_BATCH_BYTES.saturating_sub(tracking_bytes);
    let candidate_limit = MAX_BATCH_EVENTS * DISPATCH_QUEUE_BATCHES;
    let mut dropped = items.len() > candidate_limit;
    for item in items.into_iter().take(candidate_limit) {
        let bytes = item_bytes(&item).saturating_add(std::mem::size_of::<T>());
        if bytes > remaining {
            dropped = true;
        } else {
            remaining -= bytes;
            accepted.push(item);
        }
    }
    if dropped {
        queue.record_delivery_loss();
        tracing::warn!("dropping analytics invocations: fact event or byte budget exhausted");
    }
    accepted
}

impl AnalyticsEventsClient {
    pub fn new(
        auth_manager: Arc<AuthManager>,
        base_url: String,
        analytics_enabled: Option<bool>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self {
            queue: (analytics_enabled != Some(false)).then(|| {
                let destination = AnalyticsEventsDestination::from_base_url(base_url);
                AnalyticsEventsQueue::new(
                    Arc::clone(&auth_manager),
                    destination,
                    http_client_factory,
                )
            }),
        }
    }

    pub fn disabled() -> Self {
        Self { queue: None }
    }

    pub fn track_skill_invocations(
        &self,
        tracking: TrackEventsContext,
        invocations: Vec<SkillInvocation>,
    ) {
        if invocations.is_empty() {
            return;
        }
        let Some(queue) = self.queue.as_ref() else { return; };
        let Some(permit) = queue.try_reserve() else { return; };
        let invocations = bounded_invocations(queue, &tracking, invocations, |item| {
            item.skill_name.capacity().saturating_add(item.skill_path.capacity())
                .saturating_add(item.plugin_id.as_ref().map_or(0, String::capacity))
        });
        if !invocations.is_empty() {
            permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::SkillInvoked(
                SkillInvokedInput { tracking, invocations },
            )));
        }
    }

    pub fn track_initialize(
        &self,
        connection_id: u64,
        params: InitializeParams,
        product_client_id: String,
        rpc_transport: AppServerRpcTransport,
    ) {
        let Some(permit) = self
            .queue
            .as_ref()
            .and_then(AnalyticsEventsQueue::try_reserve)
        else {
            return;
        };
        permit.send(AnalyticsFact::Initialize {
            connection_id,
            params,
            product_client_id,
            runtime: current_runtime_metadata(),
            rpc_transport,
        });
    }

    pub fn track_subagent_thread_started(&self, input: SubAgentThreadStartedInput) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::SubAgentThreadStarted(input),
        ));
    }

    pub fn track_app_mentioned(&self, tracking: TrackEventsContext, mentions: Vec<AppInvocation>) {
        if mentions.is_empty() {
            return;
        }
        let Some(queue) = self.queue.as_ref() else { return; };
        let Some(permit) = queue.try_reserve() else { return; };
        let mentions = bounded_invocations(queue, &tracking, mentions, |item| {
            item.connector_id.as_ref().map_or(0, String::capacity)
                .saturating_add(item.app_name.as_ref().map_or(0, String::capacity))
        });
        if !mentions.is_empty() {
            permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::AppMentioned(
                AppMentionedInput { tracking, mentions },
            )));
        }
    }

    pub fn track_request(
        &self,
        connection_id: u64,
        request_id: RequestId,
        request: &ClientRequest,
    ) {
        if !matches!(
            request,
            ClientRequest::TurnStart { .. } | ClientRequest::TurnSteer { .. }
        ) {
            return;
        }
        let Some(permit) = self
            .queue
            .as_ref()
            .and_then(AnalyticsEventsQueue::try_reserve)
        else {
            return;
        };
        permit.send(AnalyticsFact::TurnRequest {
            connection_id,
            request_id,
            request: match request {
                ClientRequest::TurnStart { params, .. } => crate::facts::TurnRequestFact::Start {
                    thread_id: params.thread_id.clone(),
                    num_input_images: crate::reducer::num_input_images(&params.input),
                },
                ClientRequest::TurnSteer { params, .. } => crate::facts::TurnRequestFact::Steer {
                    thread_id: params.thread_id.clone(), expected_turn_id: params.expected_turn_id.clone(),
                    num_input_images: crate::reducer::num_input_images(&params.input),
                },
                _ => unreachable!("request selection above"),
            },
        });
    }

    pub fn track_app_used(&self, tracking: TrackEventsContext, app: AppInvocation) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let key = app.connector_id.as_ref().map(|id|
            (tracking.thread_id.clone(), tracking.turn_id.clone(), id.clone()));
        let Some(permit) = queue.try_reserve_usage(&queue.app_used_emitted_keys, key) else { return; };
        permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::AppUsed(
            AppUsedInput { tracking, app },
        )));
    }

    pub fn track_hook_run(&self, tracking: TrackEventsContext, hook: HookRunFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::HookRun(
            HookRunInput { tracking, hook },
        )));
    }

    pub fn track_plugin_used(&self, tracking: TrackEventsContext, plugin: PluginTelemetryMetadata) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let key = plugin.plugin_id.as_ref().map(PluginId::as_key)
            .or_else(|| plugin.remote_plugin_id.clone())
            .map(|id| (tracking.thread_id.clone(), tracking.turn_id.clone(), id));
        let Some(permit) = queue.try_reserve_usage(&queue.plugin_used_emitted_keys, key) else { return; };
        permit.send(AnalyticsFact::Custom(CustomAnalyticsFact::PluginUsed(
            crate::facts::PluginUsedInput { tracking, plugin },
        )));
    }

    pub fn track_plugin_install_requested(
        &self,
        tracking: TrackEventsContext,
        request: PluginInstallRequested,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallRequested(PluginInstallRequestedInput {
                tracking,
                request,
            }),
        ));
    }

    pub fn track_compaction(&self, event: crate::facts::CodexCompactionEvent) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::Compaction(
            Box::new(event),
        )));
    }



    pub fn track_turn_resolved_config(&self, fact: TurnResolvedConfigFact) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::TurnResolvedConfig(Box::new(fact)),
        ));
    }

    pub fn track_turn_token_usage(&self, fact: TurnTokenUsageFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnTokenUsage(
            Box::new(fact),
        )));
    }

    pub fn track_turn_profile(&self, fact: TurnProfileFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnProfile(
            Box::new(fact),
        )));
    }

    pub fn track_turn_delivery(&self, fact: TurnDeliveryFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnDelivery(
            Box::new(fact),
        )));
    }

    pub fn track_turn_codex_error(&self, fact: TurnCodexErrorFact) {
        self.record_fact(AnalyticsFact::Custom(CustomAnalyticsFact::TurnCodexError(
            Box::new(fact),
        )));
    }

    pub fn track_plugin_installed(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Installed,
            }),
        ));
    }

    pub fn track_plugin_install_failed(
        &self,
        plugin: PluginTelemetryMetadata,
        source: PluginInstallSource,
        error_type: String,
    ) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginInstallFailed(PluginInstallFailedInput {
                plugin,
                source,
                error_type,
            }),
        ));
    }



    pub fn track_plugin_uninstalled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Uninstalled,
            }),
        ));
    }

    pub fn track_plugin_enabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Enabled,
            }),
        ));
    }

    pub fn track_plugin_disabled(&self, plugin: PluginTelemetryMetadata) {
        self.record_fact(AnalyticsFact::Custom(
            CustomAnalyticsFact::PluginStateChanged(PluginStateChangedInput {
                plugin,
                state: PluginState::Disabled,
            }),
        ));
    }

    pub(crate) fn record_fact(&self, input: AnalyticsFact) {
        if let Some(queue) = self.queue.as_ref() {
            queue.try_send(input);
        }
    }

    pub fn track_connection_closed(&self, connection_id: u64) {
        self.record_fact(AnalyticsFact::ConnectionClosed { connection_id });
    }

    pub fn track_response(
        &self,
        connection_id: u64,
        request_id: RequestId,
        response: ClientResponsePayload,
    ) {
        self.track_response_inner(
            connection_id,
            request_id,
            response,
            /*thread_originator*/ None,
        );
    }

    pub fn track_response_with_thread_originator(
        &self,
        connection_id: u64,
        request_id: RequestId,
        response: ClientResponsePayload,
        thread_originator: String,
    ) {
        self.track_response_inner(connection_id, request_id, response, Some(thread_originator));
    }

    fn track_response_inner(
        &self,
        connection_id: u64,
        request_id: RequestId,
        mut response: ClientResponsePayload,
        thread_originator: Option<String>,
    ) {
        if !matches!(
            response,
            ClientResponsePayload::ThreadStart(_)
                | ClientResponsePayload::ThreadResume(_)
                | ClientResponsePayload::ThreadFork(_)
                | ClientResponsePayload::TurnStart(_)
                | ClientResponsePayload::TurnSteer(_)
        ) {
            return;
        }
        // Initialization analytics consumes metadata, never historic turns.
        match &mut response {
            ClientResponsePayload::ThreadStart(response) => response.thread.turns.clear(),
            ClientResponsePayload::ThreadResume(response) => response.thread.turns.clear(),
            ClientResponsePayload::ThreadFork(response) => response.thread.turns.clear(),
            _ => {}
        }
        self.record_fact(AnalyticsFact::ClientResponse {
            connection_id,
            request_id,
            response: Box::new(response),
            thread_originator,
        });
    }

    pub fn track_error_response(
        &self,
        connection_id: u64,
        request_id: RequestId,
        error_type: Option<AnalyticsJsonRpcError>,
    ) {
        self.record_fact(AnalyticsFact::ErrorResponse {
            connection_id,
            request_id,
            error_type,
        });
    }

    pub fn track_server_request(&self, _connection_id: u64, request: &ServerRequest) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        if !matches!(
            request,
            ServerRequest::CommandExecutionRequestApproval { .. }
                | ServerRequest::FileChangeRequestApproval { .. }
                | ServerRequest::PermissionsRequestApproval { .. }
        ) {
            return;
        }
        let Some(permit) = queue.try_reserve() else {
            return;
        };
        if let Some((request_id, review)) = analytics_review_request(request) {
            permit.send(AnalyticsFact::ServerRequest {
                request_id,
                review: Box::new(review),
            });
        }
    }

    pub fn track_server_response(
        &self,
        completed_at_ms: u64,
        request: &ServerRequest,
        result: &serde_json::Value,
    ) {
        // Only these responses are consumed by the reducer. In particular, do
        // not clone and decode large dynamic-tool results on their delivery path.
        // Permissions telemetry uses the separately resolved effective response.
        if !matches!(
            request,
            ServerRequest::CommandExecutionRequestApproval { .. }
                | ServerRequest::FileChangeRequestApproval { .. }
        ) {
            return;
        }
        let Some(permit) = self
            .queue
            .as_ref()
            .and_then(AnalyticsEventsQueue::try_reserve)
        else {
            return;
        };
        let Ok(response) = request.response_from_result(result.clone()) else {
            return;
        };
        permit.send(AnalyticsFact::ServerResponse {
            completed_at_ms,
            response: Box::new(response),
        });
    }

    pub fn track_effective_permissions_approval_response(
        &self,
        completed_at_ms: u64,
        request_id: RequestId,
        response: RequestPermissionsResponse,
    ) {
        self.record_fact(AnalyticsFact::EffectivePermissionsApprovalResponse {
            completed_at_ms,
            request_id,
            response: Box::new(response),
        });
    }

    pub fn track_server_request_aborted(&self, completed_at_ms: u64, request_id: RequestId) {
        self.record_fact(AnalyticsFact::ServerRequestAborted {
            completed_at_ms,
            request_id,
        });
    }

    pub fn track_notification(&self, notification: &ServerNotification) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let relevant = match notification {
            ServerNotification::ItemStarted(notification) => {
                tracked_tool_item_id(&notification.item).is_some()
            }
            ServerNotification::ItemCompleted(notification) => {
                tracked_tool_item_id(&notification.item).is_some()
                    || matches!(notification.item, ThreadItem::SubAgentActivity { .. })
            }
            ServerNotification::TurnStarted(_)
            | ServerNotification::TurnCompleted(_)
            | ServerNotification::TurnDiffUpdated(_)
            | ServerNotification::ThreadClosed(_)
            | ServerNotification::ThreadArchived(_)
            | ServerNotification::ThreadUnarchived(_) => true,
            _ => false,
        };
        if !relevant {
            return;
        }
        let Some(permit) = queue.try_reserve() else {
            return;
        };
        let notification = match notification {
            ServerNotification::ItemStarted(started) => {
                let Some(item) = analytics_tool_item(&started.item) else {
                    return;
                };
                AnalyticsNotification::ToolStarted {
                    item,
                    thread_id: started.thread_id.clone(),
                    turn_id: started.turn_id.clone(),
                    started_at_ms: started.started_at_ms,
                }
            }
            ServerNotification::ItemCompleted(completed) => {
                if matches!(completed.item, ThreadItem::SubAgentActivity { .. }) {
                    AnalyticsNotification::SubAgentActivityCompleted { turn_id: completed.turn_id.clone() }
                } else {
                    let Some(item) = analytics_tool_item(&completed.item) else {
                        return;
                    };
                    AnalyticsNotification::ToolCompleted {
                        item,
                        thread_id: completed.thread_id.clone(),
                        turn_id: completed.turn_id.clone(),
                        completed_at_ms: completed.completed_at_ms,
                    }
                }
            }
            ServerNotification::TurnStarted(started) => AnalyticsNotification::TurnStarted {
                thread_id: started.thread_id.clone(),
                turn_id: started.turn.id.clone(),
                started_at: started.turn.started_at,
            },
            ServerNotification::TurnCompleted(completed) => AnalyticsNotification::TurnCompleted {
                thread_id: completed.thread_id.clone(),
                turn_id: completed.turn.id.clone(),
                status: completed.turn.status.clone(),
                error: completed.turn.error.as_ref().and_then(|error| error.codex_error_info.clone()),
                started_at: completed.turn.started_at,
                completed_at: completed.turn.completed_at,
                duration_ms: completed.turn.duration_ms,
                timing: completed.timing.as_ref().or(completed.turn.timing.as_ref()).cloned(),
                timing_completed_at_ms: [&completed.timing, &completed.turn.timing]
                    .into_iter().filter_map(Option::as_ref)
                    .find_map(|timing| timing.completed_at_unix_ms.filter(|ms| *ms >= 0)),
            },
            ServerNotification::TurnDiffUpdated(updated) => AnalyticsNotification::TurnDiffUpdated {
                thread_id: updated.thread_id.clone(),
                turn_id: updated.turn_id.clone(),
                counts: accepted_line_counts_from_unified_diff(&updated.diff),
            },
            notification => AnalyticsNotification::Protocol(notification.clone()),
        };
        permit.send(AnalyticsFact::Notification(Box::new(notification)));
    }
}

async fn send_track_events(
    auth_manager: &Arc<AuthManager>,
    epoch: u64,
    destination: &AnalyticsEventsDestination,
    http_clients: &RouteAwareClientPool,
    enricher: &RepositoryEnricher,
    loss_epoch: &AtomicU64,
    events: Vec<DispatchEvent>,
) {
    let Some(auth) = auth_manager.auth().await else {
        return;
    };
    if !auth.uses_codex_backend() {
        return;
    }
    if auth_manager.policy_auth_snapshot().ok().map(|snapshot| snapshot.0) != Some(epoch) {
        return;
    }

    let (payload, dropped) = enricher.prepare(events).await;
    if dropped {
        record_delivery_loss(loss_epoch);
        tracing::warn!("dropping analytics events: enrichment or payload budget exhausted");
    }
    let Some(payload) = payload else { return; };
    // Enrichment can wait on the old epoch; never deliver those bytes using a
    // newer account. The HTTP guard also rechecks at the actual dispatch edge.
    if auth_manager.policy_auth_snapshot().ok().map(|snapshot| snapshot.0) != Some(epoch) {
        return;
    }
    match destination {
        AnalyticsEventsDestination::Http { url } => {
            codex_http_client::with_dispatch_guard(Some(Arc::new(AnalyticsDispatchGuard {
                auth_manager: Arc::clone(auth_manager), epoch,
            })), send_track_events_request(&auth, url, http_clients, payload)).await;
        }
        #[cfg(debug_assertions)]
        AnalyticsEventsDestination::CaptureFile { path } => {
            let auth_manager = Arc::clone(auth_manager);
            run_capture_io(path.clone(), "append", move |path| {
                // Recheck inside the worker; never hold the auth lock over IO.
                if auth_manager.policy_auth_snapshot()?.0 == epoch {
                    crate::analytics_capture::append_payload(path, payload)?;
                }
                Ok(())
            }).await;
        }
    }
}

async fn send_track_events_request(
    auth: &CodexAuth,
    url: &str,
    http_clients: &RouteAwareClientPool,
    payload: Vec<u8>,
) {
    let response = http_clients
        .post(url)
        .timeout(ANALYTICS_EVENTS_TIMEOUT)
        .headers(codex_model_provider::auth_provider_from_auth(auth).to_auth_headers())
        .header("Content-Type", "application/json")
        .body(payload)
        .send()
        .await;

    match response {
        Ok(response) if response.status().is_success() => {}
        Ok(response) => {
            let status = response.status();
            tracing::warn!(
                status = status.as_u16(),
                declared_body_bytes = response.content_length(),
                "events request failed"
            );
        }
        Err(err) => {
            tracing::warn!("failed to send events request: {err}");
        }
    }
}

#[cfg(debug_assertions)]
async fn run_capture_io(
    path: PathBuf,
    operation: &'static str,
    run: impl FnOnce(&std::path::Path) -> std::io::Result<()> + Send + 'static,
) {
    let display_path = path.clone();
    // The ordered dispatch owner awaits one write at a time. Open per append
    // as before so replacing/rotating the capture path is still supported.
    match tokio::task::spawn_blocking(move || run(&path)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::error!(
            path = %display_path.display(), operation,
            "analytics event capture failed; network delivery remains disabled: {err}"
        ),
        Err(err) => tracing::error!(
            path = %display_path.display(), operation,
            "analytics event capture worker failed; network delivery remains disabled: {err}"
        ),
    }
}
