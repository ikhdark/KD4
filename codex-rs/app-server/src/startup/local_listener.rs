//! Owns opening the local transport.

use crate::shutdown::RuntimeTaskOwner;
use crate::startup::admission_window::AdmissionWindow;
use crate::transport::AppServerTransport;
use crate::transport::ConnectionId;
use crate::transport::TransportEvent;
use crate::transport::acquire_app_server_startup_lock;
use crate::transport::app_server_startup_lock_path;
use crate::transport::auth::AppServerWebsocketAuthSettings;
use crate::transport::auth::WebsocketAuthPolicy;
use crate::transport::auth::policy_from_settings;
use crate::transport::prepare_control_socket_path;
use crate::transport::start_control_socket_acceptor;
use crate::transport::start_stdio_connection;
use crate::transport::start_websocket_acceptor;
use crate::transport::validate_websocket_listener;
use codex_app_server_transport::AppServerStartupLock;
use codex_app_server_transport::ControlReserveSender;
use std::io::Result as IoResult;
use std::path::Path;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub(crate) struct LocalListener {
    pub(crate) accept_handles: Vec<RuntimeTaskOwner>,
    pub(crate) client_name_rx: Option<oneshot::Receiver<String>>,
    pub(crate) stdio_drain_rx: Option<oneshot::Receiver<ConnectionId>>,
}

/// Refuses an unsafe websocket listener before the server allocates anything for it.
pub(crate) async fn resolve_websocket_auth(
    transport: &AppServerTransport,
    auth: AppServerWebsocketAuthSettings,
) -> IoResult<Option<WebsocketAuthPolicy>> {
    Ok(match transport {
        AppServerTransport::WebSocket { bind_address } => {
            let policy = tokio::task::spawn_blocking(move || policy_from_settings(&auth))
                .await
                .map_err(std::io::Error::other)??;
            validate_websocket_listener(*bind_address, &policy)?;
            Some(policy)
        }
        _ => None,
    })
}

/// Hold the returned lock until the control socket is open.
pub(crate) async fn prepare_control_socket(
    transport: &AppServerTransport,
    codex_home: &Path,
    startup: &mut AdmissionWindow,
) -> IoResult<Option<AppServerStartupLock>> {
    Ok(match transport {
        AppServerTransport::UnixSocket { socket_path } => {
            let startup_lock_path = app_server_startup_lock_path(codex_home)?;
            let startup_lock = startup
                .admit(
                    acquire_app_server_startup_lock(startup_lock_path),
                    "app-server startup admission timed out",
                )
                .await??;
            startup
                .admit(
                    prepare_control_socket_path(socket_path.as_path()),
                    "app-server socket preparation timed out",
                )
                .await??;
            Some(startup_lock)
        }
        _ => None,
    })
}

pub(crate) async fn start_local_listener(
    transport: &AppServerTransport,
    websocket_auth_policy: Option<WebsocketAuthPolicy>,
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    transport_shutdown_token: &CancellationToken,
    startup: &mut AdmissionWindow,
) -> IoResult<LocalListener> {
    let mut transport_accept_handles = Vec::new();
    let mut app_server_client_name_rx = None;
    let mut stdio_transport_drain_rx = None;

    match transport {
        AppServerTransport::Stdio => {
            let (stdio_client_name_tx, stdio_client_name_rx) = oneshot::channel::<String>();
            app_server_client_name_rx = Some(stdio_client_name_rx);
            let (owner, drain_rx) = start_stdio_connection(
                transport_event_tx.clone(),
                stdio_client_name_tx,
                transport_shutdown_token.clone(),
            )
            .await?;
            transport_accept_handles.push(RuntimeTaskOwner::Stdio(owner));
            stdio_transport_drain_rx = Some(drain_rx);
        }
        AppServerTransport::UnixSocket { socket_path } => {
            let accept_handle = start_control_socket_acceptor(
                socket_path.clone(),
                transport_event_tx.clone(),
                transport_shutdown_token.clone(),
                startup.deadline,
                startup.signal.as_mut(),
            )
            .await?;
            transport_accept_handles.push(accept_handle.into());
        }
        AppServerTransport::WebSocket { bind_address } => {
            let accept_handle = start_websocket_acceptor(
                *bind_address,
                transport_event_tx.clone(),
                transport_shutdown_token.clone(),
                websocket_auth_policy.ok_or_else(|| {
                    std::io::Error::other(
                        "websocket auth policy was not resolved during startup preflight",
                    )
                })?,
            )
            .await?;
            transport_accept_handles.push(accept_handle.into());
        }
        AppServerTransport::Off => {}
    }
    Ok(LocalListener {
        accept_handles: transport_accept_handles,
        client_name_rx: app_server_client_name_rx,
        stdio_drain_rx: stdio_transport_drain_rx,
    })
}
