//! KD4 Cargo v1. A bounded, volatile observation surface, not an input to
//! Cargo decisions. No flags, environment mutation, file output or log parsing.
use std::ffi::c_void;
use std::hash::BuildHasher;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const LIMIT: usize = 16384;
type Words = [AtomicU64; 2 + 7 * LIMIT];

#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    image: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn MapViewOfFile(mapping: isize, access: u32, high: u32, low: u32, bytes: usize) -> *mut c_void;
    fn CloseHandle(handle: isize) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
    fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry) -> i32;
}

// cargo-real runs directly below the Windows dispatcher. Do not walk other
// ancestors or export any process list information.
fn dispatcher() -> Option<u32> {
    let exe = std::env::current_exe().ok()?;
    if !exe.file_name()?.eq_ignore_ascii_case("cargo-real.exe") {
        return None;
    }
    // SAFETY: PROCESSENTRY32W initialized with its exact ABI size, one owned
    // snapshot, released on both enumeration failure and success.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(2, 0);
        if snapshot == -1 {
            return None;
        }
        let mut entry: ProcessEntry = std::mem::zeroed();
        entry.size = size_of::<ProcessEntry>() as u32;
        let mut found = Process32FirstW(snapshot, &mut entry);
        while found != 0 && entry.pid != std::process::id() {
            found = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        (found != 0).then_some(entry.parent)
    }
}

fn channel(pid: u32) -> Option<&'static Words> {
    let name: Vec<_> = format!("Local\\KD4-Cargo-v1-{pid}\0").encode_utf16().collect();
    // SAFETY: an aligned fixed-size view is retained for process lifetime.
    // All shared accesses are atomic, and no external value is used as a
    // pointer or unchecked offset. One process claims each execution.
    unsafe {
        let handle = OpenFileMappingW(2, 0, name.as_ptr());
        if handle == 0 {
            return None;
        }
        let view = MapViewOfFile(handle, 2, 0, 0, size_of::<Words>());
        CloseHandle(handle);
        let words = (view as *const Words).as_ref()?;
        words[0].compare_exchange(0, std::process::id() as u64, Ordering::AcqRel, Ordering::Relaxed).ok()?;
        Some(words)
    }
}

static TRACE: LazyLock<Option<(Instant, &'static Words)>> = LazyLock::new(|| {
    let start = Instant::now();
    let words = channel(std::process::id()).or_else(|| dispatcher().and_then(channel))?;
    Some((start, words))
});

pub(crate) fn kd4_connected() -> bool {
    TRACE.is_some()
}

/// Invocation-scoped, opaque interned unit identity. Not a fingerprint or
/// a cross-run equivalence claim. Do not serialize the native pointer.
pub fn kd4_unit(unit: &crate::compiler::Unit) -> u64 {
    static IDS: LazyLock<std::hash::RandomState> = LazyLock::new(std::hash::RandomState::new);
    IDS.hash_one(unit)
}

/// Slot publication is the final release store. Interrupted reservations remain
/// visible in the attempted population even if the process is forcibly stopped.
pub fn kd4_event(kind: u32, unit: u64, a: u64, b: u64, c: u64) {
    let Some((start, words)) = *TRACE else { return };
    let Ok(index) = words[1].try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)) else {
        return;
    };
    if index >= LIMIT as u64 {
        return;
    }
    let offset = 2 + index as usize * 7;
    let row = &words[offset..offset + 7];
    let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
    for (dst, value) in row[1..].iter().zip([us, kind as u64, unit, a, b, c]) {
        dst.store(value, Ordering::Relaxed);
    }
    row[0].store(index + 1, Ordering::Release);
}
