//! Turn-session lifecycle, cached transport publication and recovery resets.

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_protocol::auth::AuthMode;
use codex_turn_timing::TurnTimingState;

use crate::client_common::ResponseAttemptIdentity;
use super::logical_context_hash;
use super::request_measurements::LogicalInputMeasurementCache;
use super::transport::websocket_connection_expiring;
use super::{ModelClient, ModelClientSession, WebsocketSession, WebsocketSetupFingerprint};

/// Belongs to the live turn, never the cached socket. A replacement after
/// predecessor eviction may receive a fresh token that supersedes the old route.
#[derive(Default)]
pub(super) struct TurnRouting {
    setup: Option<WebsocketSetupFingerprint>,
    model: String,
    pub(super) issued: Arc<OnceLock<String>>,
    predecessor: Option<String>,
}

impl TurnRouting {
    pub(super) fn bind(&mut self, setup: Option<WebsocketSetupFingerprint>, model: &str) {
        if setup.is_none() || self.setup != setup || self.model != model {
            *self = Self { setup, model: model.to_owned(), ..Default::default() };
        }
    }

    pub(super) fn get(&self) -> Option<&str> {
        self.issued.get().map(String::as_str).or(self.predecessor.as_deref())
    }

    /// Losing speculative dials must not populate the live once-lock.
    pub(super) fn detached(&self) -> Self {
        Self {
            setup: self.setup,
            model: self.model.clone(),
            issued: Arc::new(self.issued.as_ref().clone()),
            predecessor: self.predecessor.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct WebsocketTransportCache {
    retired: bool,
    session: Option<WebsocketSession>,
}

impl WebsocketTransportCache {
    fn publish(&mut self, websocket_session: WebsocketSession) -> bool {
        if self.retired || self.session.is_some() {
            return false;
        }
        self.session = Some(websocket_session);
        true
    }
}

/// A steer retires a socket that was carrying a request moments earlier, so its
/// route is known to connect. The replacement dial gets four times that socket's
/// own handshake, and at least this long (one retransmitted SYN plus a handshake),
/// before bounded reconnection reports a failure to its request owner.
const STEER_REDIAL_CONNECT_FLOOR: Duration = Duration::from_secs(5);
/// The bounded redial belongs to the request that follows the steer, not to a
/// later reconnect of the same session.
const STEER_REDIAL_WINDOW: Duration = Duration::from_secs(30);

pub(super) struct SteerRedial {
    pub(super) expires: Instant,
    pub(super) budget: Duration,
    pub(super) route: Option<SteerRoute>,
}

/// A routing hint is not response ancestry. Keep only the handshake metadata
/// and the identity needed to check the next request; never retain the socket.
pub(super) struct SteerRoute {
    pub(super) scope: [u8; 32],
    pub(super) setup: super::WebsocketSetupFingerprint,
    pub(super) session_id: String,
    pub(super) hint: http::HeaderValue,
    pub(super) model: String,
    pub(super) request_tier: String,
    pub(super) cache_key: String,
}

impl ModelClient {
    /// Attach before cloning, so regular and compaction sessions share the
    /// same once-only startup cut without retaining the owning Session.
    pub fn with_startup_timing(
        mut self,
        timing: Arc<codex_turn_timing::startup_timing::StartupTimingState>,
    ) -> Self {
        #[expect(
            clippy::expect_used,
            reason = "construction-only builder, before cloning"
        )]
        let state =
            Arc::get_mut(&mut self.state).expect("startup observer attached before cloning");
        state.startup_timing = Some(timing);
        self
    }

    /// Replace the provider with an in-process model. Attach before cloning.
    pub fn with_scripted_model(
        mut self,
        model: Option<Arc<dyn super::ScriptedModel>>,
    ) -> Self {
        #[expect(
            clippy::expect_used,
            reason = "construction-only builder, before cloning"
        )]
        let state = Arc::get_mut(&mut self.state).expect("scripted model attached before cloning");
        state.scripted_model = model;
        self
    }

    /// Creates a fresh turn-scoped streaming session.
    ///
    /// This constructor does not perform network I/O itself; the session opens a websocket lazily
    /// when the first stream request is issued.
    pub fn new_session(&self) -> ModelClientSession {
        let websocket_session = self.take_cached_websocket_transport();
        let mut session = self.new_speculative_session();
        session.websocket_session = websocket_session;
        session.publish_websocket_transport = true;
        session.startup_timing = self.state.startup_timing.clone();
        session
    }

    /// Creates a session whose transport may only become reusable by being adopted by a normal
    /// turn-scoped session. A losing or cancelled speculative owner must never publish on drop.
    pub fn new_speculative_session(&self) -> ModelClientSession {
        ModelClientSession {
            client: self.clone(),
            websocket_session: WebsocketSession::default(),
            publish_websocket_transport: false,
            accepted_websocket_ancestry: false,
            websocket_ancestry_auth_mode: None,
            pending_websocket_preconnect: None,
            preconnect_failure_setup: None,
            failed_websocket_setup: None,
            dispatched_account: None,
            stream_retry_source: None,
            preconnect_failure_credit: false,
            tool_history_fail_open_pending: false,
            request_entered_transport: false,
            steer_redial: None,
            dispatched_cache_scope: None,
            effective_input: None,
            effective_consumption_input: None,
            turn_timing: None,
            startup_timing: None,
            logical_sampling_request_count: 0,
            last_logical_request_counted: false,
            logical_context_hash: logical_context_hash::LogicalContextHash::default(),
            logical_input_measurements: LogicalInputMeasurementCache::default(),
            prompt_context_measurements: Arc::clone(&self.state.prompt_context_measurements),
            turn_state: TurnRouting::default(),
        }
    }

    /// Shutdown permanently revokes late turn-session cache publication.
    pub fn retire_transport_cache(&self) {
        let retired = {
            let mut cache = self.state.cached_websocket_transport.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.retired = true;
            cache.session.take()
        };
        drop(retired);
    }

    fn take_cached_websocket_transport(&self) -> WebsocketSession {
        self.state.cached_websocket_transport.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session.take().unwrap_or_default()
    }

    fn try_store_cached_websocket_transport(
        &self,
        websocket_session: WebsocketSession,
        accepted_ancestry: bool,
    ) -> bool {
        // An unfinished response still owns the socket. Its mapper cancellation
        // is asynchronous, so publishing it here can race the next turn's health
        // check and turn local cancellation into a provider failure.
        if websocket_session
            .connection
            .as_ref()
            .is_none_or(ApiWebSocketConnection::has_active_response)
        {
            return false;
        }
        let mut cache = self
            .state
            .cached_websocket_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let websocket_session = if accepted_ancestry {
            let mut websocket_session = websocket_session;
            websocket_session.cached_accepted_ancestry = true;
            websocket_session.set_connection_reused(/*connection_reused*/ false);
            websocket_session
        } else {
            websocket_session.into_transport_only()
        };
        cache.publish(websocket_session)
    }
}

impl Drop for ModelClientSession {
    fn drop(&mut self) {
        if !self.publish_websocket_transport {
            return;
        }
        // Local preparation can exit even after selecting a transport. Return
        // the prior accepted chain only if it survived until transport handoff.
        let unused_ancestry = !self.request_entered_transport
            && self.websocket_session.cached_accepted_ancestry;
        let newly_accepted_ancestry = self.accepted_websocket_ancestry
            && matches!(
                self.websocket_ancestry_auth_mode,
                Some(AuthMode::Chatgpt)
            )
            && self.dispatched_account.is_some()
            && !self.tool_history_fail_open_pending
            && self.websocket_session.setup_fingerprint.is_some()
            && self.get_last_response().is_some_and(|response| !response.response_id.is_empty());
        let websocket_session = std::mem::take(&mut self.websocket_session);
        self.client.try_store_cached_websocket_transport(
            websocket_session,
            unused_ancestry || newly_accepted_ancestry,
        );
    }
}

impl ModelClientSession {
    /// A session for a request that overlaps this one's. It keeps the sticky
    /// route, so the provider can reuse the cached prompt prefix, but opens its
    /// own connection and never publishes it.
    pub fn new_session_beside(&self) -> ModelClientSession {
        let mut session = self.client.new_speculative_session();
        session.turn_state = self.turn_state.detached();
        session
    }

    /// Replays and missing receipts cannot qualify a warm or cold decision.
    pub fn cache_warmth(&mut self) -> Option<bool> {
        match self.current_cache_forecast() {
            super::CacheForecast::Warm => Some(true),
            super::CacheForecast::Cold => Some(false),
            super::CacheForecast::Replay | super::CacheForecast::Unknown => None,
        }
    }

    fn current_cache_forecast(&mut self) -> super::CacheForecast {
        let Some(last) = self.get_last_response() else { return super::CacheForecast::Unknown };
        let socket = &self.websocket_session;
        let state = self.prompt_context_measurements.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.latest_cache_comparison.as_ref().is_some_and(|(_, id)| *id == last.response_id) {
            return super::CacheForecast::Unknown;
        }
        let Some(receipt) = &state.last_cache_receipt else { return super::CacheForecast::Unknown };
        receipt.forecast(socket.diagnostic_connection_id.as_ref() == Some(&receipt.connection)
            && socket.connection.as_ref().is_some_and(|c| c.closure_reason().is_none())
            && !websocket_connection_expiring(socket.connected_at, Instant::now())
            && socket.last_request.is_some()
            && (socket.last_request_history.is_some() || socket.pending_history.is_some()))
    }

    /// The turn accepted its final reply. The next turn may inherit completed
    /// ancestry only after the normal socket, request, and exact-prefix checks.
    /// The sticky routing token remains in this turn's session.
    pub fn mark_accepted_websocket_ancestry(&mut self) {
        self.accepted_websocket_ancestry = true;
    }

    pub fn revoke_cache_publication(&mut self) {
        self.publish_websocket_transport = false;
    }

    pub fn set_turn_timing(&mut self, turn_timing: Arc<TurnTimingState>) {
        self.turn_timing = Some(turn_timing);
    }

    pub fn dispatched_account(&self) -> Option<&crate::account_identity::AccountChangeIdentity> {
        self.dispatched_account.as_ref()
    }

    /// Consume the identity associated with the immediately returned stream open.
    /// For a stream error, the caller must bind this to that stream's result.
    pub fn take_stream_retry_source(&mut self) -> Option<ResponseAttemptIdentity> {
        self.stream_retry_source.take()
    }

    pub fn set_startup_timing(
        &mut self,
        timing: Arc<codex_turn_timing::startup_timing::StartupTimingState>,
    ) {
        self.startup_timing = Some(timing);
    }

    pub(super) fn release_observation(&mut self, reason: &'static str, cause: &'static str) {
        let socket = &mut self.websocket_session;
        let Some(observation) = socket.startup_observation.take() else { return };
        let (idle_ms, responses) = {
            let state = self.prompt_context_measurements.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.last_cache_receipt.as_ref()
                .filter(|r| socket.diagnostic_connection_id.as_ref() == Some(&r.connection))
                .map_or((None, None), |r| (u64::try_from(r.completed.elapsed().as_millis()).ok(), Some(r.responses)))
        };
        observation.release_with_facts(reason, codex_turn_timing::startup_timing::ReleaseFacts {
            cause,
            age_ms: socket.connected_at.and_then(|at| u64::try_from(at.elapsed().as_millis()).ok()),
            idle_ms,
            observed_responses: responses,
        });
    }

    pub(super) fn reset_websocket_session(&mut self) {
        self.reset_websocket_session_with_cause("client_reset");
    }

    fn reset_websocket_session_with_cause(&mut self, fallback: &'static str) {
        self.steer_redial = None;
        self.dispatched_cache_scope = None;
        let cause = self.websocket_session.connection.as_ref()
            .and_then(|conn| conn.closure_reason()).unwrap_or(fallback);
        self.release_observation("connection_reset", cause);
        self.websocket_session.connection = None;
        self.websocket_session.diagnostic_connection_id = None;
        self.websocket_session.preconnected_timing = None;
        self.websocket_session.adopted_startup_dial = false;
        self.websocket_session.connected_at = None;
        self.websocket_session.dial_duration = None;
        self.websocket_session.routing_hint = None;
        self.websocket_session.transport_session_id = None;
        self.websocket_session.setup_fingerprint = None;
        self.invalidate_incremental_history_for_transport("websocket reset");
        self.websocket_session
            .set_connection_reused(/*connection_reused*/ false);
    }

    /// Preserve completed ancestry if steering superseded local preparation.
    /// After transport handoff, the socket may still be draining the abandoned
    /// response and must not be reused or counted as a provider failure.
    pub fn interrupt_response_for_steering(&mut self) -> bool {
        if !self.request_entered_transport {
            return false;
        }
        let socket = &self.websocket_session;
        let redial = socket.connection.as_ref().and(socket.dial_duration).map(|dial| {
            // Cancellation during stream-open may still see the previous
            // request. Only dispatch publishes the current scope on handoff.
            let route = self.dispatched_cache_scope.and_then(|scope| {
                let request = socket.last_request.as_ref()?;
                if socket.cached_accepted_ancestry {
                    return None;
                }
                Some(SteerRoute {
                    scope,
                    setup: socket.setup_fingerprint?,
                    session_id: socket.transport_session_id.clone()?,
                    hint: socket.routing_hint.clone()?,
                    model: request.model.clone(),
                    request_tier: request.service_tier.clone()?,
                    cache_key: request.prompt_cache_key.clone()?,
                })
            });
            SteerRedial {
                expires: Instant::now() + STEER_REDIAL_WINDOW,
                budget: dial.saturating_mul(4).max(STEER_REDIAL_CONNECT_FLOOR),
                route,
            }
        });
        self.reset_websocket_session_with_cause("user_steering");
        self.steer_redial = redial;
        true
    }

    /// Retires a rejected or closed websocket so recovery reconnects without
    /// abandoning WebSockets for the session.
    ///
    /// The sticky turn-state token is dropped so it cannot route the next
    /// request back to the backend that rejected it or closed the stream.
    pub fn replace_websocket_for_recovery(&mut self) {
        self.reset_websocket_session();
        self.pending_websocket_preconnect = None;
        self.preconnect_failure_setup = None;
        self.turn_state = TurnRouting::default();
    }

    /// A missing predecessor invalidates response history, not the turn's route.
    /// Replay the routing token only if the next WebSocket uses the same setup and model.
    pub fn replace_websocket_after_predecessor_eviction(&mut self) {
        let affinity = self
            .websocket_session
            .setup_fingerprint
            .zip(self.websocket_session.last_request.as_ref())
            .filter(|(setup, request)| {
                self.turn_state.setup == Some(*setup) && self.turn_state.model == request.model
            })
            .and_then(|(setup, request)| {
                Some(TurnRouting {
                    setup: Some(setup),
                    model: request.model.clone(),
                    predecessor: Some(self.turn_state.get()?.to_owned()),
                    ..Default::default()
                })
            });
        self.replace_websocket_for_recovery();
        if let Some(affinity) = affinity {
            self.turn_state = affinity;
        }
    }
}
