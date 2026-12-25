//! Pausing tool-result delivery while a user elicitation is open.

mod out_of_band;

use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::watch;
pub use out_of_band::OUT_OF_BAND_LEASE_EXISTS;
pub use out_of_band::OutOfBandElicitationLeaseId;
pub(crate) use out_of_band::OutOfBandElicitationLeases;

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
    state: Mutex<ServiceState>,
    paused: watch::Sender<bool>,
    dispatch_held: watch::Sender<bool>,
    pending_dispatches: watch::Sender<usize>,
}

#[derive(Default)]
struct ServiceState {
    outstanding: i64,
    dispatch_holds: i64,
    pending_dispatches: usize,
}

pub(crate) struct PendingDispatch {
    service: ElicitationService,
}

tokio::task_local! {
    static PENDING_DISPATCH: std::cell::RefCell<Option<PendingDispatch>>;
}

pub(crate) async fn scope_pending_dispatch<F: std::future::Future>(
    permit: PendingDispatch,
    future: F,
) -> F::Output {
    PENDING_DISPATCH.scope(std::cell::RefCell::new(Some(permit)), future).await
}

pub(crate) fn settle_pending_dispatch() {
    let _ = PENDING_DISPATCH.try_with(|permit| drop(permit.borrow_mut().take()));
}

impl Drop for PendingDispatch {
    fn drop(&mut self) {
        let mut state = self.service.inner.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_dispatches -= 1;
        self.service.inner.pending_dispatches.send_replace(state.pending_dispatches);
    }
}

pub(crate) struct ElicitationRegistration {
    service: ElicitationService,
    hold_dispatch: bool,
    released: tokio_util::sync::CancellationToken,
}

impl ElicitationService {
    pub(crate) fn new() -> Self {
        let (paused, _paused_rx) = watch::channel(false);
        let (dispatch_held, _dispatch_held_rx) = watch::channel(false);
        let (pending_dispatches, _pending_dispatches_rx) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(ServiceState::default()),
                paused,
                dispatch_held,
                pending_dispatches,
            }),
        }
    }

    pub(crate) fn register(&self) -> ElicitationRegistration {
        self.register_with_dispatch_hold(false)
    }

    fn register_with_dispatch_hold(&self, hold_dispatch: bool) -> ElicitationRegistration {
        self.increment(hold_dispatch);
        ElicitationRegistration {
            service: self.clone(),
            hold_dispatch,
            released: tokio_util::sync::CancellationToken::new(),
        }
    }

    fn increment(&self, hold_dispatch: bool) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_clear = state.outstanding == 0;
        assert_ne!(
            state.outstanding,
            i64::MAX,
            "outstanding elicitation count overflowed"
        );
        state.outstanding += 1;
        if hold_dispatch {
            assert_ne!(state.dispatch_holds, i64::MAX, "dispatch hold count overflowed");
            state.dispatch_holds += 1;
            if state.dispatch_holds == 1 {
                self.inner.dispatch_held.send_replace(true);
            }
        }
        if was_clear {
            self.inner.paused.send_replace(true);
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.inner.paused.subscribe()
    }

    /// Reserve admission before acquiring any workspace lease.
    pub(crate) async fn reserve_dispatch(&self) -> PendingDispatch {
        let mut held = self.inner.dispatch_held.subscribe();
        loop {
            {
                let mut state = self.inner.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.dispatch_holds == 0 {
                    state.pending_dispatches = state.pending_dispatches.strict_add(1);
                    self.inner.pending_dispatches.send_replace(state.pending_dispatches);
                    return PendingDispatch { service: self.clone() };
                }
            }
            if held.wait_for(|held| !*held).await.is_err() {
                unreachable!("the dispatch hold sender is owned by this service");
            }
        }
    }

    pub(crate) async fn acquire_while_dispatch_clear<T, F, Fut>(
        &self,
        permit: &mut Option<PendingDispatch>,
        mut acquire: F,
    ) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let mut held = self.inner.dispatch_held.subscribe();
        loop {
            if permit.is_none() {
                *permit = Some(self.reserve_dispatch().await);
            }
            let result = tokio::select! {
                biased;
                _ = held.wait_for(|held| *held) => None,
                result = acquire() => Some(result),
            };
            if let Some(result) = result {
                return result;
            }
            // The acquisition future and any partial workspace lease have dropped.
            drop(permit.take());
        }
    }

    pub(crate) async fn wait_for_pending_dispatches(&self) {
        let mut pending = self.inner.pending_dispatches.subscribe();
        let mut held = self.inner.dispatch_held.subscribe();
        tokio::select! {
            _ = pending.wait_for(|count| *count == 0) => {},
            _ = held.wait_for(|held| !*held) => {},
        }
    }

    fn decrement(&self, hold_dispatch: bool) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            state.outstanding > 0,
            "elicitation registration count underflowed"
        );
        state.outstanding -= 1;
        if hold_dispatch {
            assert!(state.dispatch_holds > 0, "dispatch hold count underflowed");
            state.dispatch_holds -= 1;
            if state.dispatch_holds == 0 {
                self.inner.dispatch_held.send_replace(false);
            }
        }
        if state.outstanding == 0 {
            self.inner.paused.send_replace(false);
        }
    }
}

impl Drop for ElicitationRegistration {
    fn drop(&mut self) {
        self.released.cancel();
        self.service.decrement(self.hold_dispatch);
    }
}
