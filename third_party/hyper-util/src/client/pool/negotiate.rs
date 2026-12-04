//! Negotiate a pool of services
//!
//! The negotiate pool allows for a service that can decide between two service
//! types based on an intermediate return value. It differs from typical
//! routing since it doesn't depend on the request, but the response.
//!
//! The original use case is support ALPN upgrades to HTTP/2, with a fallback
//! to HTTP/1.
//!
//! # Example
//!
//! ```rust,ignore
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! # struct Conn;
//! # impl Conn { fn negotiated_protocol(&self) -> &[u8] { b"h2" } }
//! # let some_tls_connector = tower::service::service_fn(|_| async move {
//! #     Ok::<_, std::convert::Infallible>(Conn)
//! # });
//! # let http1_layer = tower::layer::layer_fn(|s| s);
//! # let http2_layer = tower::layer::layer_fn(|s| s);
//! let mut pool = hyper_util::client::pool::negotiate::builder()
//!     .connect(some_tls_connector)
//!     .inspect(|c| c.negotiated_protocol() == b"h2")
//!     .fallback(http1_layer)
//!     .upgrade(http2_layer)
//!     .build();
//!
//! // connect
//! let mut svc = pool.call(http::Uri::from_static("https://hyper.rs")).await?;
//! svc.ready().await;
//!
//! // http1 or http2 is now set up
//! # let some_http_req = http::Request::new(());
//! let resp = svc.call(some_http_req).await?;
//! # Ok(())
//! # }
//! ```

pub use self::internal::builder;

#[cfg(docsrs)]
pub use self::internal::Builder;
#[cfg(docsrs)]
pub use self::internal::Negotiate;
#[cfg(docsrs)]
pub use self::internal::Negotiated;

mod internal {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, Weak};
    use std::task::{self, Poll, ready};

    use pin_project_lite::pin_project;
    use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
    use tower_layer::Layer;
    use tower_service::Service;

    type BoxError = Box<dyn std::error::Error + Send + Sync>;

    /// A negotiating pool over an inner make service.
    ///
    /// Created with [`builder()`].
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Clone)]
    pub struct Negotiate<L, R> {
        left: L,
        right: R,
        handoff: Arc<AsyncMutex<()>>,
    }

    /// A negotiated service returned by [`Negotiate`].
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Clone, Debug)]
    pub enum Negotiated<L, R> {
        #[doc(hidden)]
        Fallback(L),
        #[doc(hidden)]
        Upgraded(R),
    }

    pin_project! {
        pub struct Negotiating<Dst, L, R>
        where
            L: Service<Dst>,
            R: Service<()>,
        {
            #[pin]
            state: State<Dst, L::Future, R::Future>,
            left: L,
            right: R,
        }
    }

    type Turn = Pin<Box<dyn Future<Output = OwnedMutexGuard<()>> + Send>>;

    pin_project! {
        #[project = StateProj]
        enum State<Dst, FL, FR> {
            AcquireEager { acquire: Turn, dst: Option<Dst> },
            ReadyEager { dst: Option<Dst>, turn: Option<OwnedMutexGuard<()>> },
            Eager {
                #[pin]
                future: FR,
                dst: Option<Dst>,
                _turn: OwnedMutexGuard<()>,
            },
            ReadyFallback { dst: Option<Dst> },
            Fallback {
                #[pin]
                future: FL,
            },
            ReadyUpgrade { turn: Arc<OwnedMutexGuard<()>> },
            Upgrade {
                #[pin]
                future: FR,
                _turn: Arc<OwnedMutexGuard<()>>,
            },
            Done,
        }
    }

    pin_project! {
        #[project = NegotiatedProj]
        pub enum NegotiatedFuture<L, R> {
            Fallback {
                #[pin]
                future: L
            },
            Upgraded {
                #[pin]
                future: R
            },
        }
    }

    /// A builder to configure a `Negotiate`.
    ///
    /// # Unnameable
    ///
    /// This type is normally unnameable, forbidding naming of the type within
    /// code. The type is exposed in the documentation to show which methods
    /// can be publicly called.
    #[derive(Debug)]
    pub struct Builder<C, I, L, R> {
        connect: C,
        inspect: I,
        fallback: L,
        upgrade: R,
    }

    #[derive(Debug)]
    pub struct WantsConnect;
    #[derive(Debug)]
    pub struct WantsInspect;
    #[derive(Debug)]
    pub struct WantsFallback;
    #[derive(Debug)]
    pub struct WantsUpgrade;

    /// Start a builder to construct a `Negotiate` pool.
    pub fn builder() -> Builder<WantsConnect, WantsInspect, WantsFallback, WantsUpgrade> {
        Builder {
            connect: WantsConnect,
            inspect: WantsInspect,
            fallback: WantsFallback,
            upgrade: WantsUpgrade,
        }
    }

    impl<C, I, L, R> Builder<C, I, L, R> {
        /// Provide the initial connector.
        pub fn connect<CC>(self, connect: CC) -> Builder<CC, I, L, R> {
            Builder {
                connect,
                inspect: self.inspect,
                fallback: self.fallback,
                upgrade: self.upgrade,
            }
        }

        /// Provide the inspector that determines the result of the negotiation.
        pub fn inspect<II>(self, inspect: II) -> Builder<C, II, L, R> {
            Builder {
                connect: self.connect,
                inspect,
                fallback: self.fallback,
                upgrade: self.upgrade,
            }
        }

        /// Provide the layer to fallback to if negotiation fails.
        pub fn fallback<LL>(self, fallback: LL) -> Builder<C, I, LL, R> {
            Builder {
                connect: self.connect,
                inspect: self.inspect,
                fallback,
                upgrade: self.upgrade,
            }
        }

        /// Provide the layer to upgrade to if negotiation succeeds.
        pub fn upgrade<RR>(self, upgrade: RR) -> Builder<C, I, L, RR> {
            Builder {
                connect: self.connect,
                inspect: self.inspect,
                fallback: self.fallback,
                upgrade,
            }
        }

        /// Build the `Negotiate` pool.
        pub fn build<Dst>(self) -> Negotiate<L::Service, R::Service>
        where
            C: Service<Dst>,
            C::Error: Into<BoxError>,
            L: Layer<Inspector<C, C::Response, I>>,
            L::Service: Service<Dst> + Clone,
            <L::Service as Service<Dst>>::Error: Into<BoxError>,
            R: Layer<Inspected<C::Response>>,
            R::Service: Service<()> + Clone,
            <R::Service as Service<()>>::Error: Into<BoxError>,
            I: Fn(&C::Response) -> bool + Clone,
        {
            let Builder {
                connect,
                inspect,
                fallback,
                upgrade,
            } = self;

            let slot = Arc::new(Mutex::new(None));
            let handoff = Arc::new(AsyncMutex::new(()));
            let wrapped = Inspector {
                svc: connect,
                inspect,
                slot: slot.clone(),
                handoff: handoff.clone(),
            };
            let left = fallback.layer(wrapped);

            let right = upgrade.layer(Inspected { slot });

            Negotiate { left, right, handoff }
        }
    }

    impl<L, R> Negotiate<L, R> {
        /// Get a mutable reference to the fallback service.
        pub fn fallback_mut(&mut self) -> &mut L {
            &mut self.left
        }

        /// Get a mutable reference to the upgrade service.
        pub fn upgrade_mut(&mut self) -> &mut R {
            &mut self.right
        }
    }

    impl<L, R, Target> Service<Target> for Negotiate<L, R>
    where
        L: Service<Target> + Clone,
        L::Error: Into<BoxError>,
        R: Service<()> + Clone,
        R::Error: Into<BoxError>,
    {
        type Response = Negotiated<L::Response, R::Response>;
        type Error = BoxError;
        type Future = Negotiating<Target, L, R>;

        fn poll_ready(&mut self, _cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            // Only the selected branch needs to reserve capacity. Do not wait
            // for a fallback connector when a reusable upgrade is available.
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, dst: Target) -> Self::Future {
            let left = self.left.clone();
            let right = self.right.clone();
            Negotiating {
                state: State::AcquireEager {
                    acquire: Box::pin(self.handoff.clone().lock_owned()),
                    dst: Some(dst),
                },
                left: std::mem::replace(&mut self.left, left),
                right: std::mem::replace(&mut self.right, right),
            }
        }
    }

    impl<Dst, L, R> Future for Negotiating<Dst, L, R>
    where
        L: Service<Dst>,
        L::Error: Into<BoxError>,
        R: Service<()>,
        R::Error: Into<BoxError>,
    {
        type Output = Result<Negotiated<L::Response, R::Response>, BoxError>;

        fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            let mut me = self.project();
            loop {
                match me.state.as_mut().project() {
                    StateProj::AcquireEager { acquire, dst } => {
                        let turn = ready!(acquire.as_mut().poll(cx));
                        let dst = dst.take();
                        me.state.set(State::ReadyEager { dst, turn: Some(turn) });
                    }
                    StateProj::ReadyEager { dst, turn } => {
                        if let Err(err) = ready!(me.right.poll_ready(cx)) {
                            me.state.set(State::Done);
                            return Poll::Ready(Err(err.into()));
                        }
                        let future = me.right.call(());
                        let dst = dst.take();
                        let turn = turn.take().expect("eager call owns the handoff turn");
                        me.state.set(State::Eager { future, dst, _turn: turn });
                    }
                    StateProj::Eager { future, dst, .. } => match ready!(future.poll(cx)) {
                        Ok(out) => {
                            me.state.set(State::Done);
                            return Poll::Ready(Ok(Negotiated::Upgraded(out)));
                        }
                        Err(err) => {
                            let err = err.into();
                            if matches!(UseOther::find(&*err), Some(UseOther::Empty)) {
                                let dst = dst.take();
                                me.state.set(State::ReadyFallback { dst });
                            } else {
                                me.state.set(State::Done);
                                return Poll::Ready(Err(err));
                            }
                        }
                    },
                    StateProj::ReadyFallback { dst } => {
                        if let Err(err) = ready!(me.left.poll_ready(cx)) {
                            me.state.set(State::Done);
                            return Poll::Ready(Err(err.into()));
                        }
                        let future = me.left.call(dst.take().expect("fallback needs the destination"));
                        me.state.set(State::Fallback { future });
                    }
                    StateProj::Fallback { future } => match ready!(future.poll(cx)) {
                        Ok(out) => {
                            me.state.set(State::Done);
                            return Poll::Ready(Ok(Negotiated::Fallback(out)));
                        }
                        Err(err) => {
                            let err = err.into();
                            if let Some(UseOther::Upgrade(turn)) = UseOther::find(&*err) {
                                me.state.set(State::ReadyUpgrade { turn: turn.clone() });
                            } else {
                                me.state.set(State::Done);
                                return Poll::Ready(Err(err));
                            }
                        }
                    },
                    StateProj::ReadyUpgrade { turn } => {
                        if let Err(err) = ready!(me.right.poll_ready(cx)) {
                            me.state.set(State::Done);
                            return Poll::Ready(Err(err.into()));
                        }
                        let future = me.right.call(());
                        let turn = turn.clone();
                        me.state.set(State::Upgrade { future, _turn: turn });
                    }
                    StateProj::Upgrade { future, .. } => match ready!(future.poll(cx)) {
                        Ok(out) => {
                            me.state.set(State::Done);
                            return Poll::Ready(Ok(Negotiated::Upgraded(out)));
                        }
                        Err(err) => {
                            me.state.set(State::Done);
                            return Poll::Ready(Err(err.into()));
                        }
                    },
                    StateProj::Done => panic!("negotiation polled after completion"),
                }
            }
        }
    }

    impl<L, R> Negotiated<L, R> {
        // Could be useful?
        #[cfg(test)]
        pub(super) fn is_fallback(&self) -> bool {
            matches!(self, Negotiated::Fallback(_))
        }

        #[cfg(test)]
        pub(super) fn is_upgraded(&self) -> bool {
            matches!(self, Negotiated::Upgraded(_))
        }

        // TODO: are these the correct methods? Or .as_ref().fallback(), etc?

        /// Get a reference to the fallback service if this is it.
        pub fn fallback_ref(&self) -> Option<&L> {
            if let Negotiated::Fallback(left) = self {
                Some(left)
            } else {
                None
            }
        }

        /// Get a mutable reference to the fallback service if this is it.
        pub fn fallback_mut(&mut self) -> Option<&mut L> {
            if let Negotiated::Fallback(left) = self {
                Some(left)
            } else {
                None
            }
        }

        /// Get a reference to the upgraded service if this is it.
        pub fn upgraded_ref(&self) -> Option<&R> {
            if let Negotiated::Upgraded(right) = self {
                Some(right)
            } else {
                None
            }
        }

        /// Get a mutable reference to the upgraded service if this is it.
        pub fn upgraded_mut(&mut self) -> Option<&mut R> {
            if let Negotiated::Upgraded(right) = self {
                Some(right)
            } else {
                None
            }
        }
    }

    impl<L, R, Req, Res, E> Service<Req> for Negotiated<L, R>
    where
        L: Service<Req, Response = Res, Error = E>,
        R: Service<Req, Response = Res, Error = E>,
    {
        type Response = Res;
        type Error = E;
        type Future = NegotiatedFuture<L::Future, R::Future>;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            match self {
                Negotiated::Fallback(s) => s.poll_ready(cx),
                Negotiated::Upgraded(s) => s.poll_ready(cx),
            }
        }

        fn call(&mut self, req: Req) -> Self::Future {
            match self {
                Negotiated::Fallback(s) => NegotiatedFuture::Fallback {
                    future: s.call(req),
                },
                Negotiated::Upgraded(s) => NegotiatedFuture::Upgraded {
                    future: s.call(req),
                },
            }
        }
    }

    impl<L, R, Out> Future for NegotiatedFuture<L, R>
    where
        L: Future<Output = Out>,
        R: Future<Output = Out>,
    {
        type Output = Out;

        fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            match self.project() {
                NegotiatedProj::Fallback { future } => future.poll(cx),
                NegotiatedProj::Upgraded { future } => future.poll(cx),
            }
        }
    }

    // ===== internal =====

    type Slot<S> = Arc<Mutex<Option<(Weak<OwnedMutexGuard<()>>, S)>>>;

    pub struct Inspector<M, S, I> {
        svc: M,
        inspect: I,
        slot: Slot<S>,
        handoff: Arc<AsyncMutex<()>>,
    }

    pin_project! {
        pub struct InspectFuture<F, S, I> {
            #[pin]
            future: F,
            inspect: I,
            slot: Slot<S>,
            handoff: Arc<AsyncMutex<()>>,
            acquired: Option<(S, Turn)>,
        }
    }

    impl<M: Clone, S, I: Clone> Clone for Inspector<M, S, I> {
        fn clone(&self) -> Self {
            Self {
                svc: self.svc.clone(),
                inspect: self.inspect.clone(),
                slot: self.slot.clone(),
                handoff: self.handoff.clone(),
            }
        }
    }

    impl<M, S, I, Target> Service<Target> for Inspector<M, S, I>
    where
        M: Service<Target, Response = S>,
        M::Error: Into<BoxError>,
        I: Clone + Fn(&S) -> bool,
    {
        type Response = M::Response;
        type Error = BoxError;
        type Future = InspectFuture<M::Future, S, I>;

        fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.svc.poll_ready(cx).map_err(Into::into)
        }

        fn call(&mut self, dst: Target) -> Self::Future {
            InspectFuture {
                future: self.svc.call(dst),
                inspect: self.inspect.clone(),
                slot: self.slot.clone(),
                handoff: self.handoff.clone(),
                acquired: None,
            }
        }
    }

    impl<F, I, S, E> Future for InspectFuture<F, S, I>
    where
        F: Future<Output = Result<S, E>>,
        E: Into<BoxError>,
        I: Fn(&S) -> bool,
    {
        type Output = Result<S, BoxError>;

        fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
            let me = self.project();
            if me.acquired.is_none() {
                let s = ready!(me.future.poll(cx)).map_err(Into::into)?;
                if !(me.inspect)(&s) {
                    return Poll::Ready(Ok(s));
                }
                *me.acquired = Some((s, Box::pin(me.handoff.clone().lock_owned())));
            }
            let turn = Arc::new(ready!(me.acquired.as_mut().unwrap().1.as_mut().poll(cx)));
            let (s, _) = me.acquired.take().unwrap();
            // The sentinel carries the exclusive turn through arbitrary async
            // fallback layers. No eager probe or other publisher can take the
            // slot until the associated retry has completed or been canceled.
            let previous = me.slot.lock().unwrap().replace((Arc::downgrade(&turn), s));
            drop(previous);
            Poll::Ready(Err(UseOther::Upgrade(turn).into()))
        }
    }

    pub struct Inspected<S> {
        slot: Slot<S>,
    }

    impl<S, Target> Service<Target> for Inspected<S> {
        type Response = S;
        type Error = BoxError;
        type Future = std::future::Ready<Result<S, BoxError>>;

        fn poll_ready(&mut self, _cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _dst: Target) -> Self::Future {
            let slot = self.slot.lock().unwrap().take();
            let s = match slot {
                Some((turn, s)) if turn.strong_count() != 0 => Ok(s),
                _ => Err(UseOther::Empty.into()),
            };
            std::future::ready(s)
        }
    }

    impl<S> Clone for Inspected<S> {
        fn clone(&self) -> Inspected<S> {
            Inspected {
                slot: self.slot.clone(),
            }
        }
    }

    #[derive(Debug)]
    enum UseOther {
        Empty,
        Upgrade(Arc<OwnedMutexGuard<()>>),
    }

    impl std::fmt::Display for UseOther {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("sentinel error; using other")
        }
    }

    impl std::error::Error for UseOther {}

    impl UseOther {
        fn find<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
            let mut source = Some(err);
            while let Some(err) = source {
                if let Some(route) = err.downcast_ref::<UseOther>() {
                    return Some(route);
                }
                source = err.source();
            }
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::convert::Infallible;
        use std::future::{self, Ready};
        use std::task::Waker;
        use tower_layer::layer_fn;

        #[derive(Clone)]
        struct Connect;

        impl Service<u8> for Connect {
            type Response = u8;
            type Error = Infallible;
            type Future = Ready<Result<u8, Infallible>>;

            fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, target: u8) -> Self::Future {
                future::ready(Ok(target))
            }
        }

        #[derive(Clone)]
        struct Delayed<S>(S);

        impl<S> Service<u8> for Delayed<S>
        where
            S: Service<u8, Response = u8, Error = BoxError>,
            S::Future: 'static,
        {
            type Response = u8;
            type Error = BoxError;
            type Future = Pin<Box<dyn Future<Output = Result<u8, BoxError>>>>;

            fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), BoxError>> {
                self.0.poll_ready(cx)
            }

            fn call(&mut self, target: u8) -> Self::Future {
                let future = self.0.call(target);
                Box::pin(async move {
                    let out = future.await;
                    let mut yielded = false;
                    future::poll_fn(|cx| {
                        if std::mem::replace(&mut yielded, true) {
                            Poll::Ready(())
                        } else {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    }).await;
                    out
                })
            }
        }

        struct ReadyRight<S> {
            inner: S,
            ready: bool,
            cached: Option<u8>,
        }

        impl<S: Clone> Clone for ReadyRight<S> {
            fn clone(&self) -> Self {
                Self { inner: self.inner.clone(), ready: false, cached: self.cached }
            }
        }

        impl<S: Service<(), Response = u8, Error = BoxError>> Service<()> for ReadyRight<S>
        where
            S::Future: 'static,
        {
            type Response = u8;
            type Error = BoxError;
            type Future = Pin<Box<dyn Future<Output = Result<u8, BoxError>>>>;

            fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), BoxError>> {
                if self.cached.is_none() {
                    ready!(self.inner.poll_ready(cx))?;
                }
                self.ready = true;
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: ()) -> Self::Future {
                assert!(std::mem::take(&mut self.ready), "exact right instance must be readied");
                match self.cached {
                    Some(value) => Box::pin(future::ready(Ok(value))),
                    None => Box::pin(self.inner.call(())),
                }
            }
        }

        #[test]
        fn concurrent_handoffs_keep_targets_and_release_completed_turn() {
            let mut first = builder().connect(Connect).inspect(|_: &u8| true)
                .fallback(layer_fn(Delayed))
                .upgrade(layer_fn(|inner| ReadyRight { inner, ready: false, cached: None }))
                .build();
            let mut second = first.clone();
            let cx = &mut task::Context::from_waker(Waker::noop());
            let mut a = Box::pin(first.call(17));
            let mut b = Box::pin(second.call(31));
            assert!(a.as_mut().poll(cx).is_pending());
            assert!(b.as_mut().poll(cx).is_pending());
            assert!(matches!(a.as_mut().poll(cx), Poll::Ready(Ok(Negotiated::Upgraded(17)))));
            assert!(b.as_mut().poll(cx).is_pending());
            assert!(matches!(b.as_mut().poll(cx), Poll::Ready(Ok(Negotiated::Upgraded(31)))));
        }

        #[test]
        fn canceling_a_published_handoff_does_not_route_it_to_another_caller() {
            let mut first = builder().connect(Connect).inspect(|_: &u8| true)
                .fallback(layer_fn(Delayed))
                .upgrade(layer_fn(|inner| ReadyRight { inner, ready: false, cached: None }))
                .build();
            let cx = &mut task::Context::from_waker(Waker::noop());
            let mut canceled = Box::pin(first.call(17));
            assert!(canceled.as_mut().poll(cx).is_pending());
            drop(canceled);
            let mut next = Box::pin(first.call(31));
            assert!(next.as_mut().poll(cx).is_pending());
            assert!(matches!(next.as_mut().poll(cx), Poll::Ready(Ok(Negotiated::Upgraded(31)))));
        }

        #[test]
        fn reused_upgrade_does_not_poll_fallback() {
            #[derive(Clone)]
            struct Unavailable;

            impl Service<u8> for Unavailable {
                type Response = u8;
                type Error = Infallible;
                type Future = Ready<Result<u8, Infallible>>;

                fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Infallible>> {
                    panic!("falling back when a cached upgrade was ready")
                }

                fn call(&mut self, _: u8) -> Self::Future {
                    unreachable!()
                }
            }

            let mut pool = builder().connect(Unavailable).inspect(|_: &u8| true)
                .fallback(layer_fn(|inner| inner))
                .upgrade(layer_fn(|inner| ReadyRight { inner, ready: false, cached: Some(17) }))
                .build();
            let cx = &mut task::Context::from_waker(Waker::noop());
            assert!(matches!(pool.poll_ready(cx), Poll::Ready(Ok(()))));
            assert!(matches!(Box::pin(pool.call(3)).as_mut().poll(cx), Poll::Ready(Ok(Negotiated::Upgraded(17)))));
        }
    }
}


