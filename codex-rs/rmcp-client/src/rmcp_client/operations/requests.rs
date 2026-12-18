use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use futures::FutureExt;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResponse;
use rmcp::model::CallToolResult;
use rmcp::model::ClientNotification;
use rmcp::model::ClientRequest;
use rmcp::model::CustomNotification;
use rmcp::model::CustomRequest;
use rmcp::model::DEFAULT_MRTR_MAX_ROUNDS;
use rmcp::model::Extensions;
use rmcp::model::ListResourceTemplatesRequest;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesRequest;
use rmcp::model::ListResourcesResult;
use rmcp::model::ListToolsRequest;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ProtocolVersion;
use rmcp::model::ReadResourceRequest;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestMetaObject;
use rmcp::model::ServerResult;
use rmcp::service;
use serde_json::Value;
use tokio::time;
use tokio::time::Instant;

use super::OperationRequestTracker;
use super::prepare_tracked_input_round;
use super::send_tracked_request;
use super::send_tracked_request_observed;
use crate::rmcp_client::ClientOperationError;
use crate::rmcp_client::RmcpClient;
use crate::rmcp_client::RunningClientService;
use crate::rmcp_client::ToolCallObservation;
use crate::rmcp_client::is_timeout_error;
use crate::rmcp_client::operation_service_error;

/// Only a pending SDK request (not pre-dispatch waits) is evidence of a timeout.
struct WallTimeoutGuard<'a> {
    expired: &'a AtomicBool,
    tracker: OperationRequestTracker,
}

impl Drop for WallTimeoutGuard<'_> {
    fn drop(&mut self) {
        if self.expired.load(Ordering::Relaxed) {
            self.tracker.mark_pending_timeout();
        }
    }
}

fn supports_input_rounds(service: &RunningClientService) -> bool {
    service
        .peer()
        .peer_info()
        .is_some_and(|info| info.protocol_version >= ProtocolVersion::V_2026_07_28)
}

impl RmcpClient {
    /// Reports active time so paged discovery can share one timeout budget.
    pub async fn list_tools_with_timing(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<(ListToolsResult, Duration)> {
        self.run_service_operation_with_timing(
            "tools/list",
            timeout,
            move |service, tracker| {
                let request = params
                    .clone()
                    .map(ListToolsRequest::with_param)
                    .unwrap_or_default();
                async move {
                    match send_tracked_request(
                        service,
                        tracker,
                        ClientRequest::ListToolsRequest(request),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await?
                    {
                        ServerResult::ListToolsResult(result) => Ok(result),
                        _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                    }
                }
                .boxed()
            },
        )
        .await
    }

    pub async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourcesResult> {
        let result = self
            .run_service_operation_with_timing("resources/list", timeout, move |service, tracker| {
                let request = params
                    .clone()
                    .map(ListResourcesRequest::with_param)
                    .unwrap_or_default();
                async move {
                    match send_tracked_request(
                        service,
                        tracker,
                        ClientRequest::ListResourcesRequest(request),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await?
                    {
                        ServerResult::ListResourcesResult(result) => Ok(result),
                        _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                    }
                }
                .boxed()
            })
            .await;
        result.map(|(page, _)| page)
    }

    pub async fn list_resource_templates(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourceTemplatesResult> {
        let result = self
            .run_service_operation_with_timing(
                "resources/templates/list",
                timeout,
                move |service, tracker| {
                    let request = params
                        .clone()
                        .map(ListResourceTemplatesRequest::with_param)
                        .unwrap_or_default();
                    async move {
                        match send_tracked_request(
                            service,
                            tracker,
                            ClientRequest::ListResourceTemplatesRequest(request),
                            rmcp::service::PeerRequestOptions::no_options(),
                        )
                        .await?
                        {
                            ServerResult::ListResourceTemplatesResult(result) => Ok(result),
                            _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                        }
                    }
                    .boxed()
                },
            )
            .await;
        result.map(|(page, _)| page)
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        timeout: Option<Duration>,
    ) -> Result<ReadResourceResult> {
        self.run_service_operation("resources/read", timeout, move |service, tracker| {
            let mut params = params.clone();
            async move {
                let mut state_only_rounds = 0;
                for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
                    let result = send_tracked_request(
                        service.clone(),
                        tracker.clone(),
                        ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params.clone())),
                        service::PeerRequestOptions::no_options(),
                    )
                    .await?;
                    match result {
                        ServerResult::ReadResourceResult(result) => return Ok(result),
                        ServerResult::InputRequiredResult(result)
                            if supports_input_rounds(&service) =>
                        {
                            if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
                                break;
                            }
                            (params.input_responses, params.request_state) =
                                prepare_tracked_input_round(
                                    &service,
                                    &tracker,
                                    result,
                                    &mut state_only_rounds,
                                )
                                .await?;
                        }
                        _ => return Err(service::ServiceError::UnexpectedResponse),
                    }
                }
                Err(service::ServiceError::InputRequiredRoundsExceeded {
                    max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
                })
            }
            .boxed()
        })
        .await
    }

    pub async fn call_tool(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<CallToolResult> {
        self.call_tool_observed(name, arguments, meta, timeout, ToolCallObservation::default()).await
    }

    /// Report conservative dispatch admission and preserve cancellation custody.
    pub async fn call_tool_observed(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
        observation: ToolCallObservation<'_>,
    ) -> Result<CallToolResult> {
        let setup_started = Instant::now();
        let arguments = match arguments {
            Some(Value::Object(map)) => Some(map),
            Some(other) => {
                return Err(anyhow!(
                    "MCP tool arguments must be a JSON object, got {}",
                    json_type(&other),
                ));
            }
            None => None,
        };
        let meta = match meta {
            Some(Value::Object(map)) => Some(RequestMetaObject::from(map)),
            Some(other) => {
                return Err(anyhow!(
                    "MCP tool request _meta must be a JSON object, got {}",
                    json_type(&other),
                ));
            }
            None => None,
        };
        // The public timeout covers noninteractive setup and the shared
        // liveness probe. Only elicitation during the request pauses it.
        let setup = self.confirm_liveness_after_timeout(timeout);
        if let Some(duration) = timeout {
            let remaining = duration.saturating_sub(setup_started.elapsed());
            if remaining.is_zero() {
                return Err(Self::tool_setup_timeout(duration));
            }
            time::timeout(remaining, setup)
                .await
                .map_err(|_| Self::tool_setup_timeout(duration))??;
        } else {
            setup.await?;
        }
        let active_timeout = timeout.map(|duration| duration.saturating_sub(setup_started.elapsed()));
        let mut rmcp_params = CallToolRequestParams::new(name);
        rmcp_params.arguments = arguments;
        let attempted = AtomicBool::new(false);
        let attempted = observation.dispatch_started.unwrap_or(&attempted);
        let preparing_continuation = AtomicBool::new(false);
        let in_continuation = &preparing_continuation;
        let result = self
            .run_service_operation_with_timing(
                "tools/call",
                active_timeout,
                move |service, tracker| {
                    let mut rmcp_params = rmcp_params.clone();
                    let meta = meta.clone();
                    async move {
                        let _wall_guard =
                            observation.wall_timed_out.map(|expired| WallTimeoutGuard {
                                expired,
                                tracker: tracker.clone(),
                            });
                        let mut state_only_rounds = 0;
                        for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
                            let mut options = service::PeerRequestOptions::no_options();
                            options.meta = meta.clone();
                            let result = send_tracked_request_observed(
                                service.clone(),
                                tracker.clone(),
                                ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                                    rmcp_params.clone(),
                                )),
                                options,
                                Some(attempted),
                                if round == 0 { observation.on_dispatch } else { None },
                            )
                            .await?;
                            match CallToolResponse::try_from(result)? {
                                CallToolResponse::Complete(result) => return Ok(result),
                                CallToolResponse::InputRequired(result)
                                    if supports_input_rounds(&service) =>
                                {
                                    in_continuation.store(true, Ordering::Release);
                                    if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
                                        break;
                                    }
                                    (rmcp_params.input_responses, rmcp_params.request_state) =
                                        prepare_tracked_input_round(
                                            &service,
                                            &tracker,
                                            result,
                                            &mut state_only_rounds,
                                        )
                                        .await?;
                                    in_continuation.store(false, Ordering::Release);
                                }
                                // This client does not advertise the Tasks extension.
                                _ => return Err(service::ServiceError::UnexpectedResponse),
                            }
                        }
                        Err(service::ServiceError::InputRequiredRoundsExceeded {
                            max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
                        })
                    }
                    .boxed()
                },
            )
            .await;
        result.map(|(result, _)| result).map_err(|source| {
            // A reply of the wrong type (including an undeclared task or
            // continuation) is not a completion receipt. Keep this call owned
            // and do not treat the unexpected response as safe to resubmit.
            let received_terminal_error = !preparing_continuation.load(Ordering::Acquire)
                && matches!(
                    operation_service_error(&source),
                    Some(rmcp::service::ServiceError::McpError(_))
                );
            if attempted.load(Ordering::Acquire) && !received_terminal_error && !is_timeout_error(&source) {
                ClientOperationError::CompletionUnknown { source }.into()
            } else {
                source
            }
        })
    }

    fn tool_setup_timeout(duration: Duration) -> anyhow::Error {
        ClientOperationError::Timeout {
            label: "MCP tools/call setup; no call was sent".to_owned(),
            duration,
            completion_unknown: false,
        }
        .into()
    }

    pub async fn send_custom_notification(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<()> {
        self.run_service_operation(
            "notifications/custom",
            /*timeout*/ None,
            move |service, _tracker| {
                let params = params.clone();
                async move {
                    service
                        .send_notification(ClientNotification::CustomNotification(
                            CustomNotification {
                                method: method.to_string(),
                                params,
                                extensions: Extensions::new(),
                            },
                        ))
                        .await
                }
                .boxed()
            },
        )
        .await
    }

    pub async fn send_custom_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<ServerResult> {
        self.run_service_operation(
            "requests/custom",
            /*timeout*/ None,
            move |service, tracker| {
                let params = params.clone();
                async move {
                    send_tracked_request(
                        service,
                        tracker,
                        ClientRequest::CustomRequest(CustomRequest::new(method, params)),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await
                }
                .boxed()
            },
        )
        .await
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
