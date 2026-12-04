use super::connection::{Floating, Idle, Live};
use crate::connection::{ConnectOptions, Connection};
use crate::database::Database;
use crate::error::Error;
use crate::pool::{CloseEvent, PoolDeadline, PoolOptions};
use crate::sync::{AsyncSemaphore, AsyncSemaphoreReleaser};
use crossbeam_queue::ArrayQueue;

use std::cmp;
use std::future::{self, Future};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::logger::private_level_filter_to_trace_level;
use crate::pool::options::PoolConnectionMetadata;
use crate::private_tracing_dynamic_event;
use futures_util::future::{self as futures, Either};
use tracing::Level;

pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct PoolInner<DB: Database> {
    pub(super) connect_options: RwLock<Arc<<DB::Connection as Connection>::Options>>,
    idle_conns: ArrayQueue<Idle<DB>>,
    semaphore: Arc<AsyncSemaphore>,
    // In a child, the checkout semaphore contains only permits for its own idle sessions.
    // Capacity for new sessions (including in descendants) is reserved independently.
    allocation: Option<Arc<AsyncSemaphore>>,
    pub(super) size: AtomicU32,
    num_idle: AtomicUsize,
    is_closed: AtomicBool,
    on_closed: event_listener::Event,
    on_progress: event_listener::Event,
    children: Mutex<Vec<Weak<Self>>>,
    pub(super) options: PoolOptions<DB>,
    pub(crate) acquire_time_level: Option<Level>,
    pub(crate) acquire_slow_level: Option<Level>,
}

impl<DB: Database> PoolInner<DB> {
    pub(super) fn new_arc(
        options: PoolOptions<DB>,
        connect_options: <DB::Connection as Connection>::Options,
    ) -> Arc<Self> {
        let capacity = options.max_connections as usize;
        let allocation = options.parent_pool.as_ref().map(|parent| {
            assert!(options.max_connections <= parent.options().max_connections);
            assert_eq!(options.fair, parent.options().fair);
            Arc::new(AsyncSemaphore::new(options.fair, capacity))
        });

        let semaphore_capacity = if allocation.is_some() { 0 } else { capacity };
        let pool = Arc::new(Self {
            connect_options: RwLock::new(Arc::new(connect_options)),
            idle_conns: ArrayQueue::new(capacity),
            semaphore: Arc::new(AsyncSemaphore::new(options.fair, semaphore_capacity)),
            allocation,
            size: AtomicU32::new(0),
            num_idle: AtomicUsize::new(0),
            is_closed: AtomicBool::new(false),
            on_closed: event_listener::Event::new(),
            on_progress: event_listener::Event::new(),
            children: Mutex::new(Vec::new()),
            acquire_time_level: private_level_filter_to_trace_level(options.acquire_time_level),
            acquire_slow_level: private_level_filter_to_trace_level(options.acquire_slow_level),
            options,
        });

        if let Some(parent) = pool.parent() {
            let mut children = parent.children.lock().expect("child registry poisoned");
            if parent.is_closed() {
                pool.mark_closed();
            } else {
                children.retain(|child| child.strong_count() != 0);
                children.push(Arc::downgrade(&pool));
            }
        }
        pool
    }

    pub(super) fn size(&self) -> u32 {
        self.size.load(Ordering::Acquire)
    }

    pub(super) fn num_idle(&self) -> usize {
        // ArrayQueue::len() waits for its pointers to stabilize under contention.
        self.num_idle.load(Ordering::Acquire)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::Acquire) || self.parent().is_some_and(Self::is_closed)
    }

    fn mark_closed(&self) {
        self.is_closed.store(true, Ordering::Release);
        self.on_closed.notify(usize::MAX);
    }

    fn live_children(&self) -> Vec<Arc<Self>> {
        self.children
            .lock()
            .expect("child registry poisoned")
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    pub(super) fn close(self: &Arc<Self>) -> impl Future<Output = ()> + '_ {
        self.mark_closed();

        let children = self.live_children();
        let descendants: Vec<_> = children
            .iter()
            .map(|child| child.closed_subtree())
            .collect();

        async move {
            // Drive idle cleanup on every pool even if one pool still has checked-out
            // connections. A cancelled caller does not own a one-time shutdown token.
            futures::join(self.drain_closed(), futures::join_all(descendants)).await;
        }
    }

    fn closed_subtree(self: &Arc<Self>) -> futures_core::future::BoxFuture<'static, ()> {
        self.mark_closed();
        let descendants: Vec<_> = self
            .live_children()
            .iter()
            .map(|child| child.closed_subtree())
            .collect();
        let pool = Arc::clone(self);
        Box::pin(async move {
            futures::join(pool.drain_closed(), futures::join_all(descendants)).await;
        })
    }

    async fn drain_closed(self: &Arc<Self>) {
        loop {
            let progress = self.on_progress.listen();

            // The checked-out/return paths may still hold permits. Do not wait for those
            // before taking the idle queue; size counts an idle session until close finishes.
            while let Some(idle) = self.remove_idle() {
                let guard = DecrementSizeGuard::for_close(Arc::clone(self));
                let _ = crate::rt::timeout(CLEANUP_TIMEOUT, idle.live.raw.close()).await;
                // Drop the underlying session's loan before publishing the size decrease.
                drop(idle.live.loan);
                drop(guard);
            }

            if self.size() == 0 {
                // Root permits can also be on loan to a descendant. In a child the
                // allocation semaphore accounts for every loan through that child.
                let _all = self
                    .capacity_semaphore()
                    .acquire(self.options.max_connections)
                    .await;
                return;
            }

            progress.await;
        }
    }

    pub(crate) fn close_event(&self) -> CloseEvent {
        self.close_event_after_listen(|| {})
    }

    fn close_event_after_listen(&self, after_listen: impl FnOnce()) -> CloseEvent {
        // A close notification is not retained for events that listen after it.
        let listener = self.on_closed.listen();
        after_listen();
        CloseEvent {
            listener: (!self.is_closed()).then_some(listener),
        }
    }

    fn parent(&self) -> Option<&Self> {
        self.options
            .parent_pool
            .as_ref()
            .map(|pool| pool.0.as_ref())
    }

    fn capacity_semaphore(&self) -> &Arc<AsyncSemaphore> {
        self.allocation.as_ref().unwrap_or(&self.semaphore)
    }

    // Leaf-to-root ordering is consistent across overlapping ancestor paths. Holding a loan
    // does not keep a PoolInner alive (idle sessions are stored inside that same PoolInner).
    async fn borrow_capacity(&self) -> CapacityLoan {
        let mut loan = CapacityLoan::default();
        let mut level = Some(self);
        while let Some(pool) = level {
            let semaphore = pool.capacity_semaphore();
            loan.push(semaphore, semaphore.acquire(1).await);
            level = pool.parent();
        }
        loan
    }

    async fn child_resource(&self) -> Either<AsyncSemaphoreReleaser<'_>, CapacityLoan> {
        // Drop the losing waiter before using the selected resource.
        match futures::select(
            pin!(self.semaphore.acquire(1)),
            pin!(self.borrow_capacity()),
        )
        .await
        {
            Either::Left((permit, _)) => Either::Left(permit),
            Either::Right((loan, _)) => Either::Right(loan),
        }
    }

    fn try_borrow_capacity(&self) -> Option<CapacityLoan> {
        let mut loan = CapacityLoan::default();
        let mut level = Some(self);
        while let Some(pool) = level {
            let semaphore = pool.capacity_semaphore();
            loan.push(semaphore, semaphore.try_acquire(1)?);
            level = pool.parent();
        }
        Some(loan)
    }

    #[inline]
    pub(super) fn try_acquire(self: &Arc<Self>) -> Option<Floating<DB, Idle<DB>>> {
        if self.is_closed() {
            return None;
        }

        let permit = self.semaphore.try_acquire(1)?;
        let conn = self.pop_idle(permit).ok()?;
        if self.is_closed() {
            None
        } else {
            Some(conn)
        }
    }

    fn remove_idle(&self) -> Option<Idle<DB>> {
        let idle = self.idle_conns.pop()?;
        // Increment takes place before the queue push (see release_idle). Keep the
        // defensive saturation and bounded maintenance scan from the earlier fix.
        let _ = self
            .num_idle
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            });
        Some(idle)
    }

    fn pop_idle<'a>(
        self: &'a Arc<Self>,
        permit: AsyncSemaphoreReleaser<'a>,
    ) -> Result<Floating<DB, Idle<DB>>, AsyncSemaphoreReleaser<'a>> {
        if let Some(idle) = self.remove_idle() {
            Ok(Floating::from_idle(idle, Arc::clone(self), permit))
        } else {
            Err(permit)
        }
    }

    pub(super) fn release(&self, floating: Floating<DB, Live<DB>>) {
        self.release_idle(floating.into_idle());
    }

    fn release_idle(&self, floating: Floating<DB, Idle<DB>>) {
        let Floating { inner: idle, guard } = floating;

        // Increment before publishing the idle connection; a concurrent pop then
        // always sees a corresponding increment.
        self.num_idle.fetch_add(1, Ordering::AcqRel);

        if self.idle_conns.push(idle).is_err() {
            panic!("BUG: connection queue overflow in release_idle()");
        }

        // Make the idle session discoverable before waking checkout and close waiters.
        guard.release_permit();
        self.on_progress.notify(usize::MAX);
    }

    fn try_increment_size(self: &Arc<Self>, limit: u32) -> Option<DecrementSizeGuard<DB>> {
        self.size
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |size| {
                if self.is_closed() {
                    return None;
                }

                size.checked_add(1).filter(|size| *size <= limit)
            })
            .ok()?;

        Some(DecrementSizeGuard::new_permit(Arc::clone(self)))
    }

    pub(super) async fn acquire(self: &Arc<Self>) -> Result<Floating<DB, Live<DB>>, Error> {
        self.acquire_before(PoolDeadline::after(self.options.acquire_timeout))
            .await
    }

    pub(super) async fn acquire_before(
        self: &Arc<Self>,
        deadline: PoolDeadline,
    ) -> Result<Floating<DB, Live<DB>>, Error> {
        let acquire_started_at = Instant::now();
        let acquired = self
            .close_event()
            .do_until(deadline.run(async {
                loop {
                    // Prefer an idle checkout before requesting new capacity from the parent.
                    let permit = if self.allocation.is_some() {
                        match self.child_resource().await {
                            Either::Left(permit) => permit,
                            Either::Right(loan) => {
                                // An idle connection can arrive after the local future was polled.
                                if let Some(idle) = self.try_acquire() {
                                    drop(loan);
                                    if let Ok(live) = check_idle_conn(idle, &self.options).await {
                                        return Ok(live);
                                    }
                                    continue;
                                }

                                let guard = self
                                    .try_increment_size(self.options.max_connections)
                                    .ok_or(Error::PoolClosed)?;
                                return self.connect(deadline, guard, Some(loan)).await;
                            }
                        }
                    } else {
                        self.semaphore.acquire(1).await
                    };

                    match self.pop_idle(permit) {
                        Ok(conn) => {
                            if let Ok(live) = check_idle_conn(conn, &self.options).await {
                                return Ok(live);
                            }
                            // A rejected idle connection releases its accounting before we
                            // retry, so another idle session can be used without reconnecting.
                        }
                        Err(permit) if self.allocation.is_none() => {
                            let guard = self
                                .try_increment_size(self.options.max_connections)
                                .ok_or(Error::PoolClosed)?;
                            permit.disarm();
                            return self.connect(deadline, guard, None).await;
                        }
                        Err(_) => {
                            // Only shutdown can drain the idle queue independently of its semaphore.
                            return Err(Error::PoolClosed);
                        }
                    }
                }
            }))
            .await;

        // A ready operation and a close notification can race within the same poll.
        if self.is_closed() {
            return Err(Error::PoolClosed);
        }

        let acquired = acquired??;
        let acquired_after = acquire_started_at.elapsed();

        let acquire_slow_level = self
            .acquire_slow_level
            .filter(|_| acquired_after > self.options.acquire_slow_threshold);

        if let Some(level) = acquire_slow_level {
            private_tracing_dynamic_event!(
                target: "sqlx::pool::acquire",
                level,
                acquired_after_secs = acquired_after.as_secs_f64(),
                slow_acquire_threshold_secs = self.options.acquire_slow_threshold.as_secs_f64(),
                "acquired connection, but time to acquire exceeded slow threshold"
            );
        } else if let Some(level) = self.acquire_time_level {
            private_tracing_dynamic_event!(
                target: "sqlx::pool::acquire",
                level,
                acquired_after_secs = acquired_after.as_secs_f64(),
                "acquired connection"
            );
        }

        Ok(acquired)
    }

    // Every caller encloses this entire operation (including hooks and close) in the same
    // deadline. A cancelled/failed connect drops both its size reservation and its loan.
    async fn connect(
        self: &Arc<Self>,
        deadline: PoolDeadline,
        guard: DecrementSizeGuard<DB>,
        loan: Option<CapacityLoan>,
    ) -> Result<Floating<DB, Live<DB>>, Error> {
        let mut backoff = Duration::from_millis(10);
        loop {
            if self.is_closed() {
                return Err(Error::PoolClosed);
            }
            deadline.remaining()?;

            // Do not hold the RwLockReadGuard across async connection establishment.
            let connect_options = self
                .connect_options
                .read()
                .expect("write-lock holder panicked")
                .clone();

            match connect_options.connect().await {
                Ok(mut raw) => {
                    let meta = PoolConnectionMetadata {
                        age: Duration::ZERO,
                        idle_for: Duration::ZERO,
                    };
                    let res = if let Some(callback) = &self.options.after_connect {
                        callback(&mut raw, meta).await
                    } else {
                        Ok(())
                    };

                    match res {
                        Ok(()) => {
                            deadline.remaining()?;
                            return Ok(Floating::new_live(raw, guard, loan));
                        }
                        Err(error) => {
                            tracing::error!(%error, "error returned from after_connect");
                            let _ = raw.close_hard().await;
                        }
                    }
                }
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => (),
                Err(Error::Database(error)) if error.is_transient_in_connect_phase() => (),
                Err(e) => return Err(e),
            }

            let max_backoff = deadline
                .remaining()?
                .map_or(Duration::from_secs(6), |timeout| timeout / 5);
            crate::rt::sleep(backoff).await;
            backoff = cmp::min(backoff * 2, max_backoff);
        }
    }

    /// Try to maintain `min_connections` without waiting for a capacity permit.
    pub(super) async fn try_min_connections(
        self: &Arc<Self>,
        deadline: PoolDeadline,
    ) -> Result<(), Error> {
        let minimum = self
            .options
            .min_connections
            .min(self.options.max_connections);
        self.close_event()
            .do_until(deadline.run(async {
                while self.size() < minimum {
                    deadline.remaining()?;
                    let (permit, loan) = if self.allocation.is_some() {
                        let Some(loan) = self.try_borrow_capacity() else {
                            return Ok(());
                        };
                        (None, Some(loan))
                    } else {
                        let Some(permit) = self.semaphore.try_acquire(1) else {
                            return Ok(());
                        };
                        (Some(permit), None)
                    };
                    let Some(guard) = self.try_increment_size(minimum) else {
                        return Ok(());
                    };
                    if let Some(permit) = permit {
                        permit.disarm();
                    }

                    // No after_release hook: this session was never checked out.
                    let live = self.connect(deadline, guard, loan).await?;
                    if self.is_closed() {
                        return Err(Error::PoolClosed);
                    }
                    self.release(live);
                }

                Ok(())
            }))
            .await?
    }

    /// Attempt to maintain `min_connections`, logging if unable.
    pub(super) async fn min_connections_maintenance(self: &Arc<Self>) {
        if self.size() >= self.options.min_connections {
            return;
        }

        let deadline = PoolDeadline::after(self.options.acquire_timeout);
        match self.try_min_connections(deadline).await {
            Ok(()) | Err(Error::PoolClosed) => (),
            Err(Error::PoolTimedOut) => {
                tracing::debug!("unable to complete `min_connections` maintenance before deadline")
            }
            Err(error) => tracing::debug!(%error, "error while maintaining min_connections"),
        }
    }
}

impl<DB: Database> Drop for PoolInner<DB> {
    fn drop(&mut self) {
        self.mark_closed();
    }
}

/// One reservation at every ancestor, plus a slot in the borrowing pool.
/// Retain these reservations while establishing the connection and while it lives,
/// whether checked out, returning, or idle. Dropping the connection repays the loan.
#[derive(Default)]
pub(super) struct CapacityLoan(Vec<Arc<AsyncSemaphore>>);

impl CapacityLoan {
    fn push(&mut self, semaphore: &Arc<AsyncSemaphore>, permit: AsyncSemaphoreReleaser<'_>) {
        self.0.push(Arc::clone(semaphore));
        permit.disarm();
    }

    pub(super) fn forget(mut self) {
        // Explicit PoolConnection::leak() leaves its capacity checked out permanently.
        self.0.clear();
    }
}

impl Drop for CapacityLoan {
    fn drop(&mut self) {
        for semaphore in self.0.iter().rev() {
            semaphore.release(1);
        }
    }
}

/// Returns `true` if the connection has exceeded `options.max_lifetime` if set, `false` otherwise.
pub(super) fn is_beyond_max_lifetime<DB: Database>(
    live: &Live<DB>,
    options: &PoolOptions<DB>,
) -> bool {
    options
        .max_lifetime
        .is_some_and(|max| live.created_at.elapsed() > max)
}

/// Returns `true` if the connection has exceeded `options.idle_timeout` if set, `false` otherwise.
fn is_beyond_idle_timeout<DB: Database>(idle: &Idle<DB>, options: &PoolOptions<DB>) -> bool {
    options
        .idle_timeout
        .is_some_and(|timeout| idle.idle_since.elapsed() > timeout)
}

async fn check_idle_conn<DB: Database>(
    mut conn: Floating<DB, Idle<DB>>,
    options: &PoolOptions<DB>,
) -> Result<Floating<DB, Live<DB>>, DecrementSizeGuard<DB>> {
    if options.test_before_acquire {
        // Check that the connection is still live
        if let Err(error) = conn.ping().await {
            // an error here means the other end has hung up or we lost connectivity
            // either way we're fine to just discard the connection
            // the error itself here isn't necessarily unexpected so WARN is too strong
            tracing::info!(%error, "ping on idle connection returned error");
            // connection is broken so don't try to close nicely
            return Err(conn.close_hard().await);
        }
    }

    if let Some(test) = &options.before_acquire {
        let meta = conn.metadata();
        match test(&mut conn.live.raw, meta).await {
            Ok(false) => {
                // connection was rejected by user-defined hook, close nicely
                return Err(conn.close().await);
            }

            Err(error) => {
                tracing::warn!(%error, "error from `before_acquire`");
                // connection is broken so don't try to close nicely
                return Err(conn.close_hard().await);
            }

            Ok(true) => {}
        }
    }

    // No need to re-connect; connection is alive or we don't care
    Ok(conn.into_live())
}

pub(super) fn spawn_maintenance_tasks<DB: Database>(pool: &Arc<PoolInner<DB>>, warmup: bool) {
    let period = match (pool.options.max_lifetime, pool.options.idle_timeout) {
        (Some(it), None) | (None, Some(it)) => Some(it),
        (Some(a), Some(b)) => Some(cmp::min(a, b)),
        (None, None) => None,
    }
    .map(|period| {
        // Zero still means immediate eligibility for expiry, not an always-runnable task.
        if period.is_zero() {
            Duration::from_secs(1)
        } else {
            period
        }
    });

    if period.is_none() && (!warmup || pool.options.min_connections == 0) {
        return;
    }

    // Do not keep the pool alive while sleeping.
    let pool_weak = Arc::downgrade(pool);
    let mut close_event = pool.close_event();

    crate::rt::spawn(async move {
        let _ = close_event
            .do_until(async {
                if warmup {
                    if let Some(pool) = pool_weak.upgrade() {
                        pool.min_connections_maintenance().await;
                    }
                }

                let Some(period) = period else { return };
                loop {
                    // If this interval has no representable deadline, wait for closure.
                    let Some(next_run) = Instant::now().checked_add(period) else {
                        return future::pending::<()>().await;
                    };
                    crate::rt::sleep(next_run.saturating_duration_since(Instant::now())).await;

                    let Some(pool) = pool_weak.upgrade() else {
                        return;
                    };
                    let checks = cmp::min(pool.num_idle(), pool.options.max_connections as usize);
                    for _ in 0..checks {
                        if let Some(conn) = pool.try_acquire() {
                            if is_beyond_idle_timeout(&conn, &pool.options)
                                || is_beyond_max_lifetime(&conn, &pool.options)
                            {
                                let _ = crate::rt::timeout(CLEANUP_TIMEOUT, conn.close()).await;
                            } else {
                                pool.release_idle(conn);
                            }
                        }
                    }
                    pool.min_connections_maintenance().await;
                }
            })
            .await;
    });
}

/// Represents a counted session that is not in the idle queue.
/// The root releases its checkout permit when the session is removed; a child
/// releases its capacity reservations when the session (or connect attempt) is dropped.
pub(in crate::pool) struct DecrementSizeGuard<DB: Database> {
    pub(crate) pool: Arc<PoolInner<DB>>,
    release_on_remove: bool,
    cancelled: bool,
}

impl<DB: Database> DecrementSizeGuard<DB> {
    pub fn new_permit(pool: Arc<PoolInner<DB>>) -> Self {
        Self {
            release_on_remove: pool.allocation.is_none(),
            pool,
            cancelled: false,
        }
    }

    fn for_close(pool: Arc<PoolInner<DB>>) -> Self {
        // Shutdown removed an idle session without taking a checkout permit.
        Self {
            pool,
            release_on_remove: false,
            cancelled: false,
        }
    }

    pub fn from_permit(pool: Arc<PoolInner<DB>>, permit: AsyncSemaphoreReleaser<'_>) -> Self {
        permit.disarm();
        Self::new_permit(pool)
    }

    fn release_permit(mut self) {
        self.cancelled = true;
        self.pool.semaphore.release(1);
    }

    pub fn cancel(mut self) {
        self.cancelled = true;
    }
}

impl<DB: Database> Drop for DecrementSizeGuard<DB> {
    fn drop(&mut self) {
        if !self.cancelled {
            self.pool.size.fetch_sub(1, Ordering::AcqRel);
            if self.release_on_remove {
                self.pool.semaphore.release(1);
            }
            self.pool.on_progress.notify(usize::MAX);
        }
    }
}

// Uses the in-crate `Any` database with a stub backend so we can drive `PoolInner` internals
// directly. (We can't use a real driver here: the only `Database` impls outside this crate
// would be a different `sqlx-core` instance via the dev-dependency cycle.)
#[cfg(all(test, feature = "any"))]
mod underflow_tests {
    use super::*;
    use crate::any::{
        Any, AnyArguments, AnyConnectOptions, AnyConnection, AnyConnectionBackend, AnyQueryResult,
        AnyRow, AnyStatement, AnyTypeInfo,
    };
    use crate::pool::Pool;
    use crate::sql_str::SqlStr;
    use either::Either;
    use futures_core::future::BoxFuture;
    use futures_core::stream::BoxStream;
    use std::str::FromStr;

    /// A backend that constructs but never executes anything. The pool's `release`/`pop_idle`
    /// paths only move the opaque connection around — they never call any of these methods.
    #[derive(Debug)]
    struct StubBackend {
        pending_ping: bool,
        pending_close: bool,
        pending_hard_close: bool,
    }

    impl AnyConnectionBackend for StubBackend {
        fn name(&self) -> &str {
            "stub"
        }
        fn close(self: Box<Self>) -> BoxFuture<'static, crate::Result<()>> {
            if self.pending_close {
                Box::pin(future::pending())
            } else {
                Box::pin(future::ready(Ok(())))
            }
        }
        fn close_hard(self: Box<Self>) -> BoxFuture<'static, crate::Result<()>> {
            if self.pending_hard_close {
                Box::pin(future::pending())
            } else {
                Box::pin(future::ready(Ok(())))
            }
        }
        fn ping(&mut self) -> BoxFuture<'_, crate::Result<()>> {
            if self.pending_ping {
                Box::pin(future::pending())
            } else {
                Box::pin(future::ready(Ok(())))
            }
        }
        fn begin(&mut self, _statement: Option<SqlStr>) -> BoxFuture<'_, crate::Result<()>> {
            unimplemented!()
        }
        fn commit(&mut self) -> BoxFuture<'_, crate::Result<()>> {
            unimplemented!()
        }
        fn rollback(&mut self) -> BoxFuture<'_, crate::Result<()>> {
            unimplemented!()
        }
        fn start_rollback(&mut self) {
            unimplemented!()
        }
        fn shrink_buffers(&mut self) {
            unimplemented!()
        }
        fn flush(&mut self) -> BoxFuture<'_, crate::Result<()>> {
            unimplemented!()
        }
        fn should_flush(&self) -> bool {
            unimplemented!()
        }
        fn fetch_many(
            &mut self,
            _query: SqlStr,
            _persistent: bool,
            _arguments: Option<AnyArguments>,
        ) -> BoxStream<'_, crate::Result<Either<AnyQueryResult, AnyRow>>> {
            unimplemented!()
        }
        fn fetch_optional(
            &mut self,
            _query: SqlStr,
            _persistent: bool,
            _arguments: Option<AnyArguments>,
        ) -> BoxFuture<'_, crate::Result<Option<AnyRow>>> {
            unimplemented!()
        }
        fn prepare_with<'c, 'q: 'c>(
            &'c mut self,
            _sql: SqlStr,
            _parameters: &[AnyTypeInfo],
        ) -> BoxFuture<'c, crate::Result<AnyStatement>> {
            unimplemented!()
        }
        #[cfg(feature = "offline")]
        fn describe(
            &mut self,
            _sql: SqlStr,
        ) -> BoxFuture<'_, crate::Result<crate::describe::Describe<Any>>> {
            unimplemented!()
        }
    }

    fn make_live(inner: &Arc<PoolInner<Any>>) -> Floating<Any, Live<Any>> {
        // Mint a live connection like `acquire` would: take a size slot + a permit, wrap a
        // stub connection. The pool's `release`/`try_acquire` never touch the connection
        // itself, so a stub backend that panics on use is fine.
        inner.size.fetch_add(1, Ordering::AcqRel);
        let permit = inner
            .semaphore
            .try_acquire(1)
            .expect("a permit should be available");
        let guard = DecrementSizeGuard::from_permit(Arc::clone(inner), permit);
        let conn = AnyConnection {
            backend: Box::new(StubBackend {
                pending_ping: false,
                pending_close: false,
                pending_hard_close: false,
            }),
        };
        Floating::new_live(conn, guard, None)
    }

    // Stress test for the `num_idle` underflow race, exercised entirely through the real
    // `try_acquire` and `release` paths.
    //
    // The bug: `release` published a returned connection (push to the idle queue + release its
    // semaphore permit) *before* incrementing `num_idle`. A concurrent `try_acquire` could pop
    // that connection and run its `pop_idle` decrement while `num_idle` was still 0, wrapping
    // the `usize` to `usize::MAX`. Downstream, the maintenance task's `for _ in 0..num_idle()`
    // sweep would then spin ~forever on a synchronous body, pinning a worker thread (the
    // reported 100%-CPU-on-shutdown symptom).
    //
    // Many threads hammer acquire+release on a small, heavily oversubscribed pool, so the idle
    // count is constantly driven to 0 right as another thread is publishing a connection —
    // exactly the interleaving that underflows. Every thread samples `num_idle()` after each
    // op and records the largest value ever seen; an underflow shows up as a value far above
    // `max_connections`. This requires real OS threads: the race window in `release` has no
    // `.await`, so it cannot interleave on a single-threaded executor.
    #[cfg(any(feature = "_rt-tokio", feature = "_rt-async-global-executor"))]
    #[test]
    fn release_try_acquire_stress_never_underflows_num_idle() {
        use std::sync::atomic::AtomicUsize;
        use std::thread;

        // Lazy pool creation starts its maintenance task. Keep the actual
        // acquire/release workload on OS threads to exercise the race.
        #[cfg(feature = "_rt-tokio")]
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        #[cfg(feature = "_rt-tokio")]
        let _runtime_guard = runtime.enter();

        const MAX_CONNS: u32 = 3;
        const WORKERS: usize = 12;
        const ITERS: usize = 200_000;

        let opts = AnyConnectOptions::from_str("stub::memory:").expect("parse url");
        let pool: Pool<Any> = PoolOptions::new()
            .max_connections(MAX_CONNS)
            .min_connections(0)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_lazy_with(opts);
        let inner = Arc::clone(&pool.0);

        // Pre-fill the pool with `MAX_CONNS` idle connections via the real `release` path.
        for _ in 0..MAX_CONNS {
            inner.release(make_live(&inner));
        }
        assert_eq!(inner.num_idle(), MAX_CONNS as usize);

        // Sticky high-water mark of `num_idle` observed across all threads. A wrapped
        // (underflowed) read is `usize::MAX`, far above `MAX_CONNS`.
        let max_seen = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..WORKERS {
            let inner = Arc::clone(&inner);
            let max_seen = Arc::clone(&max_seen);
            handles.push(thread::spawn(move || {
                for _ in 0..ITERS {
                    // Real acquire/release cycle, racing the other threads.
                    if let Some(idle) = inner.try_acquire() {
                        inner.release(idle.into_live());
                    }
                    max_seen.fetch_max(inner.num_idle(), Ordering::Relaxed);
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }

        let observed = max_seen.load(Ordering::Relaxed);
        assert!(
            observed <= MAX_CONNS as usize,
            "num_idle exceeded max_connections (saw {observed}, max {MAX_CONNS}); \
             this indicates a `num_idle` underflow"
        );

        // Drain so the stub connections' size slots are released before the pool drops.
        while inner.try_acquire().is_some() {}
    }

    #[cfg(feature = "_rt-tokio")]
    mod lifecycle {
        use super::*;
        use std::sync::Once;
        use tokio::sync::Notify;
        use tokio::time::{sleep, timeout};

        const TEST_TIMEOUT: Duration = Duration::from_secs(2);

        fn run(test: impl Future<Output = ()>) {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(test);
        }

        fn opts(mode: &str) -> AnyConnectOptions {
            static INSTALL: Once = Once::new();
            static DRIVERS: &[crate::any::driver::AnyDriver] = &[crate::any::driver::AnyDriver {
                name: "pool-lifecycle-stub",
                url_schemes: &["pool-lifecycle-stub"],
                connect: crate::common::DebugFn(|options, _config| {
                    Box::pin(async move {
                        let mode = options.database_url.path();
                        if mode == "fail" {
                            return Err(Error::Protocol("test connect error".into()));
                        }
                        if mode == "pending" {
                            return future::pending().await;
                        }
                        Ok(AnyConnection {
                            backend: Box::new(StubBackend {
                                pending_ping: mode == "ping",
                                pending_close: mode == "close",
                                pending_hard_close: mode == "close-hard",
                            }),
                        })
                    })
                }),
                migrate_database: None,
            }];
            INSTALL.call_once(|| crate::any::driver::install_drivers(DRIVERS).unwrap());
            format!("pool-lifecycle-stub:{mode}").parse().unwrap()
        }

        fn builder(max: u32) -> PoolOptions<Any> {
            PoolOptions::new()
                .max_connections(max)
                .acquire_timeout(TEST_TIMEOUT)
                .idle_timeout(None)
                .max_lifetime(None)
                .test_before_acquire(false)
        }

        #[test]
        fn concurrent_child_close_drains_idle_before_checkout_and_repays_parent() {
            run(async {
                let parent = builder(3).connect_lazy_with(opts("ok"));
                let child = builder(3)
                    .parent(parent.clone())
                    .connect_lazy_with(opts("ok"));
                let a = child.acquire().await.unwrap();
                let b = child.acquire().await.unwrap();
                let c = child.0.acquire().await.unwrap();
                b.close().await.unwrap();
                // A remains checked out while C is idle.
                child.0.release(c);

                let mut concurrent = pin!(child.close());
                {
                    let mut close = pin!(child.close());
                    assert!(futures::poll_immediate(&mut close).await.is_none());
                    assert_eq!(child.size(), 1);
                    assert_eq!(child.num_idle(), 0);
                    assert!(futures::poll_immediate(&mut concurrent).await.is_none());
                    // Cancel the first waiter; the second still owns no completion token.
                }
                a.close().await.unwrap();
                timeout(TEST_TIMEOUT, concurrent).await.unwrap();
                assert_eq!(child.size(), 0);

                let _all = timeout(TEST_TIMEOUT, parent.0.semaphore.acquire(3))
                    .await
                    .unwrap();
                assert!(child.try_acquire().is_none());
                // The closed child is still retained at this point.
            });
        }

        #[test]
        fn close_between_registration_and_state_check_is_observed() {
            run(async {
                let pool = builder(1).connect_lazy_with(opts("ok"));
                let event = pool.0.close_event_after_listen(|| pool.0.mark_closed());
                assert!(futures::poll_immediate(event).await.is_some());
                assert!(futures::poll_immediate(pool.close_event()).await.is_some());
            });
        }

        #[test]
        fn parent_close_propagates_to_full_and_nested_children() {
            run(async {
                let root = builder(2).connect_lazy_with(opts("ok"));
                let child = builder(2)
                    .parent(root.clone())
                    .connect_lazy_with(opts("ok"));
                let leaf = builder(2)
                    .parent(child.clone())
                    .min_connections(2)
                    .connect_with(opts("ok"))
                    .await
                    .unwrap();
                assert_eq!(leaf.num_idle(), 2);
                assert!(root.0.semaphore.try_acquire(1).is_none());
                let event = leaf.close_event();

                let close = root.close();
                assert!(leaf.try_acquire().is_none());
                assert!(matches!(leaf.acquire().await, Err(Error::PoolClosed)));
                assert!(futures::poll_immediate(event).await.is_some());
                timeout(TEST_TIMEOUT, close).await.unwrap();
                assert_eq!(leaf.size(), 0);
                assert!(child.is_closed());
            });
        }

        #[test]
        fn failed_and_cancelled_child_connects_release_full_ancestor_capacity() {
            run(async {
                let root = builder(1).connect_lazy_with(opts("ok"));
                let child = builder(1)
                    .parent(root.clone())
                    .connect_lazy_with(opts("fail"));
                assert!(matches!(child.acquire().await, Err(Error::Protocol(_))));
                assert_eq!(child.size(), 0);

                let blocked = builder(1)
                    .parent(child.clone())
                    .connect_lazy_with(opts("pending"));
                {
                    let mut acquire = pin!(blocked.acquire());
                    assert!(futures::poll_immediate(&mut acquire).await.is_none());
                    assert_eq!(blocked.size(), 1);
                    assert!(root.0.semaphore.try_acquire(1).is_none());
                }
                assert_eq!(blocked.size(), 0);
                assert!(root.0.semaphore.try_acquire(1).is_some());
                let recovered = root.acquire().await.unwrap();
                recovered.close().await.unwrap();
            });
        }

        #[test]
        fn startup_deadline_covers_pending_hook_and_shared_checkout_budget() {
            run(async {
                let budget = Duration::from_millis(200);
                let parent = builder(1).connect_lazy_with(opts("ok"));
                let pending_hook = builder(1)
                    .parent(parent.clone())
                    .acquire_timeout(budget)
                    .min_connections(1)
                    .after_connect(|_, _| Box::pin(future::pending()))
                    .connect_with(opts("ok"));
                assert!(matches!(
                    timeout(TEST_TIMEOUT, pending_hook).await.unwrap(),
                    Err(Error::PoolTimedOut)
                ));
                assert!(parent.0.semaphore.try_acquire(1).is_some());

                let slow = builder(1)
                    .min_connections(1)
                    .acquire_timeout(budget)
                    .after_connect(move |_, _| {
                        Box::pin(async move {
                            sleep(budget * 3 / 4).await;
                            Ok(())
                        })
                    })
                    .before_acquire(move |_, _| {
                        Box::pin(async move {
                            sleep(budget * 3 / 4).await;
                            Ok(true)
                        })
                    })
                    .connect_with(opts("ok"));
                assert!(matches!(
                    timeout(TEST_TIMEOUT, slow).await.unwrap(),
                    Err(Error::PoolTimedOut)
                ));
            });
        }

        #[test]
        fn lazy_default_maintenance_warms_a_child_but_does_not_wait_for_permits() {
            run(async {
                let root = builder(3).connect_lazy_with(opts("ok"));
                let opens = Arc::new(Notify::new());
                let opened = Arc::new(AtomicUsize::new(0));
                let child = PoolOptions::new()
                    .parent(root.clone())
                    .max_connections(3)
                    .min_connections(3)
                    .after_connect({
                        let opened = Arc::clone(&opened);
                        let opens = Arc::clone(&opens);
                        move |_, _| {
                            let opened = Arc::clone(&opened);
                            let opens = Arc::clone(&opens);
                            Box::pin(async move {
                                if opened.fetch_add(1, Ordering::AcqRel) == 2 {
                                    opens.notify_one();
                                }
                                Ok(())
                            })
                        }
                    })
                    .connect_lazy_with(opts("ok"));
                timeout(TEST_TIMEOUT, opens.notified()).await.unwrap();
                assert_eq!(child.num_idle(), 3);

                let other = builder(1)
                    .parent(root.clone())
                    .min_connections(1)
                    .connect_lazy_with(opts("ok"));
                assert!(futures::poll_immediate(
                    other
                        .0
                        .try_min_connections(PoolDeadline::after(TEST_TIMEOUT))
                )
                .await
                .unwrap()
                .is_ok());
                assert_eq!(other.size(), 0);
                root.close().await;
            });
        }

        #[test]
        fn close_cancels_a_pending_health_hook_and_waits_for_real_checkouts() {
            run(async {
                let reached = Arc::new(Notify::new());
                let pool = builder(2)
                    .before_acquire({
                        let reached = Arc::clone(&reached);
                        move |_, _| {
                            reached.notify_one();
                            Box::pin(future::pending())
                        }
                    })
                    .connect_lazy_with(opts("ok"));
                let held = pool.acquire().await.unwrap();
                pool.0.release(pool.0.acquire().await.unwrap());
                let waiter = tokio::spawn(pool.acquire());
                timeout(TEST_TIMEOUT, reached.notified()).await.unwrap();

                let mut close = pin!(pool.close());
                assert!(matches!(
                    timeout(TEST_TIMEOUT, waiter).await.unwrap().unwrap(),
                    Err(Error::PoolClosed)
                ));
                assert!(futures::poll_immediate(&mut close).await.is_none());
                held.close().await.unwrap();
                timeout(TEST_TIMEOUT, close).await.unwrap();
                assert_eq!(pool.size(), 0);
            });
        }

        #[test]
        fn rejection_uses_other_idle_session_and_maintenance_preserves_idle_time() {
            run(async {
                let seen = Arc::new(AtomicUsize::new(0));
                let pool = builder(2)
                    .before_acquire({
                        let seen = Arc::clone(&seen);
                        move |_, _| {
                            let seen = Arc::clone(&seen);
                            Box::pin(async move { Ok(seen.fetch_add(1, Ordering::AcqRel) != 0) })
                        }
                    })
                    .connect_lazy_with(opts("ok"));
                let a = pool.0.acquire().await.unwrap();
                let b = pool.0.acquire().await.unwrap();
                pool.0.release(a);
                let mut idle = b.into_idle();
                let since = Instant::now() - Duration::from_secs(5);
                idle.inner.idle_since = since;
                pool.0.release_idle(idle);

                // Simulate the maintenance keep operation without wall-clock timing.
                let a = pool.0.try_acquire().unwrap();
                let b = pool.0.try_acquire().unwrap();
                assert_eq!(b.inner.idle_since, since);
                pool.0.release_idle(a);
                pool.0.release_idle(b);
                pool.set_connect_options(opts("fail"));
                let chosen = pool.0.acquire().await.unwrap();
                assert_eq!(seen.load(Ordering::Acquire), 2);
                assert_eq!(pool.size(), 1);
                drop(chosen);
            });
        }

        #[test]
        fn return_deadline_covers_hook_ping_and_both_close_paths() {
            run(async {
                let hook = builder(1)
                    .after_release(|_, _| Box::pin(future::pending()))
                    .connect_lazy_with(opts("ok"));
                let ping = builder(1).connect_lazy_with(opts("ping"));
                let close = builder(1)
                    .after_release(|_, _| Box::pin(async { Ok(false) }))
                    .connect_lazy_with(opts("close"));
                let hard_close = builder(1)
                    .after_release(|_, _| {
                        Box::pin(async { Err(Error::Protocol("injected".into())) })
                    })
                    .connect_lazy_with(opts("close-hard"));
                let mut a = hook.acquire().await.unwrap();
                let mut b = ping.acquire().await.unwrap();
                let mut c = close.acquire().await.unwrap();
                let mut d = hard_close.acquire().await.unwrap();
                let returns = async {
                    futures::join(
                        futures::join(a.return_to_pool(), b.return_to_pool()),
                        futures::join(c.return_to_pool(), d.return_to_pool()),
                    )
                    .await;
                };
                timeout(CLEANUP_TIMEOUT + TEST_TIMEOUT, returns)
                    .await
                    .unwrap();
                for pool in [hook, ping, close, hard_close] {
                    assert_eq!(pool.size(), 0);
                    assert!(pool.0.semaphore.try_acquire(1).is_some());
                    timeout(TEST_TIMEOUT, pool.close()).await.unwrap();
                }
            });
        }

        #[test]
        fn zero_and_unrepresentable_intervals_do_not_prevent_normal_pool_use() {
            run(async {
                let zero = builder(1)
                    .max_lifetime(Duration::ZERO)
                    .min_connections(1)
                    .connect_lazy_with(opts("ok"));
                timeout(TEST_TIMEOUT, async {
                    while zero.num_idle() == 0 {
                        tokio::task::yield_now().await
                    }
                })
                .await
                .unwrap();
                let original_creation = zero.0.try_acquire().unwrap().inner.live.created_at;
                let unbounded = builder(1)
                    .acquire_timeout(Duration::MAX)
                    .idle_timeout(Duration::MAX)
                    .connect_with(opts("ok"))
                    .await
                    .unwrap();
                let conn = unbounded.acquire().await.unwrap();
                conn.close().await.unwrap();
                timeout(TEST_TIMEOUT, unbounded.close()).await.unwrap();
                assert!(!zero.is_closed());
                // A new connection can be opened again after expiry/removal.
                assert!(zero.0.acquire().await.unwrap().created_at >= original_creation);
                timeout(TEST_TIMEOUT, zero.close()).await.unwrap();
            });
        }

        #[test]
        #[should_panic(expected = "max_connections must be greater than zero")]
        fn zero_max_rejected_at_setter() {
            PoolOptions::<Any>::new().max_connections(0);
        }
    }
}
