//! System-wide monotonic clock shared by a code-mode runtime and its host.
//!
//! A nested tool call carries an absolute deadline. When the runtime and the
//! host are separate processes on the same machine, the deadline must survive
//! the crossing without either side re-basing it: a wall-clock adjustment must
//! not move it, and the receiver must not gain observation time relative to the
//! sender's wrapper. Both peers therefore read the same OS monotonic source and
//! exchange a reading on that timeline, not a duration.
//!
//! The reading is only meaningful between processes on one machine and only
//! within one boot. Callers must treat `None` as "no shared timeline available"
//! and fall back to a policy that does not claim to preserve the budget.

/// A reading of the machine's monotonic timeline, in nanoseconds.
///
/// The zero point is platform defined (typically boot). Only differences
/// between readings are meaningful, and only within one boot on one machine.
pub type SharedMonotonicNanos = u64;

/// Reads the machine's monotonic timeline, or `None` when this platform exposes
/// no source both peers can read.
pub fn shared_monotonic_now() -> Option<SharedMonotonicNanos> {
    platform::now_nanos()
}

#[cfg(windows)]
mod platform {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
    use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;

    /// `QueryPerformanceCounter` is system wide: every process on the machine
    /// reads one counter, and it is unaffected by wall-clock changes.
    pub(super) fn now_nanos() -> Option<u64> {
        let frequency = performance_frequency()?;
        let mut counter = 0i64;
        // SAFETY: writes one i64 through a valid exclusive pointer.
        if unsafe { QueryPerformanceCounter(&mut counter) } == 0 {
            return None;
        }
        let counter = u128::try_from(counter).ok()?;
        u64::try_from(counter.checked_mul(1_000_000_000)? / frequency).ok()
    }

    fn performance_frequency() -> Option<u128> {
        static FREQUENCY: OnceLock<u128> = OnceLock::new();
        if let Some(&frequency) = FREQUENCY.get() {
            return Some(frequency);
        }
        let mut frequency = 0i64;
        // SAFETY: writes one i64 through a valid exclusive pointer.
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
            return None;
        }
        let frequency = u128::try_from(frequency).ok()?;
        // The frequency is fixed at boot. A concurrent first sample may
        // have cached it already; a failed query must not poison the cache.
        Some(*FREQUENCY.get_or_init(|| frequency))
    }
}

#[cfg(unix)]
mod platform {
    /// `CLOCK_MONOTONIC` is a machine-wide timeline unaffected by settimeofday.
    pub(super) fn now_nanos() -> Option<u64> {
        let mut timespec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: writes one timespec through a valid exclusive pointer.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut timespec) } != 0 {
            return None;
        }
        let seconds = u64::try_from(timespec.tv_sec).ok()?;
        let nanos = u64::try_from(timespec.tv_nsec).ok()?;
        seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    pub(super) fn now_nanos() -> Option<u64> {
        None
    }
}
