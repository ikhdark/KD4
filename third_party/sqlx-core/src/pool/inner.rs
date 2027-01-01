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
        let mut count = self.num_idle.load(Ordering::Acquire);
        loop {
            match self.num_idle.compare_exchange_weak(
                count, count.saturating_sub(1), Ordering::AcqRel, Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => count = observed,
            }
        }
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
        let mut size = self.size.load(Ordering::Acquire);
        loop {
            if self.is_closed() || size >= limit {
                return None;
            }
            match self.size.compare_exchange_weak(
                size, size + 1, Ordering::AcqRel, Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => size = observed,
            }
        }

        Some(DecrementSizeGuard::new_permit(Arc::clone(self)))
    }

    /// A full pool does not mean a closed one: let the other task finish, then retry.
    async fn yield_unless_closed(&self) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::PoolClosed);
        }
        crate::rt::yield_now().await;
        Ok(())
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

                                // A removed session repays its loan just before it leaves `size`.
                                let Some(guard) =
                                    self.try_increment_size(self.options.max_connections)
                                else {
                                    drop(loan);
                                    self.yield_unless_closed().await?;
                                    continue;
                                };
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
                            // Since the pop, another session may have become idle while
                            // `min_connections` maintenance filled the pool.
                            let Some(guard) =
                                self.try_increment_size(self.options.max_connections)
                            else {
                                drop(permit);
                                self.yield_unless_closed().await?;
                                continue;
                            };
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
