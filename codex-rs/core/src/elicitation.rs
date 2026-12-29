//! Pausing tool-result delivery while a user elicitation is open.

use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::watch;

/// Coordinates user elicitations that pause tool-result delivery for a session.
///
/// Registrations are counted so concurrent elicitations keep the session paused until all of them
/// finish. Consumers can subscribe to pause timeout progress or wait before returning an already
/// captured result.
#[derive(Clone)]
pub(crate) struct ElicitationService {
    inner: Arc<Inner>,
}

struct Inner {
    outstanding: Mutex<i64>,
    paused: watch::Sender<bool>,
}

pub(crate) struct ElicitationRegistration {
    service: ElicitationService,
}

impl ElicitationService {
    pub(crate) fn new() -> Self {
        let (paused, _paused_rx) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                outstanding: Mutex::new(0),
                paused,
            }),
        }
    }

    pub(crate) fn register(&self) -> ElicitationRegistration {
        let mut outstanding = self
            .inner
            .outstanding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *outstanding += 1;
        if *outstanding == 1 {
            self.inner.paused.send_replace(true);
        }
        ElicitationRegistration {
            service: self.clone(),
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.inner.paused.subscribe()
    }
}

impl Drop for ElicitationRegistration {
    fn drop(&mut self) {
        let mut outstanding = self
            .service
            .inner
            .outstanding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *outstanding -= 1;
        if *outstanding == 0 {
            self.service.inner.paused.send_replace(false);
        }
    }
}
