use super::ControlReserveSender;
use super::LOG_TARGET;
use super::RemoteControlEnrollmentState;
use super::RemoteControlHandle;
use super::RemoteControlPolicy;
use super::RemoteControlStartConfig;
use super::RemoteControlStartupMode;
use super::TransportEvent;
use super::diagnostic_remote_control_url;
use super::policy_decided_for_identity;
use super::websocket;
use super::desired_state::RemoteControlDesiredState;
use crate::transport::remote_control::websocket::RemoteControlChannels;
use crate::transport::remote_control::websocket::RemoteControlStatusPublisher;
use crate::transport::remote_control::websocket::RemoteControlWebsocket;
use super::protocol::normalize_remote_control_url;
use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_http_client::ClientRouteClass;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::auth::PolicyIdentity;
use codex_login::default_client::create_client_pool_without_request_logging;
use codex_state::StateRuntime;
use futures::FutureExt;
use gethostname::gethostname;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

fn remote_control_http_clients() -> RouteAwareClientPool {
    create_client_pool_without_request_logging(ClientRouteClass::Api)
}

struct RemoteControlWorkerExit {
    stopped: CancellationToken,
    shutdown: CancellationToken,
    status: watch::Sender<RemoteControlStatusChangedNotification>,
}

impl Drop for RemoteControlWorkerExit {
    fn drop(&mut self) {
        self.stopped.cancel();
        if !self.shutdown.is_cancelled() {
            self.status.send_if_modified(|status| {
                if status.status == RemoteControlConnectionStatus::Disabled {
                    return false;
                }
                status.status = RemoteControlConnectionStatus::Errored;
                status.environment_id = None;
                true
            });
        }
    }
}

pub async fn start_remote_control(
    config: RemoteControlStartConfig,
    state_db: Arc<StateRuntime>,
    auth_manager: Arc<AuthManager>,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    startup_mode: RemoteControlStartupMode,
) -> io::Result<(JoinHandle<()>, RemoteControlHandle)> {
    let http_clients = remote_control_http_clients();
    let policy = config.policy;
    let policy_epoch = (policy != RemoteControlPolicy::Unresolved)
        .then(|| auth_manager.policy_auth_snapshot().ok().map(|(epoch, _)| epoch))
        .flatten();
    let (shared_policy, websocket_policy) = watch::channel((policy, policy_epoch));
    let shared_policy = Arc::new(shared_policy);
    let mut policy_auth_changes = auth_manager.auth_change_receiver();
    if codex_protocol::timing::observations::enabled() {
        use codex_protocol::timing::process_monotonic_ns;
        let build = codex_utils_build_info::BuildInfo::current();
        let monotonic_before_ns = u64::try_from(process_monotonic_ns()).ok();
        let unix_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .ok().and_then(|duration| u64::try_from(duration.as_nanos()).ok());
        let monotonic_after_ns = u64::try_from(process_monotonic_ns()).ok();
        let _ = codex_protocol::timing::observations::record(
            "mobile_backend_epoch", "", "", "",
            serde_json::json!({
                "unix_ns": unix_ns, "monotonic_before_ns": monotonic_before_ns,
                "monotonic_after_ns": monotonic_after_ns,
                "build_version": build.version, "build_commit": build.commit,
                "build_dirty": build.dirty, "build_profile": build.profile,
                "startup_mode": format!("{startup_mode:?}"), "startup_policy": format!("{policy:?}"),
            }),
        );
    }
    let desired_state = match (policy, startup_mode) {
        (_, RemoteControlStartupMode::DisabledEphemeral)
        | (RemoteControlPolicy::DisabledByRequirements, _) => RemoteControlDesiredState::Disabled,
        (RemoteControlPolicy::Unresolved, mode) => RemoteControlDesiredState::DeferredStartup(mode),
        (RemoteControlPolicy::Allowed, mode) => RemoteControlDesiredState::from_startup_mode(mode),
    };
    let initial_enabled = desired_state.is_enabled();
    let remote_control_target = if initial_enabled {
        Some(normalize_remote_control_url(&config.remote_control_url)?)
    } else {
        None
    };

    let (desired_state_tx, _desired_state_rx) = watch::channel(desired_state);
    let desired_state_tx = Arc::new(desired_state_tx);
    let desired_state_rpc_lock = Arc::new(Semaphore::new(1));
    let desired_state_persistence_lock = Arc::new(Semaphore::new(1));
    let websocket_desired_state_tx = desired_state_tx.clone();
    let websocket_desired_state_persistence_lock = desired_state_persistence_lock.clone();
    let current_enrollment = Arc::new(RemoteControlEnrollmentState::new(
        shared_policy.subscribe(),
        auth_manager.clone(),
        shutdown_token.clone(),
    ));
    let websocket_current_enrollment = current_enrollment.clone();
    let persistence_owner = current_enrollment.clone();
    let pairing_persistence_key_required = app_server_client_name_rx.is_some();
    let (pairing_persistence_key, _pairing_persistence_key_rx) = watch::channel(None);
    let websocket_pairing_persistence_key = pairing_persistence_key.clone();
    let handle_auth_manager = auth_manager.clone();
    let handle_state_db = state_db.clone();
    let server_name = gethostname().to_string_lossy().trim().to_string();
    let remote_control_url = config.remote_control_url;
    let installation_id = config.installation_id;
    let initial_status = RemoteControlStatusChangedNotification {
        status: if initial_enabled {
            RemoteControlConnectionStatus::Connecting
        } else {
            RemoteControlConnectionStatus::Disabled
        },
        server_name: server_name.clone(),
        installation_id: installation_id.clone(),
        environment_id: None,
    };
    let (status_tx, _status_rx) = watch::channel(initial_status);
    let status_publisher = RemoteControlStatusPublisher::new(status_tx.clone());
    let remote_control_url_for_log = diagnostic_remote_control_url(&remote_control_url);
    info!(target: LOG_TARGET,
        remote_control_url = %remote_control_url_for_log,
        installation_id = %installation_id,
        server_name = %server_name,
        ?desired_state,
        "starting app-server remote control websocket task"
    );
    let handle_remote_control_url = remote_control_url.clone();
    let installation_id_for_log = installation_id.clone();
    let server_name_for_log = server_name.clone();
    let shutdown_token_for_log = shutdown_token.clone();
    let websocket_http_clients = http_clients.clone();
    let worker_stopped = CancellationToken::new();
    let worker_exit = RemoteControlWorkerExit {
        stopped: worker_stopped.clone(),
        shutdown: shutdown_token.clone(),
        status: status_tx.clone(),
    };
    let handle = RemoteControlHandle {
        policy: shared_policy,
        worker_stopped,
        desired_state_tx,
        desired_state_rpc_lock,
        desired_state_persistence_lock,
        status_tx: Arc::new(status_tx),
        state_db: handle_state_db,
        remote_control_url: handle_remote_control_url,
        current_enrollment,
        pairing_persistence_key,
        pairing_persistence_key_required,
        auth_manager: handle_auth_manager,
        http_clients,
    };
    let monitor = handle.clone();
    let join_handle = tokio::spawn(async move {
        info!(target: LOG_TARGET,
            remote_control_url = %remote_control_url_for_log,
            installation_id = %installation_id_for_log,
            server_name = %server_name_for_log,
            ?desired_state,
            "app-server remote control websocket task started"
        );
        let websocket_task = RemoteControlWebsocket::new(
            websocket::RemoteControlWebsocketConfig {
                remote_control_url,
                installation_id,
                remote_control_target,
                server_name,
                http_clients: websocket_http_clients,
            },
            state_db,
            auth_manager,
            RemoteControlChannels {
                transport_event_tx,
                status_publisher,
                current_enrollment: websocket_current_enrollment,
                pairing_persistence_key: websocket_pairing_persistence_key,
                desired_state_persistence_lock: websocket_desired_state_persistence_lock,
                policy_rx: websocket_policy,
            },
            shutdown_token,
            websocket_desired_state_tx,
        )
        .run(app_server_client_name_rx);
        let websocket_task = AssertUnwindSafe(websocket_task).catch_unwind();
        tokio::pin!(websocket_task);
        let outcome = loop {
            tokio::select! {
                biased;
                changed = policy_auth_changes.changed() => {
                    if changed.is_ok() {
                        // A completed account id keeps its identity's decision, held for a
                        // requirements re-check. Any other identity change stops remote
                        // control until a decision for the new identity is recorded.
                        // Then a session that followed a saved preference looks up
                        // what the new identity saved, exactly as at startup.
                        // Use the same auth -> lifecycle -> policy ordering as enable.
                        // A watch can coalesce disable and re-enable during backoff.
                        let disable_if_changed = |identity: Option<PolicyIdentity>| {
                            let _ = monitor.current_enrollment.retire_lifecycle_if(
                                || {
                                    !identity.is_some_and(|identity| {
                                        policy_decided_for_identity(*monitor.policy.borrow(), identity)
                                    }) && !matches!(
                                        *monitor.desired_state_tx.borrow(),
                                        RemoteControlDesiredState::DeferredStartup(_) | RemoteControlDesiredState::Disabled
                                    )
                                },
                                || monitor.publish_stopped(|state| match state {
                                    RemoteControlDesiredState::Unknown
                                    | RemoteControlDesiredState::NotSaved
                                    | RemoteControlDesiredState::Enabled {
                                        persistence_preference: Some(true),
                                    } => RemoteControlDesiredState::DeferredStartup(
                                        RemoteControlStartupMode::ResolvePersisted,
                                    ),
                                    _ => RemoteControlDesiredState::Disabled,
                                }),
                            );
                        };
                        if monitor.auth_manager.with_policy_identity(|identity| {
                            disable_if_changed(Some(identity));
                        }).is_err() {
                            disable_if_changed(None);
                        }
                    }
                }
                outcome = &mut websocket_task => break outcome,
            }
        };
        drop(worker_exit);
        persistence_owner.drain_persistence().await;
        match outcome {
            Ok(()) => {
                let shutdown_requested = shutdown_token_for_log.is_cancelled();
                if shutdown_requested {
                    info!(target: LOG_TARGET,
                        remote_control_url = %remote_control_url_for_log,
                        installation_id = %installation_id_for_log,
                        server_name = %server_name_for_log,
                        shutdown_requested,
                        "app-server remote control websocket task exited"
                    );
                } else {
                    warn!(target: LOG_TARGET,
                        remote_control_url = %remote_control_url_for_log,
                        installation_id = %installation_id_for_log,
                        server_name = %server_name_for_log,
                        shutdown_requested,
                        "app-server remote control websocket task exited without shutdown"
                    );
                }
            }
            Err(panic) => {
                error!(target: LOG_TARGET,
                    remote_control_url = %remote_control_url_for_log,
                    installation_id = %installation_id_for_log,
                    server_name = %server_name_for_log,
                    "app-server remote control websocket task panicked"
                );
                std::panic::resume_unwind(panic);
            }
        }
    });

    Ok((join_handle, handle))
}
