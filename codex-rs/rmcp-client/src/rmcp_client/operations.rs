//! Running one service operation with its reconnect rule.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use rmcp::model::ClientRequest;
use rmcp::model::InputRequiredResult;
use rmcp::model::InputResponses;
use rmcp::model::PingRequest;
use rmcp::model::RequestMetaObject;
use rmcp::model::ServerResult;
use rmcp::service;
use tokio::sync::watch;
use tokio::time;

use super::ClientOperationError;
use super::RmcpClient;
use super::RunningClientService;
use crate::elicitation_timing::active_time_timeout;
pub(crate) use liveness::SessionLiveness;
use cancellation::OperationCancellationGuard;
use cancellation::OperationRequestTracker;
use liveness::CONFIRMING_PINGS;
use liveness::LIVENESS_PROBE_MAX;
use liveness::LivenessProbeOutcome;

mod cancellation;
mod liveness;
mod requests;

#[derive(Clone, Copy)]
enum ServiceOperation {
    ListPage(&'static str),
    ReadResource,
    CallTool,
}

impl ServiceOperation {
    fn timeout(self, duration: Duration, dispatch_started: bool) -> ClientOperationError {
        let (label, completion_unknown) = match self {
            Self::ListPage(method) => (method, false),
            Self::ReadResource => ("resources/read", false),
            Self::CallTool => ("tools/call", dispatch_started),
        };
        ClientOperationError::Timeout {
            label: label.to_string(),
            duration,
            completion_unknown,
        }
    }
}

async fn send_tracked_request(
    service: Arc<RunningClientService>,
    tracker: OperationRequestTracker,
    request: ClientRequest,
    options: rmcp::service::PeerRequestOptions,
) -> std::result::Result<ServerResult, rmcp::service::ServiceError> {
    send_tracked_request_observed(service, tracker, request, options, None, None, None).await
}

async fn send_tracked_request_observed(
    service: Arc<RunningClientService>,
    tracker: OperationRequestTracker,
    request: ClientRequest,
    options: rmcp::service::PeerRequestOptions,
    attempted: Option<&AtomicBool>,
    allow_dispatch: Option<&(dyn Fn() -> bool + Sync)>,
    on_dispatch: Option<&(dyn Fn() + Sync)>,
) -> std::result::Result<ServerResult, rmcp::service::ServiceError> {
    let item_token = options
        .meta
        .as_ref()
        .and_then(RequestMetaObject::get_progress_token)
        .filter(|token| matches!(
            &token.0,
            rmcp::model::NumberOrString::String(value)
                if codex_protocol::mcp::decode_tool_call_progress_token(value).is_some()
        ));
    let routes = service.service().progress_routes();
    let registration = match item_token {
        Some(_) => Some(routes.registration.lock().await),
        None => None,
    };
    if allow_dispatch.is_some_and(|admit| !admit()) {
        return Err(rmcp::service::ServiceError::Cancelled {
            reason: Some("MCP dispatch permission revoked".to_string()),
        });
    }
    let _pause_registration = tracker.register_pause();
    // A transport error or future drop from here does not prove no send.
    tracker.dispatch_started.store(true, Ordering::Release);
    if let Some(attempted) = attempted {
        attempted.store(true, Ordering::Release);
    }
    if let Some(on_dispatch) = on_dispatch {
        on_dispatch();
    }
    let handle = service
        .peer()
        .send_request_with_option(request, options)
        .await?;
    let _progress_route = item_token
        .map(|token| routes.register(handle.progress_token.clone(), token, tracker.pause_state.clone()));
    drop(registration);
    let id = handle.id.clone();
    tracker.register(service, id.clone());
    let response = handle.await_response().await;
    if tracker.pause_registry.is_some()
        && matches!(&response, Err(rmcp::service::ServiceError::Timeout { .. }))
    {
        tracker.mark_pending_timeout();
    }
    tracker.clear(&id);
    response
}

async fn prepare_tracked_input_round(
    service: &RunningClientService,
    tracker: &OperationRequestTracker,
    result: InputRequiredResult,
    state_only_rounds: &mut usize,
) -> std::result::Result<(Option<InputResponses>, Option<String>), service::ServiceError> {
    // A local MRTR elicitation may wait for the user even when there is
    // no pending wire request. Use the same active-time accounting.
    let _pause_registration = tracker.register_pause();
    service
        .prepare_input_required_retry(result, state_only_rounds)
        .await
}

impl RmcpClient {
    /// Share a hard-bounded probe among observers of the same suspect session
    /// epoch. Elicitation cannot pause a ping, which never needs user input.
    async fn confirm_liveness_after_timeout(
        &self,
        call_timeout: Option<Duration>,
    ) -> Result<()> {
        let service = self.service().await?;
        let liveness = Arc::clone(service.service().liveness());
        let mut observation = {
            let mut state = liveness
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.suspect {
                return Ok(());
            }
            if let Some(observation) = &state.probe {
                observation.clone()
            } else {
                let (sender, observation) = watch::channel(None);
                state.probe = Some(observation.clone());
                let epoch = state.epoch;
                let liveness = Arc::clone(&liveness);
                tokio::spawn(async move {
                    // False once a newer timeout owns the state.
                    let record = |update: fn(&mut SessionLiveness)| {
                        let mut state = liveness
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let is_current = state.epoch == epoch;
                        if is_current {
                            update(&mut state);
                        }
                        is_current
                    };
                    let outcome = Self::run_liveness_probe(Arc::clone(&service)).await;
                    let is_responsive = matches!(outcome, LivenessProbeOutcome::Responsive);
                    let is_current = record(if is_responsive {
                        |state| {
                            state.probe = None;
                            state.mark_responsive();
                        }
                    } else {
                        |state| state.probe = None
                    });
                    sender.send_replace(Some(outcome));
                    if is_responsive || !is_current {
                        return;
                    }
                    for _ in 0..CONFIRMING_PINGS {
                        if let LivenessProbeOutcome::Responsive =
                            Self::run_liveness_probe(Arc::clone(&service)).await
                        {
                            record(SessionLiveness::mark_responsive);
                            return;
                        }
                    }
                    record(|state| state.is_silent = true);
                });
                observation
            }
        };
        let probe = call_timeout.map_or(LIVENESS_PROBE_MAX, |timeout| {
            (timeout / 4).min(LIVENESS_PROBE_MAX)
        });
        let outcome = time::timeout(probe, async {
            loop {
                if let Some(outcome) = *observation.borrow_and_update() {
                    return outcome;
                }
                if observation.changed().await.is_err() {
                    return LivenessProbeOutcome::Failed;
                }
            }
        })
        .await;
        match outcome {
            Ok(LivenessProbeOutcome::Responsive) => Ok(()),
            Ok(LivenessProbeOutcome::Failed) => Err(ClientOperationError::LivenessProbeFailed.into()),
            Ok(LivenessProbeOutcome::TimedOut) | Err(_) => {
                Err(ClientOperationError::Unresponsive { probe }.into())
            }
        }
    }

    async fn run_liveness_probe(service: Arc<RunningClientService>) -> LivenessProbeOutcome {
        let tracker = OperationRequestTracker::new(None);
        let mut cancel = OperationCancellationGuard::new(tracker.clone());
        let ping = send_tracked_request(
            service,
            tracker,
            ClientRequest::PingRequest(PingRequest {
                method: Default::default(),
                extensions: Default::default(),
            }),
            rmcp::service::PeerRequestOptions::no_options(),
        );
        match time::timeout(LIVENESS_PROBE_MAX, ping).await {
            Ok(result) => {
                cancel.disarm();
                match result {
                    Ok(_) | Err(rmcp::service::ServiceError::McpError(_)) => {
                        LivenessProbeOutcome::Responsive
                    }
                    Err(rmcp::service::ServiceError::Timeout { .. }) => LivenessProbeOutcome::TimedOut,
                    Err(_) => LivenessProbeOutcome::Failed,
                }
            }
            Err(_) => LivenessProbeOutcome::TimedOut,
        }
    }

    async fn run_service_operation<T, F, Fut>(
        &self,
        kind: ServiceOperation,
        timeout: Option<Duration>,
        operation: F,
    ) -> Result<T>
    where
        F: FnOnce(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        self.run_service_operation_with_timing(kind, timeout, operation)
            .await
            .map(|(result, _)| result)
    }

    async fn run_service_operation_with_timing<T, F, Fut>(
        &self,
        kind: ServiceOperation,
        timeout: Option<Duration>,
        operation: F,
    ) -> Result<(T, Duration)>
    where
        F: FnOnce(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let tracker = OperationRequestTracker::new(Some(self.elicitation_pause_state.clone()));
        let started = tracker.pause_state.active_time();
        let mut cancellation_guard = OperationCancellationGuard::new(tracker.clone());
        let operation_future =
            self.run_tracked_service_operation(tracker.clone(), operation);
        let result = match timeout {
            Some(duration) => match active_time_timeout(
                duration,
                &tracker.pause_state,
                operation_future,
            )
            .await
            {
                Ok(result) => result,
                Err(()) => {
                    tracker.mark_pending_timeout();
                    let dispatch_started = tracker.dispatch_started.load(Ordering::Acquire);
                    let tracker = tracker.clone();
                    tokio::spawn(async move {
                        tracker.cancel_current("request timeout").await;
                    });
                    Err(kind.timeout(duration, dispatch_started).into())
                }
            },
            None => operation_future.await,
        };
        cancellation_guard.disarm();
        let active_time = tracker.pause_state.active_time().saturating_sub(started);
        result.map(|result| (result, active_time))
    }

    async fn run_tracked_service_operation<T, F, Fut>(
        &self,
        tracker: OperationRequestTracker,
        operation: F,
    ) -> Result<T>
    where
        F: FnOnce(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let service = self.service().await?;
        Ok(operation(service, tracker).await.map_err(ClientOperationError::from)?)
    }
}
