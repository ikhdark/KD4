//! Owns the single active login attempt.

use super::AccountRequestProcessor;
use super::super::Arc;
use super::super::CancellationToken;
use super::super::ShutdownHandle;
use super::super::Uuid;

pub(super) enum ActiveLogin {
    Browser {
        shutdown_handle: ShutdownHandle,
        commit_settled: tokio::sync::watch::Receiver<bool>,
        login_id: Uuid,
    },
    DeviceCode {
        cancel: CancellationToken,
        login_id: Uuid,
        commit_admitted: bool,
    },
}

impl ActiveLogin {
    pub(super) fn login_id(&self) -> Uuid {
        match self {
            ActiveLogin::Browser { login_id, .. } | ActiveLogin::DeviceCode { login_id, .. } => {
                *login_id
            }
        }
    }

    pub(super) fn cancel(&self) {
        match self {
            ActiveLogin::Browser {
                shutdown_handle, ..
            } => shutdown_handle.shutdown(),
            ActiveLogin::DeviceCode { cancel, .. } => cancel.cancel(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum CancelLoginError {
    NotFound,
}

impl Drop for ActiveLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}

// Only the transition owner can publish or replace a login. A cancelled
// transition returns the current registration before releasing its turn.
pub(super) struct LoginRegistry {
    pub(super) turn: Arc<tokio::sync::Semaphore>,
    pub(super) active: std::sync::Mutex<Option<ActiveLogin>>,
}

pub(super) struct LoginTransition {
    registry: Arc<LoginRegistry>,
    pub(super) active: Option<ActiveLogin>,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

impl LoginRegistry {
    pub(super) async fn transition(self: &Arc<Self>) -> LoginTransition {
        let Ok(turn) = Arc::clone(&self.turn).acquire_owned().await else {
            unreachable!("login transition admission never closes");
        };
        let active = self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        LoginTransition { registry: Arc::clone(self), active, _turn: turn }
    }
}

impl Drop for LoginTransition {
    fn drop(&mut self) {
        *self.registry.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            self.active.take();
    }
}

impl AccountRequestProcessor {
    pub(super) async fn cancel_active_login_locked(active_login: &mut Option<ActiveLogin>) {
        if let Some(ActiveLogin::Browser { shutdown_handle, commit_settled, .. }) = active_login.as_mut()
            && !shutdown_handle.try_cancel()
        {
            // An admitted credential commit cannot be cancelled. Its completion
            // signal is independent of this registry lock and response delivery.
            let _ = commit_settled.wait_for(|settled| *settled).await;
        }
        if let Some(active_login) = active_login.take() {
            drop(active_login);
        }
    }
}
