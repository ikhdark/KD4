//! Ephemeral one-writer Windows mapping. Only the native suspended root can be
//! bound here. Never used as validation evidence or sent in a tool response.
use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

const LIMIT: usize = 16384;
type Words = [AtomicU64; 2 + 7 * LIMIT];

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(file: isize, attrs: *const c_void, protect: u32, high: u32, low: u32, name: *const u16) -> isize;
    fn MapViewOfFile(mapping: isize, access: u32, high: u32, low: u32, bytes: usize) -> *mut c_void;
    fn UnmapViewOfFile(base: *const c_void) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetLastError() -> u32;
}

#[derive(Debug)]
pub(super) struct Channel(usize, isize);

impl Channel {
    pub(super) fn create(pid: u32) -> Option<Self> {
        let name: Vec<_> = format!("Local\\KD4-Cargo-v1-{pid}\0").encode_utf16().collect();
        let bytes = size_of::<Words>();
        // SAFETY: zero-initialized pagefile section, non-inherited, with default
        // token ACL. Reject all name collisions (including retained old PIDs).
        unsafe {
            let mapping = CreateFileMappingW(-1, std::ptr::null(), 4, 0, bytes as u32, name.as_ptr());
            if mapping == 0 {
                return None;
            }
            if GetLastError() == 183 {
                CloseHandle(mapping);
                return None;
            }
            let base = MapViewOfFile(mapping, 2, 0, 0, bytes);
            if base.is_null() {
                CloseHandle(mapping);
                return None;
            }
            Some(Self(base as usize, mapping))
        }
    }

    pub(super) fn read(self) -> (u64, u64, Vec<[u64; 7]>) {
        // SAFETY: view remains mapped until Drop, aligned for AtomicU64. Never
        // trust child-supplied counts, addresses, or partially published slots.
        let words = unsafe { &*(self.0 as *const Words) };
        let writer = words[0].load(Ordering::Acquire);
        let count = words[1].load(Ordering::Acquire);
        let rows = words[2..].chunks_exact(7).take(count.min(LIMIT as u64) as usize)
            .enumerate().filter_map(|(index, row)| {
                let seq = row[0].load(Ordering::Acquire);
                (seq == index as u64 + 1).then(|| std::array::from_fn(|i| row[i].load(Ordering::Relaxed)))
            }).collect();
        (writer, count, rows)
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // SAFETY: this owner holds exactly one successful MapViewOfFile.
        unsafe {
            UnmapViewOfFile(self.0 as *const c_void);
            CloseHandle(self.1);
        }
    }
}
