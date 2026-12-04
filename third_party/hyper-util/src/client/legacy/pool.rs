#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt::{self, Debug};
use std::hash::Hash;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{self, Poll, ready};

use std::time::{Duration, Instant};

use futures_channel::oneshot;
use tracing::{debug, trace};

use hyper::rt::Timer as _;

use crate::common::{exec, exec::Exec, timer::Timer};

// FIXME: allow() required due to `impl Trait` leaking types to this lint
#[allow(missing_debug_implementations)]
pub struct Pool<T, K: Key> {
    // If the pool is disabled, this is None.
    inner: Option<Arc<Mutex<PoolInner<T, K>>>>,
}

// Before using a pooled connection, make sure the sender is not dead.
//
// This is a trait to allow the `client::pool::tests` to work for `i32`.
//
// See https://github.com/hyperium/hyper/issues/1429
pub trait Poolable: Unpin + Send + Sized + 'static {
    fn is_open(&self) -> bool;
    /// Reserve this connection.
    ///
    /// Allows for HTTP/2 to return a shared reservation.
    fn reserve(self) -> Reservation<Self>;
    fn can_share(&self) -> bool;
}

pub trait Key: Eq + Hash + Clone + Debug + Unpin + Send + 'static {}

impl<T> Key for T where T: Eq + Hash + Clone + Debug + Unpin + Send + 'static {}

/// A marker to identify what version a pooled connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum Ver {
    Auto,
    Http2,
}

/// When checking out a pooled connection, it might be that the connection
/// only supports a single reservation, or it might be usable for many.
///
/// Specifically, HTTP/1 requires a unique reservation, but HTTP/2 can be
/// used for multiple requests.
// FIXME: allow() required due to `impl Trait` leaking types to this lint
#[allow(missing_debug_implementations)]
pub enum Reservation<T> {
    /// This connection could be used multiple times, the first one will be
    /// reinserted into the `idle` pool, and the second will be given to
    /// the `Checkout`.
    #[cfg(feature = "http2")]
    Shared(T, T),
    /// This connection requires unique access. It will be returned after
    /// use is complete.
    Unique(T),
}

/// Simple type alias in case the key type needs to be adjusted.
// pub type Key = (http::uri::Scheme, http::uri::Authority); //Arc<String>;

struct PoolInner<T, K: Eq + Hash> {
    // A flag that a connection is being established, and the connection
    // should be shared. This prevents making multiple HTTP/2 connections
    // to the same host.
    connecting: HashSet<K>,
    // These are internal Conns sitting in the event loop in the KeepAlive
    // state, waiting to receive a new Request to send on the socket.
    idle: HashMap<K, Vec<Idle<T>>>,
    max_idle_per_host: usize,
    max_idle_origins: usize,
    // These are outstanding Checkouts that are waiting for a socket to be
    // able to send a Request one. This is used when "racing" for a new
    // connection.
    //
    // The Client starts 2 tasks, 1 to connect a new socket, and 1 to wait
    // for the Pool to receive an idle Conn. When a Conn becomes idle,
    // this list is checked for any parked Checkouts, and tries to notify
    // them that the Conn could be used instead of waiting for a brand new
    // connection.
    // Increasing IDs keep FIFO order and allow removing a single canceled checkout.
    waiters: HashMap<K, BTreeMap<WaiterId, WaiterSender<T>>>,
    // Unique for the lifetime of this pool, including across queues removed/recreated
    // for a key while checkouts from the previous queue still exist.
    next_waiter_id: WaiterId,
    // A oneshot channel is used to allow the interval to be notified when
    // the Pool completely drops. That way, the interval can cancel immediately.
    idle_interval_ref: Option<oneshot::Sender<Infallible>>,
    exec: Exec,
    timer: Option<Timer>,
    timeout: Option<Duration>,
}

type WaiterId = u64;
type WaiterSender<T> = oneshot::Sender<Result<T, Error>>;
type WaiterReceiver<T> = oneshot::Receiver<Result<T, Error>>;

// This is because `Weak::new()` *allocates* space for `T`, even if it
// doesn't need it!
struct WeakOpt<T>(Option<Weak<T>>);

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub idle_timeout: Option<Duration>,
    pub max_idle_per_host: usize,
    /// Retained idle origin buckets; zero still allows direct handoff.
    pub max_idle_origins: usize,
}

impl Config {
    pub fn is_enabled(&self) -> bool {
        self.max_idle_per_host > 0
    }
}

impl<T, K: Key> Pool<T, K> {
    pub fn new<E, M>(config: Config, executor: E, timer: Option<M>) -> Pool<T, K>
    where
        E: hyper::rt::Executor<exec::BoxSendFuture> + Send + Sync + Clone + 'static,
        M: hyper::rt::Timer + Send + Sync + Clone + 'static,
    {
        let exec = Exec::new(executor);
        let timer = timer.map(|t| Timer::new(t));
        let inner = if config.is_enabled() {
            Some(Arc::new(Mutex::new(PoolInner {
                connecting: HashSet::new(),
                idle: HashMap::new(),
                idle_interval_ref: None,
                max_idle_per_host: config.max_idle_per_host,
                max_idle_origins: config.max_idle_origins,
                waiters: HashMap::new(),
                next_waiter_id: 0,
                exec,
                timer,
                timeout: config.idle_timeout,
            })))
        } else {
            None
        };

        Pool { inner }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    #[cfg(test)]
    pub(super) fn no_timer(&self) {
        // Prevent an actual interval from being created for this pool...
        {
            let mut inner = self.inner.as_ref().unwrap().lock().unwrap();
            assert!(inner.idle_interval_ref.is_none(), "timer already spawned");
            let (tx, _) = oneshot::channel();
            inner.idle_interval_ref = Some(tx);
        }
    }
}

impl<T: Poolable, K: Key> Pool<T, K> {
    /// Returns a `Checkout` which is a future that resolves if an idle
    /// connection becomes available.
    pub fn checkout(&self, key: K) -> Checkout<T, K> {
        Checkout {
            key,
            pool: self.clone(),
            waiter: None,
        }
    }

    /// Ensure that there is only ever 1 connecting task for HTTP/2
    /// connections. This does nothing for HTTP/1.
    pub fn connecting(&self, key: &K, ver: Ver) -> Option<Connecting<T, K>> {
        if ver == Ver::Http2 {
            if let Some(ref enabled) = self.inner {
                let mut inner = enabled.lock().unwrap();
                return if inner.connecting.insert(key.clone()) {
                    let connecting = Connecting {
                        key: key.clone(),
                        pool: WeakOpt::downgrade(enabled),
                        failed: false,
                    };
                    Some(connecting)
                } else {
                    trace!("HTTP/2 connecting already in progress for {:?}", key);
                    None
                };
            }
        }

        // else
        Some(Connecting {
            key: key.clone(),
            // in HTTP/1's case, there is never a lock, so we don't
            // need to do anything in Drop.
            pool: WeakOpt::none(),
            failed: false,
        })
    }

    #[cfg(test)]
    fn locked(&self) -> std::sync::MutexGuard<'_, PoolInner<T, K>> {
        self.inner.as_ref().expect("enabled").lock().expect("lock")
    }

    /* Used in client/tests.rs...
    #[cfg(test)]
    pub(super) fn h1_key(&self, s: &str) -> Key {
        Arc::new(s.to_string())
    }

    #[cfg(test)]
    pub(super) fn idle_count(&self, key: &Key) -> usize {
        self
            .locked()
            .idle
            .get(key)
            .map(|list| list.len())
            .unwrap_or(0)
    }
    */

    pub fn pooled(
        &self,
        #[cfg_attr(not(feature = "http2"), allow(unused_mut))] mut connecting: Connecting<T, K>,
        value: T,
    ) -> Pooled<T, K> {
        let (value, pool_ref) = if let Some(ref enabled) = self.inner {
            match value.reserve() {
                #[cfg(feature = "http2")]
                Reservation::Shared(to_insert, to_return) => {
                    let idle_interval = {
                        let mut inner = enabled.lock().unwrap();
                        let idle_interval = inner.put(connecting.key.clone(), to_insert, enabled);
                        // Release the connecting slot under the same lock as the handoff.
                        inner.connected(&connecting.key, false);
                        idle_interval
                    };
                    // Prevent Connecting from releasing the slot a second time.
                    connecting.pool = WeakOpt::none();
                    if let Some((executor, interval)) = idle_interval {
                        executor.execute(interval.run());
                    }

                    // Any shared copy to retain is handled by put above;
                    // the returned reservation doesn't need to be reinserted.
                    (to_return, WeakOpt::none())
                }
                Reservation::Unique(value) => {
                    // Unique reservations must take a reference to the pool
                    // since they hope to reinsert once the reservation is
                    // completed
                    (value, WeakOpt::downgrade(enabled))
                }
            }
        } else {
            // If pool is not enabled, skip all the things...

            // The Connecting should have had no pool ref
            debug_assert!(connecting.pool.upgrade().is_none());

            (value, WeakOpt::none())
        };
        Pooled {
            key: connecting.key.clone(),
            is_reused: false,
            pool: pool_ref,
            value: Some(value),
        }
    }

    fn reuse(&self, key: &K, value: T) -> Pooled<T, K> {
        debug!("reuse idle connection for {:?}", key);
        // TODO: unhack this
        // In Pool::pooled(), which is used for inserting brand new connections,
        // there's some code that adjusts the pool reference taken depending
        // on if the Reservation can be shared or is unique. By the time
        // reuse() is called, the reservation has already been made, and
        // we just have the final value, without knowledge of if this is
        // unique or shared. So, the hack is to just assume Ver::Http2 means
        // shared... :(
        let mut pool_ref = WeakOpt::none();
        if !value.can_share() {
            if let Some(ref enabled) = self.inner {
                pool_ref = WeakOpt::downgrade(enabled);
            }
        }

        Pooled {
            is_reused: true,
            key: key.clone(),
            pool: pool_ref,
            value: Some(value),
        }
    }
}

/// Pop off this list, looking for a usable connection that hasn't expired.
struct IdlePopper<'a, T, K> {
    key: &'a K,
    list: &'a mut Vec<Idle<T>>,
}

impl<'a, T: Poolable + 'a, K: Debug> IdlePopper<'a, T, K> {
    fn pop(self, expiration: &Expiration, now: Instant) -> Option<Idle<T>> {
        while let Some(entry) = self.list.pop() {
            // If the connection has been closed, or is older than our idle
            // timeout, simply drop it and keep looking...
            if !entry.value.is_open() {
                trace!("removing closed connection for {:?}", self.key);
                continue;
            }
            // TODO: Actually, since the `idle` list is pushed to the end always,
            // that would imply that if *this* entry is expired, then anything
            // "earlier" in the list would *have* to be expired also... Right?
            //
            // In that case, we could just break out of the loop and drop the
            // whole list...
            if expiration.expires(entry.idle_at, now) {
                trace!("removing expired connection for {:?}", self.key);
                continue;
            }

            let value = match entry.value.reserve() {
                #[cfg(feature = "http2")]
                Reservation::Shared(to_reinsert, to_checkout) => {
                    self.list.push(Idle {
                        idle_at: now,
                        value: to_reinsert,
                    });
                    to_checkout
                }
                Reservation::Unique(unique) => unique,
            };

            return Some(Idle {
                idle_at: entry.idle_at,
                value,
            });
        }

        None
    }
}

impl<T: Poolable, K: Key> PoolInner<T, K> {
    fn now(&self) -> Instant {
        self.timer
            .as_ref()
            .map_or_else(|| Instant::now(), |t| t.now())
    }

    fn put(
        &mut self,
        key: K,
        value: T,
        pool_ref: &Arc<Mutex<PoolInner<T, K>>>,
    ) -> Option<(Exec, IdleTask<T, K>)> {
        let shared = value.can_share();
        let now = self.now();
        let expiration = Expiration::new(self.timeout);
        let mut duplicate_shared = false;
        if let Some(list) = self.idle.get_mut(&key) {
            // Inspect liveness before either deduplication or a capacity rejection.
            if shared || list.len() >= self.max_idle_per_host {
                list.retain(|entry| entry.value.is_open() && !expiration.expires(entry.idle_at, now));
            }
            duplicate_shared = shared && list.iter().any(|entry| entry.value.can_share());
            if list.is_empty() {
                self.idle.remove(&key);
            }
        }
        trace!("put; add idle connection for {:?}", key);
        let mut remove_waiters = false;
        let mut value = Some(value);
        if let Some(waiters) = self.waiters.get_mut(&key) {
            while let Some((_, tx)) = waiters.pop_first() {
                if !tx.is_canceled() {
                    let reserved = value.take().expect("value already sent");
                    let reserved = match reserved.reserve() {
                        #[cfg(feature = "http2")]
                        Reservation::Shared(to_keep, to_send) => {
                            value = Some(to_keep);
                            to_send
                        }
                        Reservation::Unique(uniq) => uniq,
                    };
                    match tx.send(Ok(reserved)) {
                        Ok(()) => {
                            if value.is_none() {
                                break;
                            } else {
                                continue;
                            }
                        }
                        Err(Ok(returned)) => {
                            if value.is_none() {
                                value = Some(returned);
                            }
                        }
                        Err(Err(_)) => unreachable!("only connections are sent here"),
                    }
                }

                trace!("put; removing canceled waiter for {:?}", key);
            }
            remove_waiters = waiters.is_empty();
        }
        if remove_waiters {
            self.waiters.remove(&key);
        }

        match value {
            Some(_) if duplicate_shared => trace!("put; existing idle HTTP/2 connection for {:?}", key),
            Some(_) if self.max_idle_origins == 0 || self.timeout == Some(Duration::ZERO) => {
                trace!("put; idle retention disabled for {:?}", key);
            }
            Some(value) => {
                if self.idle.len() >= self.max_idle_origins && !self.idle.contains_key(&key) {
                    // Reclaim stale buckets even without an idle timer. Do not
                    // evict any live entry just to admit another origin.
                    self.prune_idle(&expiration, now);
                    if self.idle.len() >= self.max_idle_origins {
                        trace!("max idle origins for {:?}, dropping connection", key);
                        return None;
                    }
                }
                // borrow-check scope...
                {
                    let idle_list = self.idle.entry(key.clone()).or_default();
                    if self.max_idle_per_host <= idle_list.len() {
                        trace!("max idle per host for {:?}, dropping connection", key);
                        return None;
                    }

                    debug!("pooling idle connection for {:?}", key);
                    idle_list.push(Idle {
                        value,
                        idle_at: now,
                    });
                }

                return self.prepare_idle_interval(pool_ref);
            }
            None => trace!("put; found waiter for {:?}", key),
        }
        None
    }

    /// A `Connecting` task is complete. Not necessarily successfully,
    /// but the lock is going away, so clean up.
    fn connected(&mut self, key: &K, abandoned: bool) {
        let existed = self.connecting.remove(key);
        debug_assert!(existed, "Connecting dropped, key not in pool.connecting");
        if let Some(waiters) = self.waiters.remove(key) {
            if abandoned {
                // The owner was canceled, not failed. Independent callers
                // can race to acquire the just-released connecting slot.
                for waiter in waiters.into_values() {
                    let _ = waiter.send(Err(Error::ConnectingAbandoned));
                }
            }
        }
    }

    fn prepare_idle_interval(
        &mut self,
        pool_ref: &Arc<Mutex<PoolInner<T, K>>>,
    ) -> Option<(Exec, IdleTask<T, K>)> {
        if self.idle_interval_ref.is_some() {
            return None;
        }
        let dur = self.timeout?;
        if dur == Duration::ZERO {
            return None;
        }
        let timer = self.timer.clone()?;

        // While someone might want a shorter duration, and it will be respected
        // at checkout time, there's no need to wake up and proactively evict
        // faster than this.
        const MIN_CHECK: Duration = Duration::from_millis(90);

        let dur = dur.max(MIN_CHECK);

        let (tx, rx) = oneshot::channel();
        self.idle_interval_ref = Some(tx);

        let interval = IdleTask {
            timer: timer.clone(),
            duration: dur,
            pool: WeakOpt::downgrade(pool_ref),
            pool_drop_notifier: rx,
        };

        // The supplied executor may poll the task inline, and the task takes
        // this mutex when its timer fires. The caller starts it after unlocking.
        Some((self.exec.clone(), interval))
    }
}

impl<T, K: Eq + Hash> PoolInner<T, K> {
    fn register_waiter(&mut self, key: K, tx: WaiterSender<T>) -> WaiterId {
        let id = self.next_waiter_id;
        self.next_waiter_id = id.checked_add(1).expect("pool waiter IDs exhausted");
        self.waiters.entry(key).or_default().insert(id, tx);
        id
    }

    fn remove_waiter(&mut self, key: &K, id: WaiterId) {
        if let Some(waiters) = self.waiters.get_mut(key) {
            waiters.remove(&id);
            if waiters.is_empty() {
                self.waiters.remove(key);
            }
        }
    }
}

impl<T: Poolable, K: Key> PoolInner<T, K> {
    /// This should *only* be called by the IdleTask
    fn clear_expired(&mut self) {
        let dur = self.timeout.expect("interval assumes timeout");
        self.prune_idle(&Expiration::new(Some(dur)), self.now());
    }

    fn prune_idle(&mut self, expiration: &Expiration, now: Instant) {
        self.idle.retain(|key, values| {
            values.retain(|entry| {
                if !entry.value.is_open() {
                    trace!("evicting closed idle connection for {:?}", key);
                    return false;
                }

                if expiration.expires(entry.idle_at, now) {
                    trace!("evicting expired idle connection for {:?}", key);
                    return false;
                }

                // Otherwise, keep this value...
                true
            });

            // returning false evicts this key/val
            !values.is_empty()
        });
    }
}

impl<T, K: Key> Clone for Pool<T, K> {
    fn clone(&self) -> Pool<T, K> {
        Pool {
            inner: self.inner.clone(),
        }
    }
}

/// A wrapped poolable value that tries to reinsert to the Pool on Drop.
// Note: The bounds `T: Poolable` is needed for the Drop impl.
pub struct Pooled<T: Poolable, K: Key> {
    value: Option<T>,
    is_reused: bool,
    key: K,
    pool: WeakOpt<Mutex<PoolInner<T, K>>>,
}

impl<T: Poolable, K: Key> Pooled<T, K> {
    pub fn is_reused(&self) -> bool {
        self.is_reused
    }

    pub fn is_pool_enabled(&self) -> bool {
        self.pool.0.is_some()
    }

    fn as_ref(&self) -> &T {
        self.value.as_ref().expect("not dropped")
    }

    fn as_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("not dropped")
    }
}

impl<T: Poolable, K: Key> Deref for Pooled<T, K> {
    type Target = T;
    fn deref(&self) -> &T {
        self.as_ref()
    }
}

impl<T: Poolable, K: Key> DerefMut for Pooled<T, K> {
    fn deref_mut(&mut self) -> &mut T {
        self.as_mut()
    }
}

impl<T: Poolable, K: Key> Drop for Pooled<T, K> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            if !value.is_open() {
                // If we *already* know the connection is done here,
                // it shouldn't be re-inserted back into the pool.
                return;
            }

            if let Some(pool) = self.pool.upgrade() {
                let idle_interval = pool.lock().ok()
                    .and_then(|mut inner| inner.put(self.key.clone(), value, &pool));
                if let Some((executor, interval)) = idle_interval {
                    executor.execute(interval.run());
                }
            } else if !value.can_share() {
                trace!("pool dropped, dropping pooled ({:?})", self.key);
            }
            // Shared reservation retention is decided at handoff, not at drop.
        }
    }
}

impl<T: Poolable, K: Key> fmt::Debug for Pooled<T, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pooled").field("key", &self.key).finish()
    }
}

struct Idle<T> {
    idle_at: Instant,
    value: T,
}

// FIXME: allow() required due to `impl Trait` leaking types to this lint
#[allow(missing_debug_implementations)]
pub struct Checkout<T: Poolable, K: Key> {
    key: K,
    pool: Pool<T, K>,
    waiter: Option<(WaiterId, WaiterReceiver<T>)>,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    PoolDisabled,
    CheckoutNoLongerWanted,
    CheckedOutClosedValue,
    ConnectingAbandoned,
}

impl Error {
    pub(super) fn is_canceled(&self) -> bool {
        matches!(self, Error::CheckedOutClosedValue)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::PoolDisabled => "pool is disabled",
            Error::CheckedOutClosedValue => "checked out connection was closed",
            Error::CheckoutNoLongerWanted => "request was canceled",
            Error::ConnectingAbandoned => "shared connection attempt was abandoned",
        })
    }
}

impl StdError for Error {}

impl<T: Poolable, K: Key> Checkout<T, K> {
    fn poll_waiter(
        &mut self,
        cx: &mut task::Context<'_>,
    ) -> Poll<Option<Result<Pooled<T, K>, Error>>> {
        if let Some((id, mut rx)) = self.waiter.take() {
            match Pin::new(&mut rx).poll(cx) {
                Poll::Ready(Ok(Ok(value))) => {
                    if value.is_open() {
                        Poll::Ready(Some(Ok(self.pool.reuse(&self.key, value))))
                    } else {
                        Poll::Ready(Some(Err(Error::CheckedOutClosedValue)))
                    }
                }
                Poll::Pending => {
                    self.waiter = Some((id, rx));
                    Poll::Pending
                }
                Poll::Ready(Ok(Err(err))) => Poll::Ready(Some(Err(err))),
                Poll::Ready(Err(_canceled)) => {
                    Poll::Ready(Some(Err(Error::CheckoutNoLongerWanted)))
                }
            }
        } else {
            Poll::Ready(None)
        }
    }

    fn checkout(&mut self, cx: &mut task::Context<'_>) -> Option<Pooled<T, K>> {
        let entry = {
            let mut inner = self.pool.inner.as_ref()?.lock().unwrap();
            let expiration = Expiration::new(inner.timeout);
            let now = inner.now();
            let maybe_entry = inner.idle.get_mut(&self.key).and_then(|list| {
                trace!("take? {:?}: expiration = {:?}", self.key, expiration.0);
                // A block to end the mutable borrow on list,
                // so the map below can check is_empty()
                {
                    let popper = IdlePopper {
                        key: &self.key,
                        list,
                    };
                    popper.pop(&expiration, now)
                }
                .map(|e| (e, list.is_empty()))
            });

            let (entry, empty) = if let Some((e, empty)) = maybe_entry {
                (Some(e), empty)
            } else {
                // No entry found means nuke the list for sure.
                (None, true)
            };
            if empty {
                //TODO: This could be done with the HashMap::entry API instead.
                inner.idle.remove(&self.key);
            }

            if entry.is_none() && self.waiter.is_none() {
                let (tx, mut rx) = oneshot::channel();
                trace!("checkout waiting for idle connection: {:?}", self.key);
                let id = inner.register_waiter(self.key.clone(), tx);

                // register the waker with this oneshot
                assert!(Pin::new(&mut rx).poll(cx).is_pending());
                self.waiter = Some((id, rx));
            }

            entry
        };

        entry.map(|e| self.pool.reuse(&self.key, e.value))
    }
}

impl<T: Poolable, K: Key> Future for Checkout<T, K> {
    type Output = Result<Pooled<T, K>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        if let Some(pooled) = ready!(self.poll_waiter(cx)?) {
            return Poll::Ready(Ok(pooled));
        }

        if let Some(pooled) = self.checkout(cx) {
            Poll::Ready(Ok(pooled))
        } else if !self.pool.is_enabled() {
            Poll::Ready(Err(Error::PoolDisabled))
        } else {
            // There's a new waiter, already registered in self.checkout()
            debug_assert!(self.waiter.is_some());
            Poll::Pending
        }
    }
}

impl<T: Poolable, K: Key> Drop for Checkout<T, K> {
    fn drop(&mut self) {
        let Some((id, mut rx)) = self.waiter.take() else {
            return;
        };
        trace!("checkout dropped for {:?}", self.key);
        let received = if let Some(Ok(mut inner)) = self.pool.inner.as_ref().map(|i| i.lock()) {
            // Closing and inspecting while holding the pool lock serializes this
            // with put(): either the handoff already happened or it cannot happen.
            rx.close();
            let received = rx.try_recv().ok().flatten();
            inner.remove_waiter(&self.key, id);
            received
        } else {
            None
        };
        // A unique, still-open value returns to the pool after unlocking. A
        // shared value was already considered for retention, so reuse() won't reinsert it.
        if let Some(Ok(value)) = received {
            drop(self.pool.reuse(&self.key, value));
        }
    }
}

// FIXME: allow() required due to `impl Trait` leaking types to this lint
#[allow(missing_debug_implementations)]
pub struct Connecting<T: Poolable, K: Key> {
    key: K,
    pool: WeakOpt<Mutex<PoolInner<T, K>>>,
    failed: bool,
}

impl<T: Poolable, K: Key> Connecting<T, K> {
    pub fn failed(mut self) {
        self.failed = true;
    }

    pub fn alpn_h2(self, pool: &Pool<T, K>) -> Option<Self> {
        debug_assert!(
            self.pool.0.is_none(),
            "Connecting::alpn_h2 but already Http2"
        );

        pool.connecting(&self.key, Ver::Http2)
    }
}

impl<T: Poolable, K: Key> Drop for Connecting<T, K> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            // No need to panic on drop, that could abort!
            if let Ok(mut inner) = pool.lock() {
                inner.connected(&self.key, !self.failed);
            }
        }
    }
}

struct Expiration(Option<Duration>);

impl Expiration {
    fn new(dur: Option<Duration>) -> Expiration {
        Expiration(dur)
    }

    fn expires(&self, instant: Instant, now: Instant) -> bool {
        match self.0 {
            // Avoid `Instant::elapsed` to avoid issues like rust-lang/rust#86470.
            Some(timeout) => now.saturating_duration_since(instant) > timeout,
            None => false,
        }
    }
}

struct IdleTask<T, K: Key> {
    timer: Timer,
    duration: Duration,
    pool: WeakOpt<Mutex<PoolInner<T, K>>>,
    // This allows the IdleTask to be notified as soon as the entire
    // Pool is fully dropped, and shutdown. This channel is never sent on,
    // but Err(Canceled) will be received when the Pool is dropped.
    pool_drop_notifier: oneshot::Receiver<Infallible>,
}

impl<T: Poolable + 'static, K: Key> IdleTask<T, K> {
    async fn run(self) {
        use futures_util::future;

        let mut sleep = self.timer.sleep_until(self.timer.now() + self.duration);
        let mut on_pool_drop = self.pool_drop_notifier;
        loop {
            match future::select(&mut on_pool_drop, &mut sleep).await {
                future::Either::Left(_) => {
                    // pool dropped, bah-bye
                    break;
                }
                future::Either::Right(((), _)) => {
                    if let Some(inner) = self.pool.upgrade() {
                        if let Ok(mut inner) = inner.lock() {
                            trace!("idle interval checking for expired");
                            inner.clear_expired();
                            if inner.idle.is_empty() {
                                inner.idle_interval_ref = None;
                                trace!("pool empty, canceling idle interval");
                                return;
                            }
                        }
                    }

                    let deadline = self.timer.now() + self.duration;
                    self.timer.reset(&mut sleep, deadline);
                }
            }
        }

        trace!("pool closed, canceling idle interval");
        return;
    }
}

impl<T> WeakOpt<T> {
    fn none() -> Self {
        WeakOpt(None)
    }

    fn downgrade(arc: &Arc<T>) -> Self {
        WeakOpt(Some(Arc::downgrade(arc)))
    }

    fn upgrade(&self) -> Option<Arc<T>> {
        self.0.as_ref().and_then(Weak::upgrade)
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    #[derive(Clone)]
    struct NoExecutor;

    impl hyper::rt::Executor<exec::BoxSendFuture> for NoExecutor {
        fn execute(&self, _: exec::BoxSendFuture) {}
    }

    #[derive(Clone)]
    struct TestConnection {
        id: usize,
        closed: Arc<AtomicBool>,
        shared: bool,
    }

    impl TestConnection {
        fn new(id: usize, shared: bool) -> Self {
            Self { id, closed: Arc::default(), shared }
        }
    }

    impl Poolable for TestConnection {
        fn is_open(&self) -> bool {
            !self.closed.load(Ordering::SeqCst)
        }

        fn reserve(self) -> Reservation<Self> {
            #[cfg(feature = "http2")]
            if self.shared {
                return Reservation::Shared(self.clone(), self);
            }
            Reservation::Unique(self)
        }

        fn can_share(&self) -> bool {
            self.shared
        }
    }

    fn pool(timeout: Option<Duration>) -> Pool<TestConnection, &'static str> {
        pool_with_origin_limit(timeout, usize::MAX)
    }

    fn pool_with_origin_limit(
        timeout: Option<Duration>,
        max_idle_origins: usize,
    ) -> Pool<TestConnection, &'static str> {
        Pool::new(
            Config {
                idle_timeout: timeout,
                max_idle_per_host: 1,
                max_idle_origins,
            },
            NoExecutor,
            None::<Timer>,
        )
    }

    fn check(pool: &Pool<TestConnection, &'static str>, key: &'static str, id: usize) {
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut next = pool.checkout(key);
        match Pin::new(&mut next).poll(cx) {
            Poll::Ready(Ok(conn)) => assert_eq!(conn.id, id),
            _ => panic!("expected a reusable connection"),
        }
    }

    #[test]
    fn canceled_checkout_returns_delivered_unique_connection() {
        let pool = pool(None);
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut stale = pool.checkout("origin");
        assert!(Pin::new(&mut stale).poll(cx).is_pending());
        drop(pool.pooled(pool.connecting(&"origin", Ver::Auto).unwrap(), TestConnection::new(1, false)));
        assert!(pool.locked().idle.is_empty());
        drop(stale);
        check(&pool, "origin", 1);
    }

    #[test]
    fn canceled_middle_and_stale_checkouts_preserve_fifo_handoff() {
        #[derive(Default)]
        struct Wakes(AtomicUsize);

        impl Wake for Wakes {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let pool = pool(None);
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut stale = pool.checkout("origin");
        assert!(Pin::new(&mut stale).poll(cx).is_pending());
        pool.connecting(&"origin", Ver::Http2).unwrap().failed();

        let first_wakes = Arc::new(Wakes::default());
        let first_waker = Waker::from(first_wakes.clone());
        let first_cx = &mut task::Context::from_waker(&first_waker);
        let last_wakes = Arc::new(Wakes::default());
        let last_waker = Waker::from(last_wakes.clone());
        let last_cx = &mut task::Context::from_waker(&last_waker);
        let mut first = pool.checkout("origin");
        let mut middle = pool.checkout("origin");
        let mut last = pool.checkout("origin");
        let mut other = pool.checkout("other");
        assert!(Pin::new(&mut first).poll(first_cx).is_pending());
        assert!(Pin::new(&mut middle).poll(cx).is_pending());
        assert!(Pin::new(&mut last).poll(last_cx).is_pending());
        assert!(Pin::new(&mut other).poll(cx).is_pending());
        drop(stale);
        drop(middle);
        drop(other);
        assert!(!pool.locked().waiters.contains_key("other"));

        drop(pool.pooled(
            pool.connecting(&"origin", Ver::Auto).unwrap(),
            TestConnection::new(1, false),
        ));
        assert_eq!(first_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(last_wakes.0.load(Ordering::SeqCst), 0);
        let Poll::Ready(Ok(conn)) = Pin::new(&mut first).poll(first_cx) else {
            panic!("expected the first checkout to receive the returned connection");
        };
        assert_eq!(conn.id, 1);
        assert!(conn.is_reused());
        drop(conn);
        assert_eq!(last_wakes.0.load(Ordering::SeqCst), 1);
        let Poll::Ready(Ok(conn)) = Pin::new(&mut last).poll(last_cx) else {
            panic!("expected the last checkout to receive the reused connection");
        };
        assert_eq!(conn.id, 1);
        assert!(pool.locked().waiters.is_empty());
        drop(conn);
        check(&pool, "origin", 1);
    }

    #[test]
    fn idle_origin_limit_keeps_admitted_origins_and_hands_off_overflow() {
        let pool = pool_with_origin_limit(None, 1);
        drop(pool.pooled(
            pool.connecting(&"kept", Ver::Auto).unwrap(),
            TestConnection::new(1, false),
        ));
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut waiting = pool.checkout("overflow");
        assert!(Pin::new(&mut waiting).poll(cx).is_pending());
        let active = pool.pooled(
            pool.connecting(&"overflow", Ver::Auto).unwrap(),
            TestConnection::new(2, false),
        );
        assert!(active.is_open());
        drop(active);
        let Poll::Ready(Ok(handed_off)) = Pin::new(&mut waiting).poll(cx) else {
            panic!("expected handoff at capacity");
        };
        assert_eq!(handed_off.id, 2);
        let overflow = Arc::downgrade(&handed_off.closed);
        drop(handed_off);
        assert!(overflow.upgrade().is_none());

        let mut next = pool.checkout("kept");
        let Poll::Ready(Ok(active)) = Pin::new(&mut next).poll(cx) else {
            panic!("expected the retained origin to stay reusable");
        };
        assert_eq!(active.id, 1);
        assert!(pool.locked().idle.is_empty(), "checkout freed the origin slot");

        drop(pool.pooled(
            pool.connecting(&"overflow", Ver::Auto).unwrap(),
            TestConnection::new(3, false),
        ));
        drop(active);
        assert_eq!(pool.locked().idle.len(), 1);
        check(&pool, "overflow", 3);
    }

    #[test]
    fn idle_origin_limit_does_not_reduce_the_per_host_limit() {
        let pool = Pool::new(
            Config {
                idle_timeout: None,
                max_idle_per_host: 2,
                max_idle_origins: 1,
            },
            NoExecutor,
            None::<Timer>,
        );
        for id in 1..=3 {
            drop(pool.pooled(
                pool.connecting(&"origin", Ver::Auto).unwrap(),
                TestConnection::new(id, false),
            ));
        }
        let inner = pool.locked();
        let ids: Vec<_> = inner.idle["origin"].iter().map(|entry| entry.value.id).collect();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn idle_origin_limit_reclaims_closed_and_expired_origins_without_a_timer() {
        let pool = pool_with_origin_limit(Some(Duration::from_secs(5)), 1);
        let first = TestConnection::new(1, false);
        let closed = first.closed.clone();
        drop(pool.pooled(pool.connecting(&"closed", Ver::Auto).unwrap(), first));
        closed.store(true, Ordering::SeqCst);
        drop(pool.pooled(
            pool.connecting(&"old", Ver::Auto).unwrap(),
            TestConnection::new(2, false),
        ));
        {
            let mut inner = pool.locked();
            assert_eq!(inner.idle.len(), 1);
            assert!(!inner.idle.contains_key("closed"));
            inner.idle.get_mut("old").unwrap()[0].idle_at -= Duration::from_secs(6);
        }

        drop(pool.pooled(
            pool.connecting(&"fresh", Ver::Auto).unwrap(),
            TestConnection::new(3, false),
        ));
        {
            let inner = pool.locked();
            assert_eq!(inner.idle.len(), 1);
            assert!(!inner.idle.contains_key("old"));
        }
        check(&pool, "fresh", 3);
    }

    #[test]
    fn zero_idle_origins_preserves_unique_handoff_without_retention() {
        let pool = pool_with_origin_limit(None, 0);
        assert!(pool.is_enabled());
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut waiting = pool.checkout("origin");
        assert!(Pin::new(&mut waiting).poll(cx).is_pending());
        let value = TestConnection::new(1, false);
        let handle = Arc::downgrade(&value.closed);
        drop(pool.pooled(pool.connecting(&"origin", Ver::Auto).unwrap(), value));
        let Poll::Ready(Ok(handed_off)) = Pin::new(&mut waiting).poll(cx) else {
            panic!("expected handoff with retention disabled");
        };
        assert_eq!(handed_off.id, 1);
        drop(handed_off);
        assert!(handle.upgrade().is_none());
        assert!(pool.locked().idle.is_empty());
    }

    #[cfg(feature = "http2")]
    #[test]
    fn zero_idle_origins_preserves_shared_completion_and_handoff() {
        let pool = pool_with_origin_limit(None, 0);
        let owner = pool.connecting(&"origin", Ver::Http2).unwrap();
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut waiting = pool.checkout("origin");
        assert!(Pin::new(&mut waiting).poll(cx).is_pending());
        assert!(pool.connecting(&"origin", Ver::Http2).is_none());

        let value = TestConnection::new(1, true);
        let handle = Arc::downgrade(&value.closed);
        let active = pool.pooled(owner, value);
        let Poll::Ready(Ok(handed_off)) = Pin::new(&mut waiting).poll(cx) else {
            panic!("expected shared handoff with retention disabled");
        };
        assert_eq!(handed_off.id, active.id);
        assert!(active.is_open());
        {
            let inner = pool.locked();
            assert!(inner.idle.is_empty());
            assert!(inner.connecting.is_empty());
            assert!(inner.waiters.is_empty());
        }
        drop(handed_off);
        drop(active);
        assert!(handle.upgrade().is_none());
    }

    #[test]
    fn unlimited_idle_origins_preserve_reuse_across_origins() {
        let pool = pool(None);
        for (key, id) in [("first", 1), ("second", 2), ("third", 3)] {
            drop(pool.pooled(
                pool.connecting(&key, Ver::Auto).unwrap(),
                TestConnection::new(id, false),
            ));
        }
        assert_eq!(pool.locked().idle.len(), 3);
        check(&pool, "first", 1);
        check(&pool, "second", 2);
        check(&pool, "third", 3);
    }

    #[test]
    fn closed_or_expired_entry_cannot_block_return_and_zero_does_not_retain() {
        let pool = pool(Some(Duration::from_secs(5)));
        let expired = TestConnection::new(1, false);
        drop(pool.pooled(pool.connecting(&"expired", Ver::Auto).unwrap(), expired));
        pool.locked().idle.get_mut("expired").unwrap()[0].idle_at -= Duration::from_secs(6);
        drop(pool.pooled(pool.connecting(&"expired", Ver::Auto).unwrap(), TestConnection::new(2, false)));
        check(&pool, "expired", 2);

        let stale = TestConnection::new(3, false);
        let closed = stale.closed.clone();
        drop(pool.pooled(pool.connecting(&"closed", Ver::Auto).unwrap(), stale));
        closed.store(true, Ordering::SeqCst);
        drop(pool.pooled(pool.connecting(&"closed", Ver::Auto).unwrap(), TestConnection::new(4, false)));
        check(&pool, "closed", 4);

        let zero = self::pool(Some(Duration::ZERO));
        let value = TestConnection::new(5, false);
        let handle = Arc::downgrade(&value.closed);
        drop(zero.pooled(zero.connecting(&"origin", Ver::Auto).unwrap(), value));
        assert!(handle.upgrade().is_none());
        assert!(zero.locked().idle.is_empty());
        let cx = &mut task::Context::from_waker(Waker::noop());
        let mut waiting = zero.checkout("origin");
        assert!(Pin::new(&mut waiting).poll(cx).is_pending());
        drop(zero.pooled(zero.connecting(&"origin", Ver::Auto).unwrap(), TestConnection::new(6, false)));
        assert!(matches!(Pin::new(&mut waiting).poll(cx), Poll::Ready(Ok(conn)) if conn.id == 6));
        assert!(zero.locked().idle.is_empty());
    }

    #[cfg(feature = "http2")]
    #[test]
    fn shared_closed_slot_is_replaced_and_abandonment_is_distinct_from_failure() {
        let pool = pool(None);
        let cx = &mut task::Context::from_waker(Waker::noop());
        let first = TestConnection::new(1, true);
        let closed = first.closed.clone();
        drop(pool.pooled(pool.connecting(&"origin", Ver::Http2).unwrap(), first));
        closed.store(true, Ordering::SeqCst);
        drop(pool.pooled(pool.connecting(&"origin", Ver::Http2).unwrap(), TestConnection::new(2, true)));
        check(&pool, "origin", 2);

        let owner = pool.connecting(&"other", Ver::Http2).unwrap();
        let mut waiter = pool.checkout("other");
        assert!(Pin::new(&mut waiter).poll(cx).is_pending());
        assert!(pool.connecting(&"other", Ver::Http2).is_none());
        drop(owner);
        assert!(matches!(Pin::new(&mut waiter).poll(cx), Poll::Ready(Err(Error::ConnectingAbandoned))));

        let next = pool.connecting(&"other", Ver::Http2).unwrap();
        let mut waiter = pool.checkout("other");
        assert!(Pin::new(&mut waiter).poll(cx).is_pending());
        next.failed();
        assert!(matches!(Pin::new(&mut waiter).poll(cx), Poll::Ready(Err(Error::CheckoutNoLongerWanted))));
    }

    #[test]
    fn idle_timer_executor_is_called_outside_pool_lock() {
        #[derive(Clone)]
        struct CheckExecutor {
            pool: Arc<Mutex<Option<Weak<Mutex<PoolInner<TestConnection, &'static str>>>>>>,
            executed: Arc<AtomicBool>,
        }

        impl hyper::rt::Executor<exec::BoxSendFuture> for CheckExecutor {
            fn execute(&self, _: exec::BoxSendFuture) {
                let pool = self.pool.lock().unwrap().as_ref().unwrap().upgrade().unwrap();
                assert!(pool.try_lock().is_ok(), "idle task was submitted under the pool mutex");
                self.executed.store(true, Ordering::SeqCst);
            }
        }

        #[derive(Clone)]
        struct NeverTimer;

        struct NeverSleep;

        impl Future for NeverSleep {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut task::Context<'_>) -> Poll<()> {
                Poll::Pending
            }
        }

        impl hyper::rt::Sleep for NeverSleep {}

        impl hyper::rt::Timer for NeverTimer {
            fn sleep(&self, _: Duration) -> Pin<Box<dyn hyper::rt::Sleep>> {
                Box::pin(NeverSleep)
            }

            fn sleep_until(&self, _: Instant) -> Pin<Box<dyn hyper::rt::Sleep>> {
                Box::pin(NeverSleep)
            }
        }

        let executor = CheckExecutor { pool: Arc::default(), executed: Arc::default() };
        let pool = Pool::new(
            Config {
                idle_timeout: Some(Duration::from_secs(5)),
                max_idle_per_host: 1,
                max_idle_origins: usize::MAX,
            },
            executor.clone(),
            Some(NeverTimer),
        );
        *executor.pool.lock().unwrap() = Some(Arc::downgrade(pool.inner.as_ref().unwrap()));
        drop(pool.pooled(pool.connecting(&"origin", Ver::Auto).unwrap(), TestConnection::new(1, false)));
        assert!(executor.executed.load(Ordering::SeqCst));
        check(&pool, "origin", 1);
    }
}
