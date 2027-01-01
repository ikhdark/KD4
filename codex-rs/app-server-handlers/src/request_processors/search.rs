use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use crate::connection_rpc_gate::ConnectionRpcGate;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::fuzzy_file_search::FuzzyFileSearchSession;
use crate::fuzzy_file_search::start_fuzzy_file_search_session;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;
use codex_app_server_protocol_types::FuzzyFileSearchSessionStartParams;
use codex_app_server_protocol_types::FuzzyFileSearchSessionStartResponse;
use codex_app_server_protocol_types::FuzzyFileSearchSessionStopParams;
use codex_app_server_protocol_types::FuzzyFileSearchSessionStopResponse;
use codex_app_server_protocol_types::FuzzyFileSearchSessionUpdateParams;
use codex_app_server_protocol_types::FuzzyFileSearchSessionUpdateResponse;
use codex_app_server_protocol_types::JSONRPCErrorError;
use tokio::sync::Mutex;

// Each live session owns search workers and a file index until it is stopped
// or its connection closes, so the registry is bounded like fs/watch.
const FUZZY_SESSIONS_PER_CONNECTION: usize = 32;
const FUZZY_SESSIONS_PER_SERVER: usize = 256;

#[derive(Clone)]
pub(crate) struct SearchRequestProcessor {
    outgoing: Arc<OutgoingMessageSender>,
    // Sessions are owned by the connection that started them, like fs watches.
    fuzzy_search_sessions: Arc<Mutex<LiveSessions>>,
}

type LiveSessions = HashMap<(ConnectionId, String), LiveSession>;

struct LiveSession {
    session: FuzzyFileSearchSession,
    used_at: Instant,
}

fn least_recently_used(
    sessions: &LiveSessions,
    may_go: impl Fn(ConnectionId) -> bool,
) -> Option<(ConnectionId, String)> {
    sessions
        .iter()
        .filter(|((owner, _), _)| may_go(*owner))
        .min_by_key(|(_, live)| live.used_at)
        .map(|(key, _)| key.clone())
}

impl SearchRequestProcessor {
    pub(crate) fn new(outgoing: Arc<OutgoingMessageSender>) -> Self {
        Self {
            outgoing,
            fuzzy_search_sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn fuzzy_file_search_session_start_response(
        &self,
        connection_id: ConnectionId,
        params: FuzzyFileSearchSessionStartParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<FuzzyFileSearchSessionStartResponse, JSONRPCErrorError> {
        let FuzzyFileSearchSessionStartParams { session_id, roots } = params;
        if session_id.is_empty() {
            return Err(invalid_request("sessionId must not be empty"));
        }

        let key = (connection_id, session_id.clone());
        let mut sessions = self.fuzzy_search_sessions.lock().await;
        // Replacing a live session keeps the count; only a new key is admitted
        // against the same per-connection and per-server bounds as fs/watch.
        let replaces_live_session = sessions.contains_key(&key);
        let owned = sessions.keys().filter(|(owner, _)| *owner == connection_id).count();
        let crowded_out = if replaces_live_session {
            None
        } else if owned >= FUZZY_SESSIONS_PER_CONNECTION {
            // A forgotten session of this client gives way to the one it asks for now.
            least_recently_used(&sessions, |owner| owner == connection_id)
        } else if sessions.len() >= FUZZY_SESSIONS_PER_SERVER {
            least_recently_used(&sessions, |_| true)
        } else {
            None
        };

        let session = start_fuzzy_file_search_session(
            connection_id,
            session_id,
            roots,
            self.outgoing.clone(),
            replaces_live_session,
        )
        .map_err(|err| {
            internal_error(format!("failed to start fuzzy file search session: {err}"))
        })?;
        // Commit under the connection close fence so a session cannot be
        // registered after `connection_closed` has already swept this owner.
        rpc_gate
            .try_commit(|| {
                if let Some(crowded_out) = crowded_out {
                    sessions.remove(&crowded_out);
                }
                sessions.insert(key, LiveSession { session, used_at: Instant::now() });
            })
            .ok_or_else(|| invalid_request("connection is closed"))?;
        Ok(FuzzyFileSearchSessionStartResponse {})
    }

    pub(crate) async fn fuzzy_file_search_session_update_response(
        &self,
        connection_id: ConnectionId,
        params: FuzzyFileSearchSessionUpdateParams,
    ) -> Result<FuzzyFileSearchSessionUpdateResponse, JSONRPCErrorError> {
        let FuzzyFileSearchSessionUpdateParams {
            session_id,
            query,
            query_id,
        } = params;
        let found = {
            let mut sessions = self.fuzzy_search_sessions.lock().await;
            if let Some(live) = sessions.get_mut(&(connection_id, session_id.clone())) {
                live.used_at = Instant::now();
                live.session.update_query(query, query_id);
                true
            } else {
                false
            }
        };
        if !found {
            return Err(invalid_request(format!(
                "fuzzy file search session not found: {session_id}"
            )));
        }

        Ok(FuzzyFileSearchSessionUpdateResponse {})
    }

    pub(crate) async fn fuzzy_file_search_session_stop(
        &self,
        connection_id: ConnectionId,
        params: FuzzyFileSearchSessionStopParams,
    ) -> Result<FuzzyFileSearchSessionStopResponse, JSONRPCErrorError> {
        let FuzzyFileSearchSessionStopParams { session_id } = params;
        self.fuzzy_search_sessions
            .lock()
            .await
            .remove(&(connection_id, session_id));

        Ok(FuzzyFileSearchSessionStopResponse {})
    }

    /// Stops every session the closed connection left running; each session
    /// otherwise keeps its search workers and file index for the server lifetime.
    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        self.fuzzy_search_sessions
            .lock()
            .await
            .retain(|(owner, _), _| *owner != connection_id);
    }
}
