//! Extension traits and other utilities to make working with subscribers more
//! ergonomic.

#[cfg(feature = "std")]
use alloc::boxed::Box;
use core::fmt;
#[cfg(feature = "std")]
use std::error::Error;
#[cfg(all(feature = "tracing-log", feature = "std"))]
use std::sync::Mutex;
use tracing_core::dispatcher::{self, Dispatch};
#[cfg(feature = "tracing-log")]
use tracing_log::{log, AsLog};

// Only manage the logger cap if we installed the bridge. Installation and
// reload publication share this lock; neither invokes subscriber callbacks.
#[cfg(all(feature = "tracing-log", feature = "std"))]
static OWNS_LOG_BRIDGE: Mutex<bool> = Mutex::new(false);

#[cfg(feature = "tracing-log")]
fn init_log_bridge(
    max_level: impl FnOnce() -> log::LevelFilter,
) -> Result<(), log::SetLoggerError> {
    #[cfg(feature = "std")]
    let mut owns_log_bridge = OWNS_LOG_BRIDGE.lock().unwrap();

    tracing_log::LogTracer::init_with_filter(max_level())?;

    #[cfg(feature = "std")]
    {
        *owns_log_bridge = true;
    }
    Ok(())
}

#[cfg(all(feature = "tracing-log", feature = "std"))]
pub(crate) fn refresh_log_level() {
    let owns_log_bridge = OWNS_LOG_BRIDGE.lock().unwrap();
    if *owns_log_bridge {
        log::set_max_level(tracing_core::LevelFilter::current().as_log());
    }
}

/// Extension trait adding utility methods for subscriber initialization.
///
/// This trait provides extension methods to make configuring and setting a
/// [default subscriber] more ergonomic. It is automatically implemented for all
/// types that can be converted into a [trace dispatcher]. Since `Dispatch`
/// implements `From<T>` for all `T: Subscriber`, all `Subscriber`
/// implementations will implement this extension trait as well. Types which
/// can be converted into `Subscriber`s, such as builders that construct a
/// `Subscriber`, may implement `Into<Dispatch>`, and will also receive an
/// implementation of this trait.
///
/// [default subscriber]: https://docs.rs/tracing/0.1.21/tracing/dispatcher/index.html#setting-the-default-subscriber
/// [trace dispatcher]: https://docs.rs/tracing/0.1.21/tracing/dispatcher/index.html
pub trait SubscriberInitExt
where
    Self: Into<Dispatch>,
{
    /// Sets `self` as the [default subscriber] in the current scope, returning a
    /// guard that will unset it when dropped.
    ///
    /// If the "tracing-log" feature flag is enabled, this will also initialize
    /// a [`log`] compatibility layer. This allows the subscriber to consume
    /// `log::Record`s as though they were `tracing` `Event`s. An existing
    /// global logger is left untouched.
    ///
    /// [default subscriber]: https://docs.rs/tracing/0.1.21/tracing/dispatcher/index.html#setting-the-default-subscriber
    /// [`log`]: https://crates.io/log
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    fn set_default(self) -> dispatcher::DefaultGuard {
        #[cfg(feature = "tracing-log")]
        let _ = init_log_bridge(|| log::LevelFilter::max());

        dispatcher::set_default(&self.into())
    }

    /// Attempts to set `self` as the [global default subscriber] in the current
    /// scope, returning an error if one is already set.
    ///
    /// If the "tracing-log" feature flag is enabled, this will also attempt to
    /// initialize a [`log`] compatibility layer. This allows the subscriber to
    /// consume `log::Record`s as though they were `tracing` `Event`s.
    ///
    /// This method returns an error if a global default subscriber has already
    /// been set, or if a `log` logger has already been set (when the
    /// "tracing-log" feature is enabled). In the latter case, this call has
    /// already installed the global tracing subscriber and cannot undo it.
    /// [`TryInitError::subscriber_installed`] distinguishes this partial success.
    ///
    /// [global default subscriber]: https://docs.rs/tracing/0.1.21/tracing/dispatcher/index.html#setting-the-default-subscriber
    /// [`log`]: https://crates.io/log
    fn try_init(self) -> Result<(), TryInitError> {
        dispatcher::set_global_default(self.into()).map_err(TryInitError::new)?;

        // Initialize the bridge after installing the subscriber so we can use
        // the tracing max level hint as the log cap.
        #[cfg(feature = "tracing-log")]
        init_log_bridge(|| tracing_core::LevelFilter::current().as_log()).map_err(|e| {
            TryInitError {
                subscriber_installed: true,
                ..TryInitError::new(e)
            }
        })?;

        Ok(())
    }

    /// Attempts to set `self` as the [global default subscriber] in the current
    /// scope, panicking if this fails.
    ///
    /// If the "tracing-log" feature flag is enabled, this will also attempt to
    /// initialize a [`log`] compatibility layer. This allows the subscriber to
    /// consume `log::Record`s as though they were `tracing` `Event`s.
    ///
    /// This method panics if a global default subscriber has already been set,
    /// or if a `log` logger has already been set (when the "tracing-log"
    /// feature is enabled). If only the logger installation fails, the global
    /// tracing subscriber remains installed.
    ///
    /// [global default subscriber]: https://docs.rs/tracing/0.1.21/tracing/dispatcher/index.html#setting-the-default-subscriber
    /// [`log`]: https://crates.io/log
    fn init(self) {
        self.try_init()
            .expect("failed to set global default subscriber")
    }
}

impl<T> SubscriberInitExt for T where T: Into<Dispatch> {}

/// Error returned by [`try_init`](SubscriberInitExt::try_init) when subscriber
/// or log bridge installation fails.
pub struct TryInitError {
    #[cfg(feature = "tracing-log")]
    subscriber_installed: bool,

    #[cfg(feature = "std")]
    inner: Box<dyn Error + Send + Sync + 'static>,

    #[cfg(not(feature = "std"))]
    _p: (),
}

// ==== impl TryInitError ====

impl TryInitError {
    #[cfg(feature = "std")]
    fn new(e: impl Into<Box<dyn Error + Send + Sync + 'static>>) -> Self {
        Self {
            inner: e.into(),
            #[cfg(feature = "tracing-log")]
            subscriber_installed: false,
        }
    }

    #[cfg(not(feature = "std"))]
    fn new<T>(_: T) -> Self {
        Self {
            _p: (),
            #[cfg(feature = "tracing-log")]
            subscriber_installed: false,
        }
    }

    /// Returns whether the failed initialization installed the global tracing
    /// subscriber before failing to install the log bridge.
    pub fn subscriber_installed(&self) -> bool {
        #[cfg(feature = "tracing-log")]
        {
            self.subscriber_installed
        }
        #[cfg(not(feature = "tracing-log"))]
        {
            false
        }
    }
}

impl fmt::Debug for TryInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.subscriber_installed() {
            return f
                .debug_struct("TryInitError")
                .field("subscriber_installed", &true)
                .field("error", &format_args!("{}", self))
                .finish();
        }
        #[cfg(feature = "std")]
        {
            fmt::Debug::fmt(&self.inner, f)
        }

        #[cfg(not(feature = "std"))]
        {
            f.write_str("TryInitError(())")
        }
    }
}

impl fmt::Display for TryInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.subscriber_installed() {
            f.write_str("global default subscriber installed, but log bridge installation failed")?;
            #[cfg(feature = "std")]
            write!(f, ": {}", self.inner)?;
            return Ok(());
        }
        #[cfg(feature = "std")]
        {
            fmt::Display::fmt(&self.inner, f)
        }

        #[cfg(not(feature = "std"))]
        {
            f.write_str("failed to set global default subscriber")
        }
    }
}

#[cfg(feature = "std")]
impl Error for TryInitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.inner.as_ref())
    }
}
