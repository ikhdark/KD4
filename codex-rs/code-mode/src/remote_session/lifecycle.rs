//! Open, replace and retire a logical session's host binding.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::host::ControlStatus;
use codex_code_mode_protocol::host::HostRequestError;
use tokio::sync::watch;

use super::ProcessOwnedCodeModeSession;
use super::SessionBinding;
use super::SessionInner;
use super::SessionState;
use super::ShutdownResultReceiver;
use super::connection::Connection;
use super::connection::ControlRequestError;
use super::connection::RemoteSession;
use super::connection::SessionCleanup;

impl ProcessOwnedCodeModeSession {
    pub(super) async fn connection(&self) -> Result<SessionBinding, String> {
        self.inner.connection().await
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            wait_for_watch(self.inner.request_shutdown()),
        )
        .await
        .map_err(|_| codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING.to_string())?
    }
}

impl SessionInner {
    async fn connection(self: &Arc<Self>) -> Result<SessionBinding, String> {
        self.runtime.get_or_init(tokio::runtime::Handle::current);
        loop {
            if self.shutdown_requested.load(Ordering::Acquire) {
                return Err(super::SESSION_SHUTTING_DOWN.to_string());
            }
            let (result_rx, start) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*state {
                    SessionState::New => {
                        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                        let remote = RemoteSession {
                            id: self.hosts.allocate_session_id(),
                            generation,
                        };
                        let (result_tx, result_rx) = watch::channel(None);
                        *state = SessionState::Opening {
                            remote: remote.clone(),
                            result_rx: result_rx.clone(),
                        };
                        (result_rx, Some((remote, result_tx)))
                    }
                    SessionState::Opening { result_rx, .. } => (result_rx.clone(), None),
                    SessionState::Open(binding) if binding.connection.is_alive() => {
                        return Ok(binding.clone());
                    }
                    SessionState::Open(binding) => {
                        if self.executed_generation.load(Ordering::Acquire)
                            == binding.remote.generation
                            || self.pending_executions.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .contains_key(&binding.remote.generation)
                        {
                            self.note_runtime_loss(binding.remote.generation);
                        }
                        self.retain_cleanup(binding);
                        *state = SessionState::New;
                        continue;
                    }
                    SessionState::Closing | SessionState::Closed => {
                        return Err(super::SESSION_SHUTTING_DOWN.to_string());
                    }
                }
            };
            if let Some((remote, result_tx)) = start {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    inner.open(remote, result_tx).await;
                });
            }
            return wait_for_watch(result_rx).await;
        }
    }

    async fn open(
        self: Arc<Self>,
        remote: RemoteSession,
        result_tx: watch::Sender<Option<Result<SessionBinding, String>>>,
    ) {
        let result = self
            .hosts
            .open_session(&remote, &self.delegate, &self.host_lease)
            .await;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(
                &*state,
                SessionState::Opening {
                    remote: opening_remote,
                    ..
                } if opening_remote == &remote
            ) {
                *state = match &result {
                    Ok(binding) => SessionState::Open(binding.clone()),
                    Err(_) => SessionState::New,
                };
            }
        }
        result_tx.send_replace(Some(result));
    }

    fn request_shutdown(self: &Arc<Self>) -> ShutdownResultReceiver {
        self.shutdown_requested.store(true, Ordering::Release);
        self.pending_waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let mut shutdown_result = self
            .shutdown_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(result_rx) = shutdown_result.as_ref() {
            return result_rx.clone();
        }
        let (result_tx, result_rx) = watch::channel(None);
        *shutdown_result = Some(result_rx.clone());
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let result = inner.drive_shutdown().await;
            result_tx.send_replace(Some(result));
        });
        result_rx
    }

    async fn drive_shutdown(self: &Arc<Self>) -> Result<(), String> {
        let result = loop {
            let action = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*state {
                    SessionState::New => {
                        *state = SessionState::Closing;
                        ShutdownAction::Finish
                    }
                    SessionState::Opening { result_rx, .. } => {
                        ShutdownAction::WaitForOpen(result_rx.clone())
                    }
                    SessionState::Open(binding) if !binding.connection.is_alive() => {
                        // Another session can replace the shared connection while
                        // this binding's accepted stdout is still draining.
                        let action = ShutdownAction::WaitForSessionCleanup {
                            cleanup: binding.cleanup.clone(),
                            connection: Arc::clone(&binding.connection),
                        };
                        *state = SessionState::Closing;
                        action
                    }
                    SessionState::Open(binding) => {
                        let binding = binding.clone();
                        *state = SessionState::Closing;
                        ShutdownAction::Close(binding)
                    }
                    SessionState::Closing => {
                        return Err("code-mode session shutdown driver entered twice".to_string());
                    }
                    SessionState::Closed => return Ok(()),
                }
            };
            match action {
                ShutdownAction::WaitForOpen(mut result_rx) => {
                    if result_rx.wait_for(Option::is_some).await.is_err() {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // The opener publishes state before its result. Only
                        // claim the opening whose sender closed without a result.
                        if matches!(&*state, SessionState::Opening { result_rx: current, .. }
                            if current.same_channel(&result_rx))
                        {
                            *state = SessionState::Closing;
                            break Err(
                                "code-mode session opening stopped before publishing a result"
                                    .to_string(),
                            );
                        }
                    }
                }
                ShutdownAction::Finish => break Ok(()),
                ShutdownAction::WaitForSessionCleanup {
                    cleanup,
                    connection,
                } => {
                    cleanup.wait().await;
                    drop(connection);
                    break Ok(());
                }
                ShutdownAction::Close(binding) => {
                    let jitter = std::collections::hash_map::RandomState::new();
                    let mut retry = 0u32;
                    let result = loop {
                        let result = binding
                            .connection
                            .shutdown_session(binding.remote.clone())
                            .await;
                        if matches!(
                            &result,
                            Err(ControlRequestError::SubmissionTimeout(_)
                                | ControlRequestError::Request(HostRequestError::Status(
                                    ControlStatus::SessionShutdownPending,
                                )))
                        ) {
                            // Only re-observe close, never execution. The owned
                            // driver and host lease survive an observer timeout.
                            let ceiling = 100u64.saturating_mul(1u64 << retry.min(5)).min(2_000);
                            let delay = ceiling / 2 + std::hash::BuildHasher::hash_one(&jitter, retry)
                                % (ceiling / 2 + 1);
                            retry = retry.saturating_add(1);
                            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                            continue;
                        }
                        break result;
                    };
                    if result.is_err() {
                        binding.cleanup.wait().await;
                    }
                    self.transition_to_closed().await;
                    if result.is_ok() {
                        binding.connection.finish_if_idle().await;
                    }
                    return result.map_err(ControlRequestError::into_message);
                }
            }
        };
        self.transition_to_closed().await;
        result
    }

    async fn transition_to_closed(&self) {
        self.wait_for_retired_cleanups().await;
        let lease = self
            .host_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(lease);
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SessionState::Closed;
    }

    fn retain_cleanup(&self, binding: &SessionBinding) {
        let mut retired = self
            .retired_cleanups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retired.retain(|(cleanup, _)| !cleanup.is_complete());
        if !binding.cleanup.is_complete() {
            retired.push((binding.cleanup.clone(), Arc::clone(&binding.connection)));
        }
    }

    async fn wait_for_retired_cleanups(&self) {
        let retired = std::mem::take(
            &mut *self
                .retired_cleanups
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (cleanup, connection) in retired {
            cleanup.wait().await;
            drop(connection);
        }
    }
}

enum ShutdownAction {
    WaitForOpen(watch::Receiver<Option<Result<SessionBinding, String>>>),
    Finish,
    WaitForSessionCleanup {
        cleanup: SessionCleanup,
        connection: Arc<Connection>,
    },
    Close(SessionBinding),
}

async fn wait_for_watch<T>(
    mut result_rx: watch::Receiver<Option<Result<T, String>>>,
) -> Result<T, String>
where
    T: Clone,
{
    loop {
        if let Some(result) = result_rx.borrow().clone() {
            return result;
        }
        result_rx
            .changed()
            .await
            .map_err(|_| "code-mode session transition stopped".to_string())?;
    }
}

impl Drop for ProcessOwnedCodeModeSession {
    fn drop(&mut self) {
        // A Send session may be dropped on a thread that has not entered Tokio.
        // Keep cleanup on the runtime that owns its connection and host tasks.
        if let Some(runtime) = self
            .inner
            .runtime
            .get()
            .cloned()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            let _entered = runtime.enter();
            self.inner.request_shutdown();
        }
    }
}
