mod execution_speed;
mod standard_handles;
mod windows_cache_preference;

pub use execution_speed::disable_execution_speed_throttling;
pub use standard_handles::stop_standard_handle_inheritance;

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
    /// affinity or CPU Set restriction, an unavailable cache domain, or an
    /// unsupported topology.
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
/// than restricting the process to the remaining subset.
pub fn prefer_largest_last_level_cache() -> std::io::Result<LastLevelCachePreference> {
    windows_cache_preference::prefer_largest_last_level_cache()
}
