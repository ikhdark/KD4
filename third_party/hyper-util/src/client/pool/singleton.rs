//! Singleton pools
//!
//! This ensures that only one active connection is made.
//!
//! The singleton pool wraps a `MakeService<T, Req>` so that it only produces a
//! single `Service<Req>`. It bundles all concurrent calls to it, so that only
//! one connection is made. All calls to the singleton will return a clone of
//! the inner service once established.
//!
//! This fits the HTTP/2 case well. The single cached service does not expire
//! automatically; use [`Singleton::retain`] to discard a stale service.
//!
//! ## Example
//!
//! ```rust,ignore
//! let mut pool = Singleton::new(some_make_svc);
//!
//! let svc1 = pool.call(some_dst).await?;
//!
//! let svc2 = pool.call(some_dst).await?;
//! // svc1 == svc2
//! ```

use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{self, Poll};

use tokio::sync::{Notify, futures::OwnedNotified};
use tower_service::Service;

use self::internal::{SingletonError, SingletonFuture, State};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(docsrs)]
pub use self::internal::Singled;

/// A singleton pool over an inner service.
///
/// The singleton wraps an inner service maker, bundling all calls to ensure
/// only one service is created. Once made, it returns clones of the made
/// service.
#[derive(Debug)]
pub struct Singleton<M, Dst>
where
    M: Service<Dst>,
{
    mk_svc: M,
    state: Arc<Mutex<State<M::Future, M::Response>>>,
    notify: Arc<Notify>,
    waiting: Option<Pin<Box<OwnedNotified>>>,
    ready: Ready<M::Future, M::Response>,
    clone_maker: Arc<OnceLock<fn(&M) -> M>>,
}

enum Ready<F, S> {
    None,
    Maker,
    Shared(SingletonFuture<F, S>),
}

impl<F, S> std::fmt::Debug for Ready<F, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::Maker => "Maker",
            Self::Shared(_) => "Shared",
        })
    }
}

impl<M, Target> Singleton<M, Target>
where
    M: Service<Target>,
    M::Response: Clone,
{
    /// Create a new singleton pool over an inner make service.
    pub fn new(mk_svc: M) -> Self {
        Singleton {
            mk_svc,
            state: Arc::new(Mutex::new(State::Empty)),
            notify: Arc::new(Notify::new()),
            waiting: None,
            ready: Ready::None,
            clone_maker: Arc::new(OnceLock::new()),
        }
    }

    // pub fn clear? cancel?

    /// Retains the inner made service if specified by the predicate.
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&mut M::Response) -> bool,
    {
        let mut locked = self.state.lock().unwrap();
        match *locked {
            State::Empty => {}
            State::Making(..) => {}
            State::Made(_, ref mut svc) => {
                if !predicate(svc) {
                    *locked = State::Empty;
                }
            }
        }
    }

    /// Returns whether this singleton pool is empty.
    ///
    /// If this pool has created a shared instance, or is currently in the
    /// process of creating one, this returns false.
    pub fn is_empty(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Empty)
    }
}

impl<M, Target> Service<Target> for Singleton<M, Target>
where
    M: Service<Target>,
    M::Response: Clone,
    M::Error: Into<BoxError>,
{
    type Response = internal::Singled<M::Future, M::Response>;
    type Error = SingletonError;
    type Future = SingletonFuture<M::Future, M::Response>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        if !matches!(self.ready, Ready::None) {
            return Poll::Ready(Ok(()));
        }

        loop {
            if let Some(reserved) = self.reserve_shared(&mut self.state.lock().unwrap()) {
                self.ready = Ready::Shared(reserved);
                self.waiting = None;
                return Poll::Ready(Ok(()));
            }

            match self.mk_svc.poll_ready(cx) {
                Poll::Ready(result) => {
                    self.waiting = None;
                    if result.is_ok() {
                        self.ready = Ready::Maker;
                    }
                    return Poll::Ready(result.map_err(|e| SingletonError::new(e.into())));
                }
                Poll::Pending => {
                    let waiting = self.waiting.get_or_insert_with(|| {
                        Box::pin(self.notify.clone().notified_owned())
                    });
                    if waiting.as_mut().poll(cx).is_ready() {
                        self.waiting = None;
                        continue;
                    }
                    // The transition may have happened before the listener was made.
                    if let Some(reserved) = self.reserve_shared(&mut self.state.lock().unwrap()) {
                        self.ready = Ready::Shared(reserved);
                        self.waiting = None;
                        return Poll::Ready(Ok(()));
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    fn call(&mut self, dst: Target) -> Self::Future {
        self.waiting = None;
        let ready = std::mem::replace(&mut self.ready, Ready::None);
        if let Ready::Shared(reserved) = ready {
            return reserved;
        }

        let participant = {
            let mut locked = self.state.lock().unwrap();
            if let Some(reserved) = self.reserve_shared(&mut locked) {
                drop(locked);
                if matches!(ready, Ready::Maker) {
                    // A different clone created this reservation opportunity.
                    // Replace our unused ready maker so its permit is released,
                    // without requiring an unconditionally Clone maker.
                    if let Some(clone) = self.clone_maker.get() {
                        self.mk_svc = clone(&self.mk_svc);
                    }
                }
                return reserved;
            }
            let mut batch = internal::Batch::new(self.mk_svc.call(dst));
            let id = batch.register_driver();
            let generation = batch.generation.clone();
            *locked = State::Making(batch);
            SingletonFuture::Participating {
                generation,
                id,
                state: self.state.clone(),
                rx: None,
            }
        };
        self.notify.notify_waiters();
        participant
    }
}

impl<M, Target> Singleton<M, Target>
where
    M: Service<Target>,
    M::Response: Clone,
{
    fn reserve_shared(
        &self,
        state: &mut State<M::Future, M::Response>,
    ) -> Option<SingletonFuture<M::Future, M::Response>> {
        Some(match state {
            State::Empty => return None,
            State::Making(batch) => {
                let (id, rx) = batch.register_waiter();
                SingletonFuture::Participating {
                    generation: batch.generation.clone(),
                    id,
                    state: self.state.clone(),
                    rx: Some(rx),
                }
            }
            State::Made(generation, svc) => SingletonFuture::Made {
                svc: Some(svc.clone()),
                generation: generation.clone(),
                state: Arc::downgrade(&self.state),
            },
        })
    }
}

impl<M, Target> Clone for Singleton<M, Target>
where
    M: Service<Target> + Clone,
{
    fn clone(&self) -> Self {
        self.clone_maker.get_or_init(|| M::clone);
        Self {
            mk_svc: self.mk_svc.clone(),
            state: self.state.clone(),
            notify: self.notify.clone(),
            waiting: None,
            ready: Ready::None,
            clone_maker: self.clone_maker.clone(),
        }
    }
}

// Holds some "pub" items that otherwise shouldn't be public.
/// Baton-passing implementation.
///
/// While a singleton service is being made, one participating future is
/// responsible for driving that work. If that future is canceled, the work
/// should not be canceled for every other caller waiting on the same service.
/// Baton-passing lets another participant take over, so cancellation remains
/// local to the future that was dropped.
mod internal {
    use std::collections::BTreeMap;
    use std::fmt;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, Weak};
    use std::task::{self, Poll, Waker};

    use tokio::sync::oneshot;
    use tower_service::Service;

    use super::BoxError;

    pub enum SingletonFuture<F, S> {
        Participating {
            generation: Arc<()>,
            id: WaiterId,
            state: Arc<Mutex<State<F, S>>>,
            rx: Option<oneshot::Receiver<Result<S, SharedError>>>,
        },
        Made {
            generation: Arc<()>,
            svc: Option<S>,
            state: Weak<Mutex<State<F, S>>>,
        },
        Done,
    }

    impl<F, S> Unpin for SingletonFuture<F, S> {}

    // XXX: pub because of the enum SingletonFuture
    pub enum State<F, S> {
        Empty,
        Making(Batch<F, S>),
        Made(Arc<()>, S),
    }

    impl<F, S: fmt::Debug> fmt::Debug for State<F, S> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                State::Empty => f.write_str("Empty"),
                State::Making(..) => f.write_str("Making"),
                State::Made(_, svc) => f.debug_tuple("Made").field(svc).finish(),
            }
        }
    }

    // XXX: pub because of the enum SingletonFuture
    pub struct Batch<F, S> {
        pub(super) generation: Arc<()>,
        future: Option<Pin<Box<F>>>,
        next_id: WaiterId,
        driver: Option<Driver>,
        // Indexed lookups for poll and cancellation; walking only live entries
        // for completion and driver handoff keeps those broadcasts linear.
        waiters: BTreeMap<WaiterId, Waiter<S>>,
    }

    #[derive(Copy, Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub struct WaiterId(usize);

    struct Driver {
        id: WaiterId,
        waker: Option<Waker>,
    }

    struct Waiter<S> {
        waker: Option<Waker>,
        tx: oneshot::Sender<Result<S, SharedError>>,
    }

    /// A cached service returned from a [`Singleton`].
    ///
    /// Implements `Service` by delegating to the inner service. If
    /// `poll_ready` returns an error, this will clear the cache in the related
    /// `Singleton`.
    ///
    /// [`Singleton`]: super::Singleton
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Debug)]
    pub struct Singled<F, S> {
        inner: S,
        generation: Arc<()>,
        state: Weak<Mutex<State<F, S>>>,
    }

    impl<F, S, E> Future for SingletonFuture<F, S>
    where
        F: Future<Output = Result<S, E>>,
        E: Into<BoxError>,
        S: Clone,
    {
        type Output = Result<Singled<F, S>, SingletonError>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            let result = match &mut *self {
                SingletonFuture::Participating { generation, id, state, rx } => {
                    let weak = Arc::downgrade(state);
                    let result = {
                        let mut locked = state.lock().unwrap();
                        match &mut *locked {
                            State::Making(batch) if Arc::ptr_eq(&batch.generation, generation) => {
                                // The batch only changes while this lock is held. Register
                                // the receiver before releasing it, or take over as driver.
                                if let Some(receiver) = rx.as_mut() {
                                    if Pin::new(receiver).poll(cx).is_ready() {
                                        *rx = None;
                                    }
                                }
                                match batch.poll(*id, cx) {
                                    Poll::Pending => return Poll::Pending,
                                    Poll::Ready(result) => {
                                        let next = match &result {
                                            Ok(svc) => State::Made(generation.clone(), svc.clone()),
                                            Err(_) => State::Empty,
                                        };
                                        let State::Making(batch) = std::mem::replace(&mut *locked, next)
                                        else {
                                            unreachable!("the completed batch owns the making state")
                                        };
                                        // Publish the result before unlocking so older waiters
                                        // cannot observe a replacement without their own result.
                                        batch.send_result(&result);
                                        result
                                    }
                                }
                            }
                            _ => {
                                // Completion and sending happen in the same locked transition.
                                // In particular an error from this batch is not replaced by a
                                // result from a later connection attempt.
                                match rx.as_mut().map(|receiver| Pin::new(receiver).poll(cx)) {
                                    Some(Poll::Ready(Ok(result))) => result,
                                    _ => Err(box_error_into_shared("singleton batch canceled".into())),
                                }
                            }
                        }
                    };
                    result.map(|svc| Singled::new(svc, generation.clone(), weak)).map_err(SingletonError)
                }
                SingletonFuture::Made { generation, svc, state } => {
                    Ok(Singled::new(svc.take().unwrap(), generation.clone(), state.clone()))
                }
                SingletonFuture::Done => panic!("singleton future polled after completion"),
            };
            *self = SingletonFuture::Done;
            Poll::Ready(result)
        }
    }

    impl<F, S> Drop for SingletonFuture<F, S> {
        fn drop(&mut self) {
            if let SingletonFuture::Participating { generation, id, state, .. } = self {
                let retired = if let Ok(mut locked) = state.lock() {
                    if let State::Making(batch) = &mut *locked {
                        if Arc::ptr_eq(&batch.generation, generation) && batch.remove(*id) {
                            Some(std::mem::replace(&mut *locked, State::Empty))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                drop(retired);
            }
        }
    }

    impl<F, S> Singled<F, S> {
        fn new(inner: S, generation: Arc<()>, state: Weak<Mutex<State<F, S>>>) -> Self {
            Singled { inner, generation, state }
        }
    }

    impl<F, S, Req> Service<Req> for Singled<F, S>
    where
        S: Service<Req>,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            // We notice if the cached service dies, and clear the singleton cache.
            match self.inner.poll_ready(cx) {
                Poll::Ready(Err(err)) => {
                    if let Some(state) = self.state.upgrade() {
                        let retired = {
                            let mut locked = state.lock().unwrap();
                            if matches!(&*locked, State::Made(generation, _) if Arc::ptr_eq(generation, &self.generation)) {
                                Some(std::mem::replace(&mut *locked, State::Empty))
                            } else {
                                None
                            }
                        };
                        drop(retired);
                    }
                    Poll::Ready(Err(err))
                }
                other => other,
            }
        }

        fn call(&mut self, req: Req) -> Self::Future {
            self.inner.call(req)
        }
    }

    impl<F, S> Batch<F, S> {
        pub(super) fn new(future: F) -> Self {
            Batch {
                generation: Arc::new(()),
                future: Some(Box::pin(future)),
                next_id: WaiterId(0),
                driver: None,
                waiters: BTreeMap::new(),
            }
        }

        pub(super) fn register_driver(&mut self) -> WaiterId {
            let id = self.next_id;
            self.next_id.0 += 1;
            self.driver = Some(Driver { id, waker: None });
            id
        }

        pub(super) fn register_waiter(
            &mut self,
        ) -> (WaiterId, oneshot::Receiver<Result<S, SharedError>>) {
            let id = self.next_id;
            self.next_id.0 += 1;
            let (tx, rx) = oneshot::channel();
            self.waiters.insert(id, Waiter { waker: None, tx });
            (id, rx)
        }

        fn remove(&mut self, id: WaiterId) -> bool {
            if self.waiters.remove(&id).is_some() {
                return self.driver.is_none() && self.waiters.is_empty();
            }

            if self.driver.as_ref().is_some_and(|driver| driver.id == id) {
                // Let the first participant that actually gets polled take over. A
                // reserved (but not yet called) participant must not strand the batch.
                self.driver = None;
                for waiter in self.waiters.values_mut() {
                    if let Some(waker) = waiter.waker.take() {
                        waker.wake();
                    }
                }
                return self.waiters.is_empty();
            }

            false
        }

        fn poll<E>(
            &mut self,
            id: WaiterId,
            cx: &mut task::Context<'_>,
        ) -> Poll<Result<S, SharedError>>
        where
            F: Future<Output = Result<S, E>>,
            E: Into<BoxError>,
            S: Clone,
        {
            if self.driver.is_none() {
                self.waiters
                    .remove(&id)
                    .expect("only a participant can take over a singleton batch");
                self.driver = Some(Driver { id, waker: None });
            }
            if !self.driver.as_ref().is_some_and(|driver| driver.id == id) {
                self.store_waker(id, cx.waker());
                return Poll::Pending;
            }

            let future = self.future.as_mut().expect("batch future missing");
            match future.as_mut().poll(cx) {
                Poll::Pending => {
                    self.store_driver_waker(cx.waker());
                    Poll::Pending
                }
                Poll::Ready(Ok(svc)) => {
                    self.future = None;
                    Poll::Ready(Ok(svc))
                }
                Poll::Ready(Err(err)) => {
                    let err = box_error_into_shared(err.into());
                    self.future = None;
                    Poll::Ready(Err(err))
                }
            }
        }

        fn send_result(self, result: &Result<S, SharedError>)
        where
            S: Clone,
        {
            for waiter in self.waiters.into_values() {
                let _ = waiter.tx.send(result.clone());
            }
        }

        fn store_waker(&mut self, id: WaiterId, waker: &Waker) {
            if let Some(waiter) = self.waiters.get_mut(&id) {
                if waiter
                    .waker
                    .as_ref()
                    .is_none_or(|current| !current.will_wake(waker))
                {
                    waiter.waker = Some(waker.clone());
                }
            }
        }

        fn store_driver_waker(&mut self, waker: &Waker) {
            if let Some(driver) = &mut self.driver {
                if driver
                    .waker
                    .as_ref()
                    .is_none_or(|current| !current.will_wake(waker))
                {
                    driver.waker = Some(waker.clone());
                }
            }
        }

    }

    // An opaque error type. By not exposing the type, nor being specifically
    // Box<dyn Error>, we can change the inner representation later.
    #[derive(Debug)]
    pub struct SingletonError(pub(super) SharedError);

    impl SingletonError {
        pub(super) fn new(error: BoxError) -> Self {
            SingletonError(box_error_into_shared(error))
        }
    }

    impl std::fmt::Display for SingletonError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("singleton connection error")
        }
    }

    impl std::error::Error for SingletonError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&*self.0)
        }
    }

    type SharedError = Arc<dyn std::error::Error + Send + Sync>;

    fn box_error_into_shared(error: BoxError) -> SharedError {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Wake, Waker};
    use tokio::sync::oneshot;

    type Output = Result<Endpoint, io::Error>;
    type Pending = oneshot::Receiver<Output>;

    #[derive(Clone)]
    struct Endpoint(Arc<AtomicBool>);

    impl Service<()> for Endpoint {
        type Response = ();
        type Error = io::Error;
        type Future = std::future::Ready<Result<(), io::Error>>;

        fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(if self.0.load(Ordering::SeqCst) {
                Err(io::Error::other("closed"))
            } else {
                Ok(())
            })
        }

        fn call(&mut self, _: ()) -> Self::Future {
            std::future::ready(Ok(()))
        }
    }

    struct Maker {
        pending: Arc<Mutex<VecDeque<Pending>>>,
        permits: Arc<AtomicUsize>,
        enabled: bool,
        ready: bool,
    }

    impl Clone for Maker {
        fn clone(&self) -> Self {
            Self {
                pending: self.pending.clone(),
                permits: self.permits.clone(),
                enabled: self.enabled,
                ready: false,
            }
        }
    }

    impl Maker {
        fn release(&mut self) {
            if std::mem::take(&mut self.ready) {
                self.permits.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    impl Drop for Maker {
        fn drop(&mut self) {
            self.release();
        }
    }

    impl Service<()> for Maker {
        type Response = Endpoint;
        type Error = io::Error;
        type Future = Pin<Box<dyn Future<Output = Output> + Send>>;

        fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), io::Error>> {
            if !self.enabled {
                return Poll::Pending;
            }
            if !std::mem::replace(&mut self.ready, true) {
                self.permits.fetch_add(1, Ordering::SeqCst);
            }
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: ()) -> Self::Future {
            assert!(self.ready, "maker called without readiness");
            self.release();
            let rx = self.pending.lock().unwrap().pop_front().expect("unexpected make");
            Box::pin(async move { rx.await.unwrap() })
        }
    }

    fn setup() -> Singleton<Maker, ()> {
        Singleton::new(Maker {
            pending: Arc::default(),
            permits: Arc::default(),
            enabled: true,
            ready: false,
        })
    }

    fn schedule(pool: &Singleton<Maker, ()>) -> oneshot::Sender<Output> {
        let (tx, rx) = oneshot::channel();
        pool.mk_svc.pending.lock().unwrap().push_back(rx);
        tx
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn get<F: Future + Unpin>(future: &mut F, cx: &mut task::Context<'_>) -> F::Output {
        match Pin::new(future).poll(cx) {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("expected ready"),
        }
    }

    #[test]
    fn old_driver_and_waiter_do_not_cancel_replacement() {
        let mut pool = setup();
        let cx = &mut task::Context::from_waker(Waker::noop());
        let old = schedule(&pool);
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut old_driver = pool.call(());
        let old_waiter = pool.call(());
        let mut old_error = pool.call(());
        assert!(Pin::new(&mut old_error).poll(cx).is_pending());
        assert!(old.send(Err(io::Error::other("old batch"))).is_ok());
        assert!(get(&mut old_driver, cx).is_err());

        let replacement = schedule(&pool);
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut new_driver = pool.call(());
        let mut new_waiter = pool.call(());
        drop(old_driver);
        drop(old_waiter);
        assert!(get(&mut old_error, cx).is_err());
        assert!(Pin::new(&mut new_waiter).poll(cx).is_pending());
        assert!(replacement.send(Ok(Endpoint(Arc::default()))).is_ok());
        assert!(get(&mut new_driver, cx).is_ok());
        assert!(get(&mut new_waiter, cx).is_ok());
    }

    #[test]
    fn old_endpoints_cannot_clear_replacement_and_ready_path_survives_retain() {
        let mut pool = setup();
        let cx = &mut task::Context::from_waker(Waker::noop());
        let first = schedule(&pool);
        let closed = Arc::new(AtomicBool::new(false));
        assert!(first.send(Ok(Endpoint(closed.clone()))).is_ok());
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut first_caller = get(&mut pool.call(()), cx).unwrap();
        let mut stale_pending = get(&mut pool.call(()), cx).unwrap();
        let mut stale_ready = get(&mut pool.call(()), cx).unwrap();

        closed.store(true, Ordering::SeqCst);
        assert!(matches!(first_caller.poll_ready(cx), Poll::Ready(Err(_))));
        let replacement = schedule(&pool);
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut connecting = pool.call(());
        assert!(matches!(stale_pending.poll_ready(cx), Poll::Ready(Err(_))));
        assert!(Pin::new(&mut connecting).poll(cx).is_pending());
        assert!(replacement.send(Ok(Endpoint(Arc::default()))).is_ok());
        assert!(get(&mut connecting, cx).is_ok());
        assert!(matches!(stale_ready.poll_ready(cx), Poll::Ready(Err(_))));

        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        pool.retain(|_| false);
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        assert!(get(&mut pool.call(()), cx).is_ok());
        assert!(pool.is_empty());
    }

    #[test]
    fn driver_cancellation_wakes_latest_waiters_and_first_polled_takes_over() {
        let mut pool = setup();
        let complete = schedule(&pool);
        let cx = &mut task::Context::from_waker(Waker::noop());
        assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut driver = pool.call(());
        assert!(Pin::new(&mut driver).poll(cx).is_pending());

        let mut first = pool.call(());
        let canceled = pool.call(());
        let mut last = pool.call(());
        let outdated_wakes = Arc::new(Wakes::default());
        let outdated = Waker::from(outdated_wakes.clone());
        let first_wakes = Arc::new(Wakes::default());
        let first_waker = Waker::from(first_wakes.clone());
        let first_cx = &mut task::Context::from_waker(&first_waker);
        let last_wakes = Arc::new(Wakes::default());
        let last_waker = Waker::from(last_wakes.clone());
        let last_cx = &mut task::Context::from_waker(&last_waker);
        assert!(Pin::new(&mut first).poll(&mut task::Context::from_waker(&outdated)).is_pending());
        assert!(Pin::new(&mut first).poll(first_cx).is_pending());
        assert!(Pin::new(&mut last).poll(last_cx).is_pending());
        drop(canceled);
        drop(driver);
        assert_eq!(outdated_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(first_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(last_wakes.0.load(Ordering::SeqCst), 1);

        // Registration order does not constrain which polled participant takes over.
        assert!(Pin::new(&mut last).poll(last_cx).is_pending());
        let before_completion = last_wakes.0.load(Ordering::SeqCst);
        assert!(complete.send(Ok(Endpoint(Arc::default()))).is_ok());
        assert_eq!(last_wakes.0.load(Ordering::SeqCst), before_completion + 1);
        assert!(get(&mut last, last_cx).is_ok());
        assert_eq!(first_wakes.0.load(Ordering::SeqCst), 2);
        assert!(get(&mut first, first_cx).is_ok());
        assert!(get(&mut pool.call(()), cx).is_ok());
    }

    #[test]
    fn pending_readiness_wakes_and_unused_maker_is_released() {
        let mut first = setup();
        let mut second = first.clone();
        let mut pending = first.clone();
        pending.mk_svc.enabled = false;
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let cx = &mut task::Context::from_waker(&waker);
        assert!(pending.poll_ready(cx).is_pending());
        assert!(matches!(first.poll_ready(cx), Poll::Ready(Ok(()))));
        let complete = schedule(&first);
        assert!(matches!(second.poll_ready(cx), Poll::Ready(Ok(()))));
        let primary = second.call(());
        assert_ne!(wakes.0.load(Ordering::SeqCst), 0);
        assert!(matches!(pending.poll_ready(cx), Poll::Ready(Ok(()))));
        let mut follower = first.call(());
        assert_eq!(first.mk_svc.permits.load(Ordering::SeqCst), 0);

        // An uncalled ready reservation need not be polled or appointed driver.
        drop(primary);
        assert!(Pin::new(&mut follower).poll(cx).is_pending());
        assert!(complete.send(Ok(Endpoint(Arc::default()))).is_ok());
        assert!(get(&mut follower, cx).is_ok());
        assert!(get(&mut pending.call(()), cx).is_ok());
    }
}
