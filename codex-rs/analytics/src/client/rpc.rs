//! Translate app-server RPC traffic into analytics facts.

use super::AnalyticsEventsClient;
use super::AnalyticsEventsQueue;
use crate::accepted_lines::accepted_line_counts_from_unified_diff;
use crate::events::AppServerRpcTransport;
use crate::events::current_runtime_metadata;
use crate::facts::AnalyticsFact;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::AnalyticsNotification;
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
use codex_protocol::request_permissions::RequestPermissionsResponse;

impl AnalyticsEventsClient {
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
                timing: completed.timing.as_ref().or(completed.turn.timing.as_ref()).cloned().map(Box::new),
                timing_completed_at_ms: [&completed.timing, &completed.turn.timing]
                    .into_iter().filter_map(Option::as_ref)
                    .find_map(|timing| timing.completed_at_unix_ms.filter(|ms| *ms >= 0)),
            },
            ServerNotification::TurnDiffUpdated(updated) => AnalyticsNotification::TurnDiffUpdated {
                thread_id: updated.thread_id.clone(),
                turn_id: updated.turn_id.clone(),
                counts: accepted_line_counts_from_unified_diff(&updated.diff),
            },
            notification => AnalyticsNotification::Protocol(Box::new(notification.clone())),
        };
        permit.send(AnalyticsFact::Notification(Box::new(notification)));
    }
}
