//! Elapsed accounting for legacy managed Cargo timing receipts.
//!
//! The in-process runner records monotonic boundaries. Keep the invocation
//! and attempt clocks distinct; capture windows overlap neither each other
//! nor the gap between attempts.
//!
//! This ABI is not dispatched yet. The legacy runner needs the shared,
//! source-bound in-process loader before using these measurements.

const MAX_CAPTURE_WINDOWS: usize = 5;
const NS_PER_MS: f64 = 1_000_000.0;

fn elapsed_ms(invocation: u64, attempt: u64, settled: u64, windows: &[u64]) -> Option<[f64; 3]> {
    let total_ns = settled.checked_sub(invocation)?;
    let attempt_ns = settled.checked_sub(attempt)?;
    if attempt < invocation {
        return None;
    }

    let mut end_of_previous = attempt;
    let mut capture_ns = 0;
    for window in windows.chunks_exact(2) {
        let (start, end) = (window[0], window[1]);
        if start < end_of_previous || end > settled {
            return None;
        }
        capture_ns += end.checked_sub(start)?;
        end_of_previous = end;
    }
    Some([total_ns, attempt_ns, capture_ns].map(|ns| ns as f64 / NS_PER_MS))
}

/// Write invocation, attempt, and capture elapsed milliseconds, or return
/// zero for invalid input. Starts and ends are inclusive monotonic marks from
/// a single clock, not wall-clock timestamps or independently summed phases.
///
/// # Safety
/// When nonempty, `windows` points to `window_count * 2` initialized u64s.
/// `output` points to three writable f64s, disjoint from `windows`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn kdr_managed_timing_v1(
    invocation: u64,
    attempt: u64,
    settled: u64,
    windows: *const u64,
    window_count: usize,
    output: *mut f64,
) -> u32 {
    if window_count > MAX_CAPTURE_WINDOWS || output.is_null() {
        return 0;
    }
    let windows = if window_count == 0 {
        &[]
    } else if windows.is_null() {
        return 0;
    } else {
        unsafe { std::slice::from_raw_parts(windows, window_count * 2) }
    };
    let Some(result) = elapsed_ms(invocation, attempt, settled, windows) else {
        return 0;
    };
    unsafe { output.copy_from_nonoverlapping(result.as_ptr(), result.len()) };
    1
}
