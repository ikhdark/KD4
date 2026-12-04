//! A cache of services
//!
//! The cache is a single list of cached services, bundled with a `MakeService`.
//! Calling the cache returns either an existing service, or makes a new one.
//! The returned `impl Service` can be used to send requests, and when dropped,
//! it will try to be returned back to the cache.
//!
//! Idle services are not limited by count or age. Use `Cache::retain` as part
//! of the caller's cleanup policy; checked-out services may return afterward.

pub use self::internal::builder;

#[cfg(docsrs)]
pub use self::internal::Builder;
#[cfg(docsrs)]
pub use self::internal::Cache;
#[cfg(docsrs)]
pub use self::internal::Cached;

// For now, nothing else in this module is nameable. We can always make things
// more public, but we can't change type shapes (generics) once things are
// public.
mod internal {
    use std::collections::BTreeMap;
    use std::fmt;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, Weak};
    use std::task::{self, Poll, Waker, ready};

    use tower_service::Service;

    use super::events;

    /// Start a builder to construct a `Cache` pool.
    pub fn builder() -> Builder<events::Ignore> {
        Builder {
            events: events::Ignore,
        }
    }

    /// A cache pool of services from the inner make service.
    ///
    /// Created with [`builder()`].
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Debug)]
    pub struct Cache<M, Dst, Ev>
    where
        M: Service<Dst>,
    {
        connector: M,
        shared: Arc<Mutex<Shared<M::Response>>>,
        events: Ev,
        ready: Ready<M::Response>,
        ready_waiter: Option<WaiterId>,
    }

    /// A builder to configure a `Cache`.
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Debug)]
    pub struct Builder<Ev> {
        events: Ev,
    }

    /// A cached service returned from a [`Cache`].
    ///
    /// Implements `Service` by delegating to the inner service. Once dropped,
    /// tries to reinsert into the `Cache`.
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    pub struct Cached<S> {
        is_closed: bool,
        inner: Option<S>,
        shared: Weak<Mutex<Shared<S>>>,
        // todo: on_idle
    }

    #[derive(Debug)]
    enum Ready<S> {
        None,
        Cached(S, bool),
        Connector,
    }

    pub enum CacheFuture<M, Dst, Ev>
    where
        M: Service<Dst>,
    {
        Racing {
            shared: Arc<Mutex<Shared<M::Response>>>,
            waiter: WaiterId,
            future: Option<M::Future>,
            events: Ev,
        },
        Cached {
            svc: Option<Cached<M::Response>>,
        },
    }

    // shouldn't be pub
    #[derive(Debug)]
    pub struct Shared<S> {
        services: Vec<S>,
        waiters: BTreeMap<WaiterId, Option<Waker>>,
        reservations: BTreeMap<WaiterId, S>,
        next_waiter: u64,
    }

    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub struct WaiterId(u64);

    // impl Builder

    impl<Ev> Builder<Ev> {
        /// Provide a `Future` executor to be used by the `Cache`.
        ///
        /// The executor is used handle some optional background tasks that
        /// can improve the behavior of the cache, such as reducing connection
        /// thrashing when a race is won. If not configured with an executor,
        /// the default behavior is to ignore any of these optional background
        /// tasks.
        ///
        /// The executor should implmenent [`hyper::rt::Executor`].
        ///
        /// # Example
        ///
        /// ```rust
        /// # #[cfg(feature = "tokio")]
        /// # fn run() {
        /// let builder = hyper_util::client::pool::cache::builder()
        ///     .executor(hyper_util::rt::TokioExecutor::new());
        /// # }
        /// ```
        pub fn executor<E>(self, exec: E) -> Builder<events::WithExecutor<E>> {
            Builder {
                events: events::WithExecutor(exec),
            }
        }

        /// Build a `Cache` pool around the `connector`.
        pub fn build<M, Dst>(self, connector: M) -> Cache<M, Dst, Ev>
        where
            M: Service<Dst>,
        {
            Cache {
                connector,
                events: self.events,
                ready: Ready::None,
                ready_waiter: None,
                shared: Arc::new(Mutex::new(Shared {
                    services: Vec::new(),
                    waiters: BTreeMap::new(),
                    reservations: BTreeMap::new(),
                    next_waiter: 0,
                })),
            }
        }
    }

    // impl Cache

    impl<M, Dst, Ev> Cache<M, Dst, Ev>
    where
        M: Service<Dst>,
    {
        /// Retain all cached services indicated by the predicate.
        /// A service already reserved by readiness may finish one last call
        /// but will not return to the cache if the predicate rejects it.
        pub fn retain<F>(&mut self, predicate: F)
        where
            F: FnMut(&mut M::Response) -> bool,
        {
            let mut predicate = predicate;
            if let Ready::Cached(svc, retire) = &mut self.ready {
                *retire |= !predicate(svc);
            }

            self.shared.lock().unwrap().services.retain_mut(predicate);
        }

        /// Check whether this cache has no cached services.
        pub fn is_empty(&self) -> bool {
            !matches!(self.ready, Ready::Cached(..)) && self.shared.lock().unwrap().services.is_empty()
        }
    }

    impl<M, Dst, Ev> Service<Dst> for Cache<M, Dst, Ev>
    where
        M: Service<Dst>,
        M::Future: Unpin,
        M::Response: Unpin,
        Ev: events::Events<BackgroundConnect<M::Future, M::Response>> + Clone + Unpin,
    {
        type Response = Cached<M::Response>;
        type Error = M::Error;
        type Future = CacheFuture<M, Dst, Ev>;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            match self.ready {
                Ready::Cached(..) | Ready::Connector => return Poll::Ready(Ok(())),
                Ready::None => {}
            }

            {
                let mut shared = self.shared.lock().unwrap();
                if let Some(id) = self.ready_waiter {
                    if let Some(svc) = shared.take_reserved(id) {
                        self.ready_waiter = None;
                        self.ready = Ready::Cached(svc, false);
                        return Poll::Ready(Ok(()));
                    }
                } else if let Some(svc) = shared.take_available() {
                    self.ready = Ready::Cached(svc, false);
                    return Poll::Ready(Ok(()));
                }

                let id = *self
                    .ready_waiter
                    .get_or_insert_with(|| shared.push_waiter());
                shared.store_waker(id, cx.waker());
            }

            match self.connector.poll_ready(cx) {
                Poll::Ready(result) => {
                    if let Some(id) = self.ready_waiter.take() {
                        self.shared.lock().unwrap().cancel_waiter(id);
                    }
                    if result.is_ok() {
                        self.ready = Ready::Connector;
                    }
                    Poll::Ready(result)
                }
                Poll::Pending => Poll::Pending,
            }
        }

        fn call(&mut self, target: Dst) -> Self::Future {
            // 1. If already cached, easy!
            match std::mem::replace(&mut self.ready, Ready::None) {
                Ready::Cached(svc, retire) => {
                    let mut svc = Cached::new(svc, Arc::downgrade(&self.shared));
                    svc.is_closed = retire;
                    return CacheFuture::Cached { svc: Some(svc) };
                }
                // Readiness already reserved the connector. Start it and let the
                // usual race account for any service that arrived in the meantime.
                Ready::Connector => {}
                Ready::None => {
                    if let Some(id) = self.ready_waiter.take() {
                        let mut shared = self.shared.lock().unwrap();
                        if let Some(svc) = shared.take_reserved(id) {
                            return CacheFuture::Cached {
                                svc: Some(Cached::new(svc, Arc::downgrade(&self.shared))),
                            };
                        }
                        shared.cancel_waiter(id);
                    }
                    if let Some(svc) = self.shared.lock().unwrap().take_available() {
                        return CacheFuture::Cached {
                            svc: Some(Cached::new(svc, Arc::downgrade(&self.shared))),
                        };
                    }
                }
            }

            let waiter = {
                let mut locked = self.shared.lock().unwrap();
                let waiter = locked.push_waiter();
                if let Some(svc) = locked.services.pop() {
                    locked.put(svc);
                }
                waiter
            };

            // 2. Otherwise, we start a new connect, and also listen for
            //    any newly idle.
            CacheFuture::Racing {
                shared: self.shared.clone(),
                waiter,
                future: Some(self.connector.call(target)),
                events: self.events.clone(),
            }
        }
    }

    impl<M, Dst, Ev> Clone for Cache<M, Dst, Ev>
    where
        M: Service<Dst> + Clone,
        Ev: Clone,
    {
        fn clone(&self) -> Self {
            Self {
                connector: self.connector.clone(),
                events: self.events.clone(),
                shared: self.shared.clone(),
                ready: Ready::None,
                ready_waiter: None,
            }
        }
    }

    impl<M, Dst, Ev> Drop for Cache<M, Dst, Ev>
    where
        M: Service<Dst>,
    {
        fn drop(&mut self) {
            if let Ready::Cached(svc, false) = std::mem::replace(&mut self.ready, Ready::None) {
                if let Ok(mut shared) = self.shared.lock() {
                    shared.put(svc);
                }
            }
            if let Some(id) = self.ready_waiter.take() {
                if let Ok(mut shared) = self.shared.lock() {
                    shared.cancel_waiter(id);
                }
            }
        }
    }

    impl<M, Dst, Ev> Drop for CacheFuture<M, Dst, Ev>
    where
        M: Service<Dst>,
    {
        fn drop(&mut self) {
            if let CacheFuture::Racing { shared, waiter, .. } = self {
                if let Ok(mut shared) = shared.lock() {
                    shared.cancel_waiter(*waiter);
                }
            }
        }
    }

    impl<M, Dst, Ev> Future for CacheFuture<M, Dst, Ev>
    where
        M: Service<Dst>,
        M::Future: Unpin,
        M::Response: Unpin,
        Ev: events::Events<BackgroundConnect<M::Future, M::Response>> + Unpin,
    {
        type Output = Result<Cached<M::Response>, M::Error>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            match &mut *self.as_mut() {
                CacheFuture::Racing {
                    shared,
                    waiter,
                    future,
                    events,
                } => {
                    let reserved = {
                        let mut locked = shared.lock().unwrap();
                        let reserved = locked.take_reserved(*waiter);
                        if reserved.is_none() {
                            locked.store_waker(*waiter, cx.waker());
                        }
                        reserved
                    };
                    if let Some(pool_got) = reserved {
                        events.on_race_lost(BackgroundConnect {
                            future: future.take().expect("racing future polled after done"),
                            shared: Arc::downgrade(shared),
                        });
                        return Poll::Ready(Ok(Cached::new(pool_got, Arc::downgrade(shared))));
                    }

                    let connected = match ready!(
                        Pin::new(future.as_mut().expect("racing future polled after done"))
                            .poll(cx)
                    ) {
                        Ok(inner) => inner,
                        Err(err) => {
                            shared.lock().unwrap().cancel_waiter(*waiter);
                            return Poll::Ready(Err(err));
                        }
                    };

                    shared.lock().unwrap().cancel_waiter(*waiter);
                    Poll::Ready(Ok(Cached::new(connected, Arc::downgrade(&shared))))
                }
                CacheFuture::Cached { svc } => Poll::Ready(Ok(svc.take().unwrap())),
            }
        }
    }

    // impl Cached

    impl<S> Cached<S> {
        fn new(inner: S, shared: Weak<Mutex<Shared<S>>>) -> Self {
            Cached {
                is_closed: false,
                inner: Some(inner),
                shared,
            }
        }

        // TODO: inner()? looks like `tower` likes `get_ref()` and `get_mut()`.

        /// Get a reference to the inner service.
        pub fn inner(&self) -> &S {
            self.inner.as_ref().expect("inner only taken in drop")
        }

        /// Get a mutable reference to the inner service.
        pub fn inner_mut(&mut self) -> &mut S {
            self.inner.as_mut().expect("inner only taken in drop")
        }
    }

    impl<S, Req> Service<Req> for Cached<S>
    where
        S: Service<Req>,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.as_mut().unwrap().poll_ready(cx).map_err(|err| {
                self.is_closed = true;
                err
            })
        }

        fn call(&mut self, req: Req) -> Self::Future {
            self.inner.as_mut().unwrap().call(req)
        }
    }

    impl<S> Drop for Cached<S> {
        fn drop(&mut self) {
            if self.is_closed {
                return;
            }
            if let Some(value) = self.inner.take() {
                if let Some(shared) = self.shared.upgrade() {
                    if let Ok(mut shared) = shared.lock() {
                        shared.put(value);
                    }
                }
            }
        }
    }

    impl<S: fmt::Debug> fmt::Debug for Cached<S> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("Cached")
                .field(self.inner.as_ref().unwrap())
                .finish()
        }
    }

    // impl Shared

    impl<V> Shared<V> {
        fn put(&mut self, val: V) {
            if let Some((id, waker)) = self.waiters.pop_first() {
                self.reservations.insert(id, val);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return;
            }

            self.services.push(val);
        }

        fn take_available(&mut self) -> Option<V> {
            if self.waiters.is_empty() {
                self.services.pop()
            } else {
                None
            }
        }

        fn push_waiter(&mut self) -> WaiterId {
            let id = WaiterId(self.next_waiter);
            self.next_waiter = self
                .next_waiter
                .checked_add(1)
                .expect("cache waiter IDs exhausted");
            self.waiters.insert(id, None);
            id
        }

        fn store_waker(&mut self, id: WaiterId, waker: &Waker) {
            if let Some(slot) = self.waiters.get_mut(&id) {
                if slot.as_ref().is_none_or(|current| !current.will_wake(waker)) {
                    *slot = Some(waker.clone());
                }
            }
        }

        fn take_reserved(&mut self, id: WaiterId) -> Option<V> {
            self.reservations.remove(&id)
        }

        fn cancel_waiter(&mut self, id: WaiterId) {
            if self.waiters.remove(&id).is_some() {
                return;
            }

            if let Some(svc) = self.take_reserved(id) {
                self.put(svc);
            }
        }
    }

    pub struct BackgroundConnect<CF, S> {
        future: CF,
        shared: Weak<Mutex<Shared<S>>>,
    }

    impl<CF, S, E> Future for BackgroundConnect<CF, S>
    where
        CF: Future<Output = Result<S, E>> + Unpin,
    {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            match ready!(Pin::new(&mut self.future).poll(cx)) {
                Ok(svc) => {
                    if let Some(shared) = self.shared.upgrade() {
                        if let Ok(mut locked) = shared.lock() {
                            locked.put(svc);
                        }
                    }
                    Poll::Ready(())
                }
                Err(_e) => Poll::Ready(()),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::convert::Infallible;
        use std::future::{self, Ready};

        type MockFuture = Ready<Result<usize, Infallible>>;

        #[derive(Clone)]
        struct Inline;

        impl hyper::rt::Executor<BackgroundConnect<MockFuture, usize>> for Inline {
            fn execute(&self, mut future: BackgroundConnect<MockFuture, usize>) {
                let shared = future.shared.upgrade().unwrap();
                assert!(shared.try_lock().is_ok(), "executor was called under the cache lock");
                let cx = &mut task::Context::from_waker(Waker::noop());
                assert!(Pin::new(&mut future).poll(cx).is_ready());
            }
        }

        struct Make {
            calls: usize,
            ready: bool,
        }

        impl Service<()> for Make {
            type Response = usize;
            type Error = Infallible;
            type Future = MockFuture;

            fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
                self.ready = true;
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: ()) -> Self::Future {
                assert!(std::mem::take(&mut self.ready));
                self.calls += 1;
                future::ready(Ok(self.calls))
            }
        }

        #[test]
        fn inline_executor_and_ready_connector_handoff() {
            let mut cache = builder().executor(Inline).build(Make { calls: 0, ready: false });
            let cx = &mut task::Context::from_waker(Waker::noop());
            assert!(matches!(cache.poll_ready(cx), Poll::Ready(Ok(()))));
            let first = match Pin::new(&mut cache.call(())).poll(cx) {
                Poll::Ready(Ok(svc)) => svc,
                _ => panic!("first connection expected"),
            };
            assert!(matches!(cache.poll_ready(cx), Poll::Ready(Ok(()))));
            drop(first);

            let reused = match Pin::new(&mut cache.call(())).poll(cx) {
                Poll::Ready(Ok(svc)) => svc,
                _ => panic!("cached connection expected"),
            };
            assert_eq!(*reused.inner(), 1);
            assert!(!cache.connector.ready);
            assert_eq!(cache.shared.lock().unwrap().services, [2]);
        }

        #[test]
        fn middle_cancel_and_reserved_cancel_preserve_fifo_and_reuse() {
            let cache = builder().build(Make { calls: 0, ready: false });
            let mut shared = cache.shared.lock().unwrap();
            let first = shared.push_waiter();
            let canceled = shared.push_waiter();
            let third = shared.push_waiter();
            shared.cancel_waiter(canceled);
            shared.put(7);
            shared.put(8);
            assert_eq!(shared.take_reserved(canceled), None);
            assert_eq!(shared.take_reserved(third), Some(8));
            let later = shared.push_waiter();
            shared.cancel_waiter(first);
            assert_eq!(shared.take_reserved(later), Some(7));
            assert!(shared.take_reserved(first).is_none());
            shared.put(9);
            assert_eq!(shared.take_available(), Some(9));
        }

        #[test]
        fn caller_pruning_releases_the_idle_burst() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            struct Entry(usize, Arc<AtomicUsize>);
            impl Drop for Entry {
                fn drop(&mut self) {
                    self.1.fetch_add(1, Ordering::Relaxed);
                }
            }

            struct MakeEntry(Arc<AtomicUsize>);
            impl Service<()> for MakeEntry {
                type Response = Entry;
                type Error = Infallible;
                type Future = Ready<Result<Entry, Infallible>>;

                fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
                    Poll::Ready(Ok(()))
                }

                fn call(&mut self, _: ()) -> Self::Future {
                    future::ready(Ok(Entry(0, Arc::clone(&self.0))))
                }
            }

            let dropped = Arc::new(AtomicUsize::new(0));
            let mut cache = builder().build(MakeEntry(Arc::clone(&dropped)));
            for id in 0..1024 {
                cache.shared.lock().unwrap().put(Entry(id, Arc::clone(&dropped)));
            }
            assert_eq!(dropped.load(Ordering::Relaxed), 0);
            cache.retain(|entry| entry.0 < 16);
            assert_eq!(dropped.load(Ordering::Relaxed), 1008);
            cache.retain(|_| false);
            assert!(cache.is_empty());
            assert_eq!(dropped.load(Ordering::Relaxed), 1024);
        }

        #[test]
        fn retain_does_not_turn_a_reserved_cache_hit_into_an_unready_connect() {
            let mut cache = builder().build(Make { calls: 0, ready: false });
            cache.shared.lock().unwrap().put(42);
            let cx = &mut task::Context::from_waker(Waker::noop());
            assert!(matches!(cache.poll_ready(cx), Poll::Ready(Ok(()))));
            cache.retain(|_| false);
            let result = Pin::new(&mut cache.call(())).poll(cx);
            assert!(matches!(result, Poll::Ready(Ok(svc)) if *svc.inner() == 42));
            assert!(cache.is_empty());
            assert_eq!(cache.connector.calls, 0);
        }
    }
}

mod events {
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct Ignore;

    #[derive(Clone, Debug)]
    pub struct WithExecutor<E>(pub(super) E);

    pub trait Events<CF> {
        fn on_race_lost(&self, fut: CF);
    }

    impl<CF> Events<CF> for Ignore {
        fn on_race_lost(&self, _fut: CF) {}
    }

    impl<E, CF> Events<CF> for WithExecutor<E>
    where
        E: hyper::rt::Executor<CF>,
    {
        fn on_race_lost(&self, fut: CF) {
            self.0.execute(fut);
        }
    }
}


