//! The memory that Windows can still hand out. Every process on the machine shares it.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemMemory {
    /// RAM that is free, or can be freed without writing to the page file.
    pub available_physical_bytes: u64,
    /// What can still be allocated before allocations fail in any process.
    pub available_commit_bytes: u64,
}

impl SystemMemory {
    /// `None` if Windows does not answer. That is no sign of a shortage.
    pub fn read() -> Option<Self> {
        use windows_sys::Win32::System::ProcessStatus::K32GetPerformanceInfo;
        use windows_sys::Win32::System::ProcessStatus::PERFORMANCE_INFORMATION;

        // SAFETY: The structure holds integers only, which admit zero.
        let mut info: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
        info.cb = size;
        // SAFETY: The buffer is writable and has the size that is passed with it.
        let read = unsafe { K32GetPerformanceInfo(&mut info, size) };
        let bytes = |pages: usize| pages as u64 * info.PageSize as u64;
        (read != 0).then(|| Self {
            available_physical_bytes: bytes(info.PhysicalAvailable),
            available_commit_bytes: bytes(info.CommitLimit.saturating_sub(info.CommitTotal)),
        })
    }
}
