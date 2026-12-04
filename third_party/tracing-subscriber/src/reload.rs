//! Wrapper for a `Layer` to allow it to be dynamically reloaded.
//!
//! This module provides a [`Layer` type] implementing the [`Layer` trait] or [`Filter` trait]
//! which wraps another type implementing the corresponding trait. This
//! allows the wrapped type to be replaced with another
//! instance of that type at runtime.
//!
//! This can be used in cases where a subset of `Layer` or `Filter` functionality
//! should be dynamically reconfigured, such as when filtering directives may
//! change at runtime. Note that this layer introduces a (relatively small)
//! amount of overhead, and should thus only be used as needed.
//!
//! # Examples
//!
//! Reloading a [global filtering](crate::layer#global-filtering) layer:
//!
//! ```rust
//! # use tracing::info;
//! use tracing_subscriber::{filter, fmt, reload, prelude::*};
//! let filter = filter::LevelFilter::WARN;
//! let (filter, reload_handle) = reload::Layer::new(filter);
//! tracing_subscriber::registry()
//!   .with(filter)
//!   .with(fmt::Layer::default())
//!   .init();
//! #
//! # // specifying the Registry type is required
//! # let _: &reload::Handle<filter::LevelFilter, tracing_subscriber::Registry> = &reload_handle;
//! #
//! info!("This will be ignored");
//! reload_handle.modify(|filter| *filter = filter::LevelFilter::INFO);
//! info!("This will be logged");
//! ```
//!
//! Reloading a [`Filtered`](crate::filter::Filtered) layer:
//!
//! ```rust
//! # use tracing::info;
//! use tracing_subscriber::{filter, fmt, reload, prelude::*};
//! let filtered_layer = fmt::Layer::default().with_filter(filter::LevelFilter::WARN);
//! let (filtered_layer, reload_handle) = reload::Layer::new(filtered_layer);
//! #
//! # // specifying the Registry type is required
//! # let _: &reload::Handle<filter::Filtered<fmt::Layer<tracing_subscriber::Registry>,
//! # filter::LevelFilter, tracing_subscriber::Registry>,tracing_subscriber::Registry>
//! # = &reload_handle;
//! #
//! tracing_subscriber::registry()
//!   .with(filtered_layer)
//!   .init();
//! info!("This will be ignored");
//! reload_handle.modify(|layer| *layer.filter_mut() = filter::LevelFilter::INFO);
//! info!("This will be logged");
//! ```
//!
//! ## Note
//!
//! The [`Layer`] implementation is unable to implement downcasting functionality,
//! so certain [`Layer`] will fail to downcast if wrapped in a `reload::Layer`.
//!
//! If you only want to be able to dynamically change the
//! `Filter` on a layer, prefer wrapping that `Filter` in the `reload::Layer`.
//!
//! [`Filter` trait]: crate::layer::Filter
//! [`Layer` type]: Layer
//! [`Layer` trait]: super::layer::Layer
use crate::layer;
use crate::sync::RwLock;

use core::any::TypeId;
use std::{
    error, fmt,
    marker::PhantomData,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
};
use tracing_core::{
    callsite, span,
    subscriber::{Interest, Subscriber},
    Dispatch, Event, LevelFilter, Metadata,
};

// A rebuild can finish after a newer rebuild and publish its older interests
// and max level. Detect overlapping updates without holding a lock across
// rebuild callbacks.
static RELOAD_REVISION: AtomicUsize = AtomicUsize::new(0);

/// Wraps a `Layer` or `Filter`, allowing it to be reloaded dynamically at runtime.
#[derive(Debug)]
pub struct Layer<L, S> {
    // TODO(eliza): this once used a `crossbeam_util::ShardedRwLock`. We may
    // eventually wish to replace it with a sharded lock implementation on top
    // of our internal `RwLock` wrapper type. If possible, we should profile
    // this first to determine if it's necessary.
    inner: Arc<RwLock<L>>,
    _s: PhantomData<fn(S)>,
}

/// Allows reloading the state of an associated [`Layer`](crate::layer::Layer).
#[derive(Debug)]
pub struct Handle<L, S> {
    inner: Weak<RwLock<L>>,
    _s: PhantomData<fn(S)>,
}

/// Indicates that an error occurred when reloading a layer.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
}

#[derive(Debug)]
enum ErrorKind {
    SubscriberGone,
    Poisoned,
}

// ===== impl Layer =====

impl<L, S> crate::Layer<S> for Layer<L, S>
where
    L: crate::Layer<S> + 'static,
    S: Subscriber,
{
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        try_lock!(self.inner.read()).on_register_dispatch(subscriber);
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        try_lock!(self.inner.write(), else return).on_layer(subscriber);
    }

    #[inline]
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        try_lock!(self.inner.read(), else return Interest::sometimes()).register_callsite(metadata)
    }

    #[inline]
    fn enabled(&self, metadata: &Metadata<'_>, ctx: layer::Context<'_, S>) -> bool {
        try_lock!(self.inner.read(), else return false).enabled(metadata, ctx)
    }

    #[inline]
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_new_span(attrs, id, ctx)
    }

    #[inline]
    fn on_record(&self, span: &span::Id, values: &span::Record<'_>, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_record(span, values, ctx)
    }

    #[inline]
    fn on_follows_from(&self, span: &span::Id, follows: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_follows_from(span, follows, ctx)
    }

    #[inline]
    fn event_enabled(&self, event: &Event<'_>, ctx: layer::Context<'_, S>) -> bool {
        try_lock!(self.inner.read(), else return false).event_enabled(event, ctx)
    }

    #[inline]
    fn on_event(&self, event: &Event<'_>, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_event(event, ctx)
    }

    #[inline]
    fn on_enter(&self, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_enter(id, ctx)
    }

    #[inline]
    fn on_exit(&self, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_exit(id, ctx)
    }

    #[inline]
    fn on_close(&self, id: span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_close(id, ctx)
    }

    #[inline]
    fn on_id_change(&self, old: &span::Id, new: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_id_change(old, new, ctx)
    }

    #[inline]
    fn max_level_hint(&self) -> Option<LevelFilter> {
        try_lock!(self.inner.read(), else return None).max_level_hint()
    }

    #[doc(hidden)]
    unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
        // Safety: it is generally unsafe to downcast through a reload, because
        // the pointer can be invalidated after the lock is dropped.
        // `NoneLayerMarker` is a special case because it
        // is never dereferenced.
        //
        // Additionally, even if the marker type *is* dereferenced (which it
        // never will be), the pointer should be valid even if the subscriber
        // is reloaded, because all `NoneLayerMarker` pointers that we return
        // actually point to the global static singleton `NoneLayerMarker`,
        // rather than to a field inside the lock.
        if id == TypeId::of::<layer::NoneLayerMarker>() {
            unsafe { return try_lock!(self.inner.read(), else return None).downcast_raw(id) }
        }

        None
    }
}

// ===== impl Filter =====

#[cfg(all(feature = "registry", feature = "std"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "registry", feature = "std"))))]
impl<S, L> crate::layer::Filter<S> for Layer<L, S>
where
    L: crate::layer::Filter<S> + 'static,
    S: Subscriber,
{
    #[inline]
    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        try_lock!(self.inner.read(), else return Interest::sometimes()).callsite_enabled(metadata)
    }

    #[inline]
    fn enabled(&self, metadata: &Metadata<'_>, ctx: &layer::Context<'_, S>) -> bool {
        try_lock!(self.inner.read(), else return false).enabled(metadata, ctx)
    }

    #[inline]
    fn event_enabled(&self, event: &Event<'_>, ctx: &layer::Context<'_, S>) -> bool {
        try_lock!(self.inner.read(), else return false).event_enabled(event, ctx)
    }

    #[inline]
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_new_span(attrs, id, ctx)
    }

    #[inline]
    fn on_record(&self, span: &span::Id, values: &span::Record<'_>, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_record(span, values, ctx)
    }

    #[inline]
    fn on_enter(&self, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_enter(id, ctx)
    }

    #[inline]
    fn on_exit(&self, id: &span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_exit(id, ctx)
    }

    #[inline]
    fn on_close(&self, id: span::Id, ctx: layer::Context<'_, S>) {
        try_lock!(self.inner.read()).on_close(id, ctx)
    }

    #[inline]
    fn max_level_hint(&self) -> Option<LevelFilter> {
        try_lock!(self.inner.read(), else return None).max_level_hint()
    }
}

impl<L, S> Layer<L, S> {
    /// Wraps the given [`Layer`] or [`Filter`], returning a `reload::Layer`
    /// and a `Handle` that allows the inner value to be modified at runtime.
    ///
    /// [`Layer`]: crate::layer::Layer
    /// [`Filter`]: crate::layer::Filter
    pub fn new(inner: L) -> (Self, Handle<L, S>) {
        let this = Self {
            inner: Arc::new(RwLock::new(inner)),
            _s: PhantomData,
        };
        let handle = this.handle();
        (this, handle)
    }

    /// Returns a `Handle` that can be used to reload the wrapped [`Layer`] or [`Filter`].
    ///
    /// [`Layer`]: crate::layer::Layer
    /// [`Filter`]: crate::layer::Filter
    pub fn handle(&self) -> Handle<L, S> {
        Handle {
            inner: Arc::downgrade(&self.inner),
            _s: PhantomData,
        }
    }
}

// ===== impl Handle =====

impl<L, S> Handle<L, S> {
    /// Replace the current [`Layer`] or [`Filter`] with the provided `new_value`.
    ///
    /// [`Handle::reload`] cannot be used with the [`Filtered`] layer; use
    /// [`Handle::modify`] instead (see [this issue] for additional details).
    ///
    /// However, if only the [`Filter`] needs to be modified, use
    /// `reload::Layer` to wrap the `Filter` directly.
    ///
    /// Replacement does not run the new value's initialization callbacks
    /// (`on_layer` or `on_register_dispatch`), replay callbacks for live
    /// spans, or transfer state from the old value. For a layer or filter
    /// that relies on this state, use [`Handle::modify`] to update its
    /// configuration in place.
    ///
    /// [`Layer`]: crate::layer::Layer
    /// [`Filter`]: crate::layer::Filter
    /// [`Filtered`]: crate::filter::Filtered
    ///
    /// [this issue]: https://github.com/tokio-rs/tracing/issues/1629
    pub fn reload(&self, new_value: impl Into<L>) -> Result<(), Error> {
        let inner = self.inner()?;
        // Conversion and destruction may run user code that calls this layer.
        let new_value = new_value.into();
        let previous = {
            let mut lock = inner.write().map_err(|_| Error::poisoned())?;
            core::mem::replace(&mut *lock, new_value)
        };

        Self::refresh_interest();
        drop(previous);
        Ok(())
    }

    /// Invokes a closure with a mutable reference to the current layer or filter,
    /// allowing it to be modified in place.
    ///
    /// The closure runs with an exclusive lock held. It must not call back into
    /// this layer or its handle, for example by emitting a trace that the layer
    /// would process. Prepare expensive state outside the closure and batch
    /// related changes to avoid rebuilding callsite interests for each one.
    pub fn modify(&self, f: impl FnOnce(&mut L)) -> Result<(), Error> {
        let inner = self.inner()?;
        {
            let mut lock = inner.write().map_err(|_| Error::poisoned())?;
            f(&mut *lock);
        }

        Self::refresh_interest();
        Ok(())
    }

    fn refresh_interest() {
        RELOAD_REVISION.fetch_add(1, Ordering::SeqCst);
        loop {
            let revision = RELOAD_REVISION.load(Ordering::SeqCst);
            // The layer lock must not be held: rebuilding calls the new layer.
            callsite::rebuild_interest_cache();
            if revision == RELOAD_REVISION.load(Ordering::SeqCst) {
                break;
            }
        }

        // The tracing max level is recomputed by the rebuild above.
        #[cfg(feature = "tracing-log")]
        crate::util::refresh_log_level();
    }

    /// Returns a clone of the layer or filter's current value if it still exists.
    /// Returns `None` if the subscriber has been dropped or the lock is poisoned.
    pub fn clone_current(&self) -> Option<L>
    where
        L: Clone,
    {
        self.with_current(L::clone).ok()
    }

    /// Invokes a closure with a borrowed reference to the current layer or filter,
    /// returning the result (or an error if the subscriber no longer exists or its
    /// lock is poisoned).
    ///
    /// The closure runs with a read lock held and must not call back into this
    /// layer or its handle; a writer may be waiting.
    pub fn with_current<T>(&self, f: impl FnOnce(&L) -> T) -> Result<T, Error> {
        let inner = self.inner()?;
        let inner = inner.read().map_err(|_| Error::poisoned())?;
        Ok(f(&*inner))
    }

    fn inner(&self) -> Result<Arc<RwLock<L>>, Error> {
        self.inner.upgrade().ok_or(Error {
            kind: ErrorKind::SubscriberGone,
        })
    }
}

impl<L, S> Clone for Handle<L, S> {
    fn clone(&self) -> Self {
        Handle {
            inner: self.inner.clone(),
            _s: PhantomData,
        }
    }
}

// ===== impl Error =====

impl Error {
    fn poisoned() -> Self {
        Self {
            kind: ErrorKind::Poisoned,
        }
    }

    /// Returns `true` if this error occurred because a panic poisoned the layer's lock.
    pub fn is_poisoned(&self) -> bool {
        matches!(self.kind, ErrorKind::Poisoned)
    }

    /// Returns `true` if this error occurred because the `Subscriber`
    /// containing the reloadable layer was dropped.
    pub fn is_dropped(&self) -> bool {
        matches!(self.kind, ErrorKind::SubscriberGone)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self.kind {
            ErrorKind::SubscriberGone => "subscriber no longer exists",
            ErrorKind::Poisoned => "lock poisoned",
        };
        f.pad(msg)
    }
}

impl error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "registry")]
    use crate::{layer::SubscriberExt, Registry};

    #[test]
    fn dropped_handles_report_dropped_subscriber() {
        let (layer, handle) = Layer::<u8, ()>::new(1);
        assert_eq!(handle.clone_current(), Some(1));
        drop(layer);

        assert!(handle.with_current(|_| ()).unwrap_err().is_dropped());
        assert!(handle.modify(|_| {}).unwrap_err().is_dropped());
        assert!(handle.reload(2u8).unwrap_err().is_dropped());
        assert!(handle.clone_current().is_none());
    }

    #[cfg(not(feature = "parking_lot"))]
    #[test]
    fn poisoned_handles_report_poison_without_panicking() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let (_layer, handle) = Layer::<u8, ()>::new(1);
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = handle.modify(|_| panic!("poison test lock"));
        }))
        .is_err());

        assert!(handle.with_current(|_| ()).unwrap_err().is_poisoned());
        assert!(handle.modify(|_| {}).unwrap_err().is_poisoned());
        assert!(handle.reload(2u8).unwrap_err().is_poisoned());
        assert!(handle.clone_current().is_none());
    }

    // Keep each test that depends on process-wide callsite or logger state
    // isolated, and detect a reload deadlock without hanging the suite.
    #[cfg(feature = "registry")]
    fn in_fresh_process(test: &str, run: impl FnOnce()) {
        use std::{
            env,
            process::Command,
            thread,
            time::{Duration, Instant},
        };

        const CHILD: &str = "TRACING_SUBSCRIBER_RELOAD_TEST_CHILD";
        let module = module_path!().split_once("::").unwrap().1;
        let name = alloc::format!("{}::{}", module, test);
        if env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(&name)) {
            run();
            return;
        }

        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, &name)
            .spawn()
            .unwrap();
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{} failed in a fresh process", name);
                break;
            }
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{} timed out in a fresh process", name);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(feature = "registry")]
    #[test]
    fn a_thread_without_the_scoped_default_can_refresh_it() {
        use tracing_core::LevelFilter;

        in_fresh_process("a_thread_without_the_scoped_default_can_refresh_it", || {
            let (layer, handle) = Layer::new(crate::filter::LevelFilter::ERROR);
            let dispatch = Dispatch::new(Registry::default().with(layer));
            tracing_core::dispatcher::with_default(&dispatch, || {
                assert_eq!(LevelFilter::current(), LevelFilter::ERROR);
                std::thread::spawn(move || handle.reload(crate::filter::LevelFilter::TRACE))
                    .join()
                    .unwrap()
                    .unwrap();
                assert_eq!(LevelFilter::current(), LevelFilter::TRACE);
                assert!(tracing::enabled!(tracing::Level::INFO));
            });
        });
    }

    #[cfg(feature = "registry")]
    #[test]
    fn filtered_events_are_checked_before_and_after_reload() {
        use std::sync::atomic::AtomicUsize;
        use tracing::field::{Field, Visit};

        struct FieldFilter(bool);

        impl layer::Filter<Registry> for FieldFilter {
            fn enabled(&self, _: &Metadata<'_>, _: &layer::Context<'_, Registry>) -> bool {
                true
            }

            fn event_enabled(&self, event: &Event<'_>, _: &layer::Context<'_, Registry>) -> bool {
                #[derive(Default)]
                struct Allow(bool);

                impl Visit for Allow {
                    fn record_debug(&mut self, _: &Field, _: &dyn fmt::Debug) {}

                    fn record_bool(&mut self, field: &Field, value: bool) {
                        if field.name() == "allow" {
                            self.0 = value;
                        }
                    }
                }

                let mut allow = Allow::default();
                event.record(&mut allow);
                allow.0 == self.0
            }
        }

        struct Count(Arc<AtomicUsize>);
        impl<S: Subscriber> crate::Layer<S> for Count {
            fn on_event(&self, _: &Event<'_>, _: layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn emit() {
            tracing::info!(allow = true);
        }

        in_fresh_process(
            "filtered_events_are_checked_before_and_after_reload",
            || {
                use crate::Layer as _;

                let count = Arc::new(AtomicUsize::new(0));
                let direct =
                    Registry::default().with(Count(count.clone()).with_filter(FieldFilter(false)));
                tracing::subscriber::with_default(direct, emit);
                assert_eq!(count.load(Ordering::Relaxed), 0);

                let (filter, handle) = Layer::new(FieldFilter(false));
                let wrapped = Registry::default().with(Count(count.clone()).with_filter(filter));
                tracing::subscriber::with_default(wrapped, || {
                    emit();
                    assert_eq!(count.load(Ordering::Relaxed), 0);
                    handle.reload(FieldFilter(true)).unwrap();
                    emit();
                    assert_eq!(count.load(Ordering::Relaxed), 1);
                    handle.reload(FieldFilter(false)).unwrap();
                    emit();
                    assert_eq!(count.load(Ordering::Relaxed), 1);
                });
            },
        );
    }

    #[cfg(feature = "registry")]
    #[test]
    fn reload_conversion_and_drop_can_emit_traces() {
        use std::sync::atomic::AtomicUsize;

        struct EmitsOnDrop(Arc<AtomicUsize>);
        impl<S: Subscriber> crate::Layer<S> for EmitsOnDrop {
            fn on_event(&self, event: &Event<'_>, _: layer::Context<'_, S>) {
                if event.metadata().target() == "reload_conversion_and_drop" {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        impl Drop for EmitsOnDrop {
            fn drop(&mut self) {
                tracing::error!(target: "reload_conversion_and_drop", "drop");
            }
        }

        struct Replacement(Arc<AtomicUsize>);
        impl From<Replacement> for EmitsOnDrop {
            fn from(value: Replacement) -> Self {
                tracing::error!(target: "reload_conversion_and_drop", "convert");
                Self(value.0)
            }
        }

        in_fresh_process("reload_conversion_and_drop_can_emit_traces", || {
            let old = Arc::new(AtomicUsize::new(0));
            let new = Arc::new(AtomicUsize::new(0));
            let (layer, handle) = Layer::new(EmitsOnDrop(old.clone()));
            tracing::subscriber::with_default(Registry::default().with(layer), || {
                handle.reload(Replacement(new.clone())).unwrap();
                assert_eq!(old.load(Ordering::Relaxed), 1);
                assert_eq!(new.load(Ordering::Relaxed), 1);
            });
        });
    }

    #[cfg(all(feature = "registry", feature = "tracing-log"))]
    #[test]
    fn reload_preserves_external_logger_and_reports_partial_init() {
        use crate::util::SubscriberInitExt;
        use tracing_log::log;

        struct ExternalLogger;
        impl log::Log for ExternalLogger {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, _: &log::Record<'_>) {}
            fn flush(&self) {}
        }
        static LOGGER: ExternalLogger = ExternalLogger;

        in_fresh_process(
            "reload_preserves_external_logger_and_reports_partial_init",
            || {
                log::set_logger(&LOGGER).unwrap();
                log::set_max_level(log::LevelFilter::Trace);
                let (layer, handle) = Layer::new(LevelFilter::TRACE);
                let guard = Registry::default().with(layer).set_default();
                handle.reload(LevelFilter::ERROR).unwrap();
                assert_eq!(log::max_level(), log::LevelFilter::Trace);
                drop(guard);

                let err = Registry::default().try_init().unwrap_err();
                assert!(err.subscriber_installed());
                assert!(std::error::Error::source(&err).is_some());
                let retry = Registry::default().try_init().unwrap_err();
                assert!(!retry.subscriber_installed());
                assert_eq!(log::max_level(), log::LevelFilter::Trace);
            },
        );
    }

    #[cfg(all(feature = "registry", feature = "tracing-log"))]
    #[test]
    fn overlapping_reloads_rebuild_stale_interests_and_bridge_cap() {
        use crate::util::SubscriberInitExt;
        use std::{
            sync::{
                atomic::{AtomicBool, AtomicUsize},
                mpsc::{self, Receiver, Sender},
                Mutex,
            },
            thread,
            time::Duration,
        };
        use tracing_log::log;

        struct PauseRebuild {
            armed: Arc<AtomicBool>,
            started: Sender<()>,
            resume: Mutex<Receiver<()>>,
            records: Arc<AtomicUsize>,
        }

        impl<S: Subscriber> crate::Layer<S> for PauseRebuild {
            fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
                if metadata.target() == "overlapping_reload_callsite"
                    && self.armed.swap(false, Ordering::SeqCst)
                {
                    self.started.send(()).unwrap();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                Interest::always()
            }

            fn on_event(&self, event: &Event<'_>, _: layer::Context<'_, S>) {
                if *event.metadata().level() == tracing::Level::INFO {
                    self.records.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        in_fresh_process(
            "overlapping_reloads_rebuild_stale_interests_and_bridge_cap",
            || {
                let armed = Arc::new(AtomicBool::new(false));
                let records = Arc::new(AtomicUsize::new(0));
                let (started, start_rx) = mpsc::channel();
                let (resume_tx, resume) = mpsc::channel();
                let (layer, handle) = Layer::new(LevelFilter::INFO);
                Registry::default()
                    .with(PauseRebuild {
                        armed: armed.clone(),
                        started,
                        resume: Mutex::new(resume),
                        records: records.clone(),
                    })
                    .with(layer)
                    .try_init()
                    .unwrap();
                assert_eq!(log::max_level(), log::LevelFilter::Info);

                tracing::error!(target: "overlapping_reload_callsite", "register");
                armed.store(true, Ordering::SeqCst);
                let older_handle = handle.clone();
                let older = thread::spawn(move || older_handle.reload(LevelFilter::ERROR).unwrap());
                // The old rebuild has sampled ERROR but not yet published it.
                start_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                handle.reload(LevelFilter::TRACE).unwrap();
                assert_eq!(log::max_level(), log::LevelFilter::Trace);
                resume_tx.send(()).unwrap();
                older.join().unwrap();

                assert_eq!(LevelFilter::current(), LevelFilter::TRACE);
                assert_eq!(log::max_level(), log::LevelFilter::Trace);
                log::info!("forwarded through the owned bridge");
                assert_eq!(records.load(Ordering::Relaxed), 1);
            },
        );
    }
}
