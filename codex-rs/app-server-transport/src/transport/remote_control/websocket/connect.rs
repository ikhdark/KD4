mod enrollment;

use self::enrollment::clear_remote_control_server_token_if_matches;
use self::enrollment::prepare_remote_control_enrollment;
use self::enrollment::replace_remote_control_enrollment_if_matches;
use super::LOG_TARGET;
use super::REMOTE_CONTROL_PROTOCOL_VERSION;
use super::RemoteControlAuthContext;
use super::RemoteControlConnectOptions;
use super::RemoteControlStatusPublisher;
use super::RemoteControlWebsocket;
use super::next_reconnect_delay;
use super::observe_socket;
use super::wait_for_policy_change;
use super::websocket_error_class;
use crate::transport::remote_control::CurrentRemoteControlEnrollment;
use crate::transport::remote_control::REMOTE_CONTROL_INSTALLATION_ID_HEADER;
use crate::transport::remote_control::diagnostic_remote_control_url;
use crate::transport::remote_control::protocol::RemoteControlTarget;
use crate::transport::remote_control::protocol::remote_control_user_agent;
use crate::transport::remote_control::same_remote_control_enrollment;
use crate::transport::remote_control::auth::RemoteControlConnectionAuth;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use crate::transport::remote_control::enroll::format_headers;
use crate::transport::remote_control::enroll::describe_remote_control_error_body;
use crate::transport::remote_control::enroll::response_reports_missing_remote_app_server;
use http::HeaderValue;
use base64::Engine;
use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use codex_login::default_client::default_headers;
use codex_state::StateRuntime;
use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use std::fmt::Write as _;
use std::io;
use std::io::ErrorKind;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;
use enrollment::ENROLLMENT_MISSING;

const REMOTE_CONTROL_SUBSCRIBE_CURSOR_HEADER: &str = "x-codex-subscribe-cursor";

const REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(1);

const REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

#[derive(Default)]
pub(super) struct ConnectorPreparation {
    ready: Option<WebSocketConnector>,
    task: Option<tokio::task::JoinHandle<io::Result<WebSocketConnector>>>,
}

struct RemoteControlEnrollmentAuthContext<'a, 'b> {
    auth: &'a RemoteControlConnectionAuth,
    recovery: &'a mut RemoteControlAuthContext<'b>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ConnectCancellation {
    Shutdown,
    StateChannelClosed,
    Disabled,
    EnrollmentSelectionChanged,
}

pub(super) enum ConnectOutcome {
    Connected(Box<WebSocketConnection>, Option<uuid::Uuid>),
    Disabled,
    Shutdown,
}

#[derive(Debug)]
struct RemoteControlStateRepaired(String);

impl std::fmt::Display for RemoteControlStateRepaired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RemoteControlStateRepaired {}

fn state_repaired_error(message: String) -> io::Error {
    io::Error::other(RemoteControlStateRepaired(message))
}

fn state_was_repaired(err: &io::Error) -> bool {
    matches!(err.get_ref(), Some(err) if err.is::<RemoteControlStateRepaired>())
}

fn take_repaired_retry(err: &io::Error, available: &mut bool) -> bool {
    if *available && state_was_repaired(err) {
        *available = false;
        return true;
    }
    false
}

impl RemoteControlWebsocket {
    pub(super) async fn connect(
        &mut self,
        shutdown_token: &CancellationToken,
        app_server_client_name: Option<&str>,
    ) -> ConnectOutcome {
        self.status_publisher
            .publish_status(RemoteControlConnectionStatus::Connecting);
        let remote_control_target = match self.remote_control_target.as_ref() {
            Some(remote_control_target) => remote_control_target.clone(),
            None => match super::super::protocol::normalize_remote_control_url(&self.remote_control_url) {
                Ok(remote_control_target) => {
                    self.remote_control_target = Some(remote_control_target.clone());
                    remote_control_target
                }
                Err(err) => {
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Errored);
                    warn!(target: LOG_TARGET, "remote control is enabled but the URL is invalid: {err}");
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return ConnectOutcome::Shutdown,
                        changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            return ConnectOutcome::Disabled;
                        }
                    }
                }
            },
        };

        let mut repaired_retry_available = true;
        loop {
            // Mark the decision seen before this attempt checks it, so a decision recorded later
            // wakes an attempt held for managed requirements.
            self.policy_rx.mark_unchanged();
            let subscribe_cursor = self.state.lock().await.subscribe_cursor.clone();
            let enrollment = self.current_enrollment.snapshot();
            info!(target: LOG_TARGET,
                websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                reconnect_attempt = self.reconnect_attempt.saturating_add(1),
                has_enrollment = enrollment.is_some(),
                server_id = ?enrollment.as_ref().map(|enrollment| enrollment.server_id.as_str()),
                environment_id = ?enrollment.as_ref().map(|enrollment| enrollment.environment_id.as_str()),
                subscribe_cursor_present = subscribe_cursor.is_some(),
                app_server_client_name = ?app_server_client_name,
                "connecting to app-server remote control websocket"
            );
            let connect_options = RemoteControlConnectOptions {
                installation_id: &self.installation_id,
                server_name: &self.server_name,
                subscribe_cursor: self
                    .transport_enrollment
                    .as_ref()
                    .zip(subscribe_cursor.as_deref()),
                app_server_client_name,
                desired_state_tx: &self.desired_state_tx,
                desired_state_persistence_lock: &self.desired_state_persistence_lock,
                http_clients: &self.http_clients,
                request_state: &self.current_enrollment,
                policy: &self.policy_rx,
            };
            let auth_context = RemoteControlAuthContext {
                auth_manager: &self.auth_manager,
                auth_recovery: &mut self.auth_recovery,
                auth_change_rx: &mut self.auth_change_rx,
            };
            let mut disabled_rx = self.desired_state_rx.clone();
            let socket_generation = codex_protocol::timing::observations::enabled().then(uuid::Uuid::now_v7);
            observe_socket(socket_generation, "mobile_socket_connect_attempt", serde_json::json!({}));
            let cancel_attempt = |reason: ConnectCancellation| {
                if socket_generation.is_some() {
                    observe_socket(
                        socket_generation,
                        "mobile_socket_connect_cancelled",
                        serde_json::json!({"reason": reason}),
                    );
                }
            };
            let connect_result = tokio::select! {
                _ = shutdown_token.cancelled() => {
                    cancel_attempt(ConnectCancellation::Shutdown);
                    return ConnectOutcome::Shutdown;
                }
                changed = disabled_rx.wait_for(|state| !state.is_enabled()) => {
                    if changed.is_err() {
                        cancel_attempt(ConnectCancellation::StateChannelClosed);
                        return ConnectOutcome::Shutdown;
                    }
                    cancel_attempt(ConnectCancellation::Disabled);
                    return ConnectOutcome::Disabled;
                }
                connect_result = async {
                    connect_remote_control_websocket(
                        &remote_control_target,
                        &self.state_db,
                        auth_context,
                        &self.current_enrollment,
                        (connect_options, &mut self.connector_preparation),
                        &self.status_publisher,
                        socket_generation,
                    )
                    .await
                } => connect_result,
            };

            match connect_result {
                Ok((websocket_connection, response, enrollment)) => {
                    if self.transport_enrollment.as_ref().is_some_and(|previous| {
                        !same_remote_control_enrollment(previous, &enrollment)
                    }) {
                        self.retire_transport().await;
                    }
                    if !self.desired_state_rx.borrow().is_enabled() {
                        cancel_attempt(ConnectCancellation::Disabled);
                        return ConnectOutcome::Disabled;
                    }
                    self.auth_recovery = self.auth_manager.unauthorized_recovery();
                    if !self.current_enrollment.if_selected(&enrollment, || {
                        self.status_publisher.publish_connected(&enrollment);
                    }) {
                        cancel_attempt(ConnectCancellation::EnrollmentSelectionChanged);
                        continue;
                    }
                    self.transport_enrollment = Some(enrollment.clone());
                    info!(target: LOG_TARGET,
                        websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        installation_id = %self.installation_id,
                        server_name = %self.server_name,
                        server_id = %enrollment.server_id,
                        environment_id = %enrollment.environment_id,
                        subscribe_cursor_present = subscribe_cursor.is_some(),
                        response_headers = %format_headers(response.headers()),
                        "connected to app-server remote control websocket"
                    );
                    observe_socket(socket_generation, "mobile_socket_connected", serde_json::json!({}));
                    return ConnectOutcome::Connected(Box::new(websocket_connection), socket_generation);
                }
                Err(err) => {
                    if !self.desired_state_rx.borrow().is_enabled() {
                        cancel_attempt(ConnectCancellation::Disabled);
                        return ConnectOutcome::Disabled;
                    }
                    if take_repaired_retry(&err, &mut repaired_retry_available) {
                        observe_socket(socket_generation, "mobile_socket_connect_failed",
                            serde_json::json!({"io_error_kind":format!("{:?}", err.kind()), "retry_delay_ms":0}));
                        continue;
                    }
                    let reconnect_delay = if let Some(deadline) = self.current_enrollment.retry_after() {
                        deadline.remaining()
                    } else if err.kind() == ErrorKind::WouldBlock {
                        self.current_enrollment
                            .snapshot()
                            .and_then(|enrollment| enrollment.next_refresh_at)
                            .map(super::super::server_api::RemoteControlDeadline::remaining)
                            .unwrap_or(REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL)
                    } else {
                        self.status_publisher
                            .publish_status(RemoteControlConnectionStatus::Errored);
                        let reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                        let reconnect_delay = next_reconnect_delay(&mut self.reconnect_attempt);
                        let enrollment = self.current_enrollment.snapshot();
                        warn!(target: LOG_TARGET,
                            websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                            installation_id = %self.installation_id,
                            server_name = %self.server_name,
                            error = %err,
                            error_kind = ?err.kind(),
                            reconnect_attempt,
                            reconnect_delay = ?reconnect_delay,
                            has_enrollment = enrollment.is_some(),
                            server_id = ?enrollment.as_ref().map(|enrollment| enrollment.server_id.as_str()),
                            environment_id = ?enrollment.as_ref().map(|enrollment| enrollment.environment_id.as_str()),
                            subscribe_cursor_present = subscribe_cursor.is_some(),
                            "failed to connect to app-server remote control websocket"
                        );
                        reconnect_delay
                    };
                    observe_socket(socket_generation, "mobile_socket_connect_failed",
                        serde_json::json!({"io_error_kind":format!("{:?}", err.kind()), "retry_delay_ms":u64::try_from(reconnect_delay.as_millis()).ok()}));
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return ConnectOutcome::Shutdown,
                        changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            return ConnectOutcome::Disabled;
                        }
                        changed = self.auth_change_rx.changed() => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            self.auth_recovery = self.auth_manager.unauthorized_recovery();
                            self.reconnect_attempt = 0;
                            info!(target: LOG_TARGET, "retrying app-server remote control websocket after auth changed");
                        }
                        () = self.current_enrollment.enable_requested.notified() => {
                            self.reconnect_attempt = 0;
                            info!(target: LOG_TARGET, "retrying app-server remote control websocket after a new enable request");
                        }
                        () = wait_for_policy_change(&mut self.policy_rx) => {
                            info!(target: LOG_TARGET, "retrying app-server remote control websocket after managed requirements changed");
                        }
                        _ = tokio::time::sleep(reconnect_delay) => {}
                    }
                    // A rejection that outlived its repair only earns the backoff.
                    repaired_retry_available = !state_was_repaired(&err);
                }
            }
        }
    }
}

fn set_remote_control_header(
    headers: &mut tungstenite::http::HeaderMap,
    name: &'static str,
    value: &str,
) -> io::Result<()> {
    let header_value = HeaderValue::from_str(value).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid remote control header `{name}`: {err}"),
        )
    })?;
    headers.insert(name, header_value);
    Ok(())
}

fn build_remote_control_websocket_request(
    websocket_url: &str,
    enrollment: &RemoteControlEnrollment,
    installation_id: &str,
    subscribe_cursor: Option<&str>,
) -> io::Result<tungstenite::http::Request<()>> {
    let mut request = websocket_url.into_client_request().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "invalid remote control websocket URL `{}`: {}",
                diagnostic_remote_control_url(websocket_url),
                websocket_error_class(&err),
            ),
        )
    })?;
    let headers = request.headers_mut();
    headers.extend(default_headers());
    set_remote_control_header(headers, "user-agent", &remote_control_user_agent())?;
    set_remote_control_header(headers, "x-codex-server-id", &enrollment.server_id)?;
    set_remote_control_header(
        headers,
        "x-codex-name",
        &base64::engine::general_purpose::STANDARD.encode(&enrollment.server_name),
    )?;
    set_remote_control_header(
        headers,
        "x-codex-protocol-version",
        REMOTE_CONTROL_PROTOCOL_VERSION,
    )?;
    set_remote_control_header(
        headers,
        "authorization",
        &format!(
            "Bearer {}",
            enrollment
                .remote_control_token
                .as_deref()
                .ok_or_else(|| io::Error::other("missing remote control server token"))?
        ),
    )?;
    set_remote_control_header(
        headers,
        REMOTE_CONTROL_INSTALLATION_ID_HEADER,
        installation_id,
    )?;
    if let Some(subscribe_cursor) = subscribe_cursor {
        set_remote_control_header(
            headers,
            REMOTE_CONTROL_SUBSCRIBE_CURSOR_HEADER,
            subscribe_cursor,
        )?;
    }
    Ok(request)
}

async fn connect_remote_control_websocket(
    remote_control_target: &RemoteControlTarget,
    state_db: &StateRuntime,
    mut auth_context: RemoteControlAuthContext<'_>,
    current_enrollment: &CurrentRemoteControlEnrollment,
    (connect_options, preparation): (RemoteControlConnectOptions<'_>, &mut ConnectorPreparation),
    status_publisher: &RemoteControlStatusPublisher,
    socket_generation: Option<uuid::Uuid>,
) -> io::Result<(
    WebSocketConnection,
    tungstenite::http::Response<()>,
    RemoteControlEnrollment,
)> {
    // CA reads and native-root initialization may block. Keep them off the
    // connection task, before enrollment can change state or contact the server.
    let connector = {
        if let Some(connector) = preparation.ready.as_ref() {
            connector.clone()
        } else {
            if preparation.task.is_none() {
                preparation.task = Some(tokio::task::spawn_blocking(move || {
                    ensure_rustls_crypto_provider();
                    WebSocketConnector::new().map_err(io::Error::from)
                }));
            }
            let task = preparation.task.as_mut().ok_or_else(|| io::Error::other("missing TLS preparation owner"))?;
            let result = tokio::time::timeout(REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT, task).await
                .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out observing remote control websocket TLS preparation; owner retained"))?;
            preparation.task = None;
            let connector = result.map_err(io::Error::other)??;
            preparation.ready = Some(connector.clone());
            connector
        }
    };

    let (auth, enrollment) = {
        let mut current_enrollment = current_enrollment.lock().await;
        let auth = prepare_remote_control_enrollment(
            remote_control_target,
            state_db,
            &mut auth_context,
            &mut current_enrollment,
            connect_options,
            status_publisher,
        )
        .await?;
        let enrollment = current_enrollment.as_ref().cloned().ok_or_else(|| {
            io::Error::other(ENROLLMENT_MISSING)
        })?;
        (auth, enrollment)
    };
    let request = build_remote_control_websocket_request(
        &remote_control_target.websocket_url,
        &enrollment,
        connect_options.installation_id,
        connect_options
            .subscribe_cursor
            .filter(|(previous, _)| same_remote_control_enrollment(previous, &enrollment))
            .map(|(_, cursor)| cursor),
    )?;

    current_enrollment.admit_request()?;
    let deadline = tokio::time::Instant::now() + REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT;
    let websocket_connect_result = match tokio::time::timeout_at(
        deadline,
        connector.connect_with_deadline(
            request,
            tungstenite::protocol::WebSocketConfig::default(),
            deadline,
        ),
    )
    .await
    {
        Ok(Err(tungstenite::Error::Io(error)))
            if error.kind() == ErrorKind::TimedOut && tokio::time::Instant::now() >= deadline =>
        {
            None
        }
        Ok(result) => Some(result),
        Err(_) => None,
    }
    .ok_or_else(|| {
        io::Error::new(
            ErrorKind::TimedOut,
            format!(
                "timed out connecting to remote control websocket at `{}` after {:?}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT,
            ),
        )
    })?;

    match websocket_connect_result {
        Ok((websocket_stream, response)) => {
            Ok((websocket_stream, response.map(|_| ()), enrollment))
        }
        Err(err) => {
            observe_socket(
                socket_generation,
                "mobile_socket_handshake_failed",
                serde_json::json!({
                    "websocket_error_class": websocket_error_class(&err),
                    "http_status": match &err {
                        tungstenite::Error::Http(response) => Some(response.status().as_u16()),
                        _ => None,
                    },
                    "io_error_kind": match &err {
                        tungstenite::Error::Io(error) => Some(format!("{:?}", error.kind())),
                        _ => None,
                    },
                }),
            );
            if let tungstenite::Error::Http(response) = &err {
                let _ = current_enrollment.record_retry_after(response.status(), response.headers());
            }
            match &err {
                tungstenite::Error::Http(response)
                    if websocket_response_reports_missing_remote_app_server(response) =>
                {
                    info!(target: LOG_TARGET,
                        "remote control websocket returned HTTP 404; replacing stale enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
                        diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        auth.account_id,
                        enrollment.server_id,
                        enrollment.environment_id
                    );
                    replace_remote_control_enrollment_if_matches(
                        state_db,
                        remote_control_target,
                        RemoteControlEnrollmentAuthContext {
                            auth: &auth,
                            recovery: &mut auth_context,
                        },
                        current_enrollment,
                        &enrollment,
                        connect_options,
                        status_publisher,
                    )
                    .await?;
                    return Err(state_repaired_error("remote control enrollment replaced; retrying with repaired state".to_string()));
                }
                tungstenite::Error::Http(response) if response.status().as_u16() == 404 => {
                    let response_body = response
                        .body()
                        .as_deref()
                        .map(describe_remote_control_error_body)
                        .unwrap_or_else(|| "<missing>".to_string());
                    warn!(target: LOG_TARGET,
                        websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        account_id = %auth.account_id,
                        server_id = %enrollment.server_id,
                        environment_id = %enrollment.environment_id,
                        response_status = %response.status(),
                        response_headers = %format_headers(response.headers()),
                        response_body = %response_body,
                        "remote control websocket returned unrecognized HTTP 404; preserving enrollment before retry"
                    );
                }
                tungstenite::Error::Http(response)
                    if matches!(response.status().as_u16(), 401 | 403) =>
                {
                    clear_remote_control_server_token_if_matches(current_enrollment, &enrollment)
                        .await?;
                    return Err(state_repaired_error(format!(
                        "remote control websocket auth failed with HTTP {}; refreshing server token before reconnect",
                        response.status()
                    )));
                }
                _ => {}
            }
            Err(io::Error::other(
                format_remote_control_websocket_connect_error(
                    &remote_control_target.websocket_url,
                    &err,
                ),
            ))
        }
    }
}

fn websocket_response_reports_missing_remote_app_server(
    response: &tungstenite::http::Response<Option<Vec<u8>>>,
) -> bool {
    response
        .body()
        .as_deref()
        .is_some_and(|body| response_reports_missing_remote_app_server(response.status(), body))
}

fn format_remote_control_websocket_connect_error(
    websocket_url: &str,
    err: &tungstenite::Error,
) -> String {
    let websocket_url = diagnostic_remote_control_url(websocket_url);
    let mut message =
        format!("failed to connect app-server remote control websocket `{websocket_url}`");
    // The raw connector error can carry a full URI; report structured details.
    let response = match err {
        tungstenite::Error::Http(response) => response,
        tungstenite::Error::Io(err) => {
            let _ = write!(message, ": I/O error {:?}", err.kind());
            if let Some(code) = err.raw_os_error() {
                let _ = write!(message, " (OS error {code})");
            }
            return message;
        }
        _ => {
            let _ = write!(message, ": {}", websocket_error_class(err));
            return message;
        }
    };
    let _ = write!(
        message,
        ": HTTP {}, {}",
        response.status(),
        format_headers(response.headers())
    );
    if let Some(body) = response.body().as_ref()
        && !body.is_empty()
    {
        let body_preview = describe_remote_control_error_body(body);
        let _ = write!(message, ", body: {body_preview}");
    }

    message
}
