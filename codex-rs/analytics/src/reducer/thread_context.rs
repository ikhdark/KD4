//! Manage connection and thread metadata, ancestry lookup and retirement.

use super::AnalyticsDropSite;
use super::AnalyticsReducer;
use super::ConnectionState;
use super::MAX_PENDING_ANALYTICS_ITEMS;
use super::MissingAnalyticsContext;
use super::REDUCER_TARGET;
use super::RequestState;
use super::ThreadAnalyticsState;
use super::ThreadMetadataState;
use super::warn_missing_analytics_context;
use crate::dispatch::DispatchEvents;
use crate::events::AppServerRpcTransport;
use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexRuntimeMetadata;
use crate::events::ThreadInitializedEvent;
use crate::events::ThreadInitializedEventParams;
use crate::events::TrackEventRequest;
use crate::events::subagent_source_name;
use crate::events::subagent_thread_started_event_request;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::ThreadInitializationMode;
use codex_app_server_protocol_types::InitializeParams;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;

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

impl AnalyticsReducer {
    pub(super) fn retire_closed_metadata(&mut self) {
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
            target: REDUCER_TARGET,
            thread_id,
            "analytics context unavailable: thread metadata capacity reached"
        );
        false
    }

    pub(super) fn retire_thread_when_unreferenced(&mut self, thread_id: &str) {
        if let Some(thread) = self.threads.get_mut(thread_id) {
            thread.retire_when_unreferenced = true;
            self.retirement_pending = true;
            self.retirement_dirty = true;
        }
    }

    pub(super) fn ingest_connection_closed(&mut self, connection_id: u64) {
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
            self.retire_thread_when_unreferenced(&thread_id);
        }
    }

    pub(super) fn ingest_initialize(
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
                    target: REDUCER_TARGET,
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

    pub(super) fn ingest_subagent_thread_started(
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

    pub(super) fn emit_thread_initialized(
        &mut self,
        connection_id: u64,
        thread: codex_app_server_protocol_types::Thread,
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

    pub(super) fn thread_connection_id<'a>(&'a self, mut thread_id: &'a str) -> Option<u64> {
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

    pub(super) fn thread_metadata_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
    ) -> Option<(&ThreadAnalyticsState, &ThreadMetadataState)> {
        if let Some(thread) = self.threads.get(drop_site.thread_id)
            && let Some(metadata) = thread.metadata.as_ref()
        {
            return Some((thread, metadata));
        }
        warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
        None
    }

    pub(super) fn thread_context_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
    ) -> Option<(
        &ConnectionState,
        &ThreadAnalyticsState,
        &ThreadMetadataState,
    )> {
        self.thread_context_with_connection_or_warn(drop_site, None)
    }

    pub(super) fn thread_context_with_connection_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
        bound_connection: Option<u64>,
    ) -> Option<(
        &ConnectionState,
        &ThreadAnalyticsState,
        &ThreadMetadataState,
    )> {
        // A turn started by an RPC keeps its original binding, even after a resume.
        let Some(connection_id) =
            bound_connection.or_else(|| self.thread_connection_id(drop_site.thread_id))
        else {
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
        let (thread_state, thread_metadata) = self.thread_metadata_or_warn(drop_site)?;
        Some((connection_state, thread_state, thread_metadata))
    }
}
