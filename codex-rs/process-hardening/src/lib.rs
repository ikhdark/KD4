mod execution_speed;

pub use execution_speed::disable_execution_speed_throttling;

/// Applies startup process hardening before runtime threads are created.
///
/// # Safety
/// Call during single-threaded startup.
pub unsafe fn pre_main_hardening() {
    harden_process();
}

/// Applies native process policy without mutating the environment.
pub fn harden_process() {
    #[cfg(windows)]
    pre_main_hardening_windows();
}

/// Result of [`prefer_largest_last_level_cache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastLevelCachePreference {
    /// This process's default CPU Sets now name the logical processors that
    /// share the uniquely largest last-level cache.
    Applied {
        logical_processors: u32,
        cache_bytes: u64,
    },
    /// Nothing changed: a single or uniform last-level cache, an existing
    /// affinity or CPU Set restriction, an unavailable cache domain, an
    /// unsupported topology, or a non-Windows platform.
    NotApplicable,
}

/// On processors whose last-level caches differ in size (for example a Ryzen
/// X3D part with one stacked-cache CCD), prefers the logical processors that
/// share the largest one for this process's own threads. The harness runtime
/// hands work between many threads; keeping them on one cache domain avoids
/// cross-die cache-line transfers and gives them the larger cache.
///
/// Only the process-default CPU Sets change. They are not inherited, so child
/// processes (commands, builds, tools) keep the whole machine. An explicit
/// process affinity mask or existing CPU Set assignment is left untouched, as
/// is every system whose last-level caches are uniform. If any processor in
/// the chosen cache domain is unavailable, leave scheduling to Windows rather
/// than restricting the process to the remaining subset. Other platforms are
/// unchanged.
pub fn prefer_largest_last_level_cache() -> std::io::Result<LastLevelCachePreference> {
    #[cfg(windows)]
    {
        windows_cache_preference::prefer_largest_last_level_cache()
    }
    #[cfg(not(windows))]
    {
        Ok(LastLevelCachePreference::NotApplicable)
    }
}

#[cfg(windows)]
mod windows_cache_preference;

#[cfg(windows)]
pub(crate) fn pre_main_hardening_windows() {
    // TODO(mbolin): Perform the appropriate configuration for Windows.
}
