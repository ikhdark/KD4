//! Correlate client RPCs with their responses and emit turn steering events.

use super::AnalyticsDropSite;
use super::AnalyticsReducer;
use super::MAX_PENDING_ANALYTICS_ITEMS;
use super::MissingAnalyticsContext;
use super::PendingTurnStartState;
use super::PendingTurnSteerState;
use super::REDUCER_TARGET;
use super::RequestState;
use super::warn_missing_analytics_context;
use crate::dispatch::DispatchEvents;
use crate::events::CodexTurnSteerEventParams;
use crate::events::CodexTurnSteerEventRequest;
use crate::events::TrackEventRequest;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::ThreadInitializationMode;
use crate::facts::TurnSteerRejectionReason;
use crate::facts::TurnSteerResult;
use crate::now_unix_seconds;
use codex_app_server_protocol::ClientResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::TurnSteerResponse;
use tokio::time::Instant;

impl AnalyticsReducer {
    pub(super) async fn ingest_turn_request(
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
            tracing::warn!(target: REDUCER_TARGET, "retiring analytics RPC correlation at capacity");
        }
        self.remove_request(&key);
        if let RequestState::TurnSteer(request) = &state {
            *self.pending_steers_by_turn.entry(request.expected_turn_id.clone()).or_default() += 1;
        }
        self.requests.insert(key, (Instant::now(), state));
    }

    pub(super) fn remove_request(&mut self, key: &(u64, RequestId)) -> Option<RequestState> {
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

    pub(super) async fn ingest_response(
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

    pub(super) fn ingest_error_response(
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
}

fn rejection_reason_from_error_type(
    error_type: Option<AnalyticsJsonRpcError>,
) -> Option<TurnSteerRejectionReason> {
    match error_type? {
        AnalyticsJsonRpcError::TurnSteer(error) => Some(error.into()),
        AnalyticsJsonRpcError::Input(error) => Some(error.into()),
    }
}
