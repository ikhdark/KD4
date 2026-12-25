//! Reads the host process resource counters.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResourceSample {
    pub(super) at_ns: u128,
    pub(super) lifetime: u64,
    pub(super) cpu_100ns: u64,
    pub(super) private_bytes: u64,
    pub(super) read_bytes: u64,
    pub(super) write_bytes: u64,
    pub(super) processors: u32,
}

#[cfg(not(windows))]
pub(super) fn sample_resources() -> Option<ResourceSample> {
    None
}

#[cfg(windows)]
pub(super) fn sample_resources() -> Option<ResourceSample> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetActiveProcessorCount, GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS,
    };
    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }
    // All output buffers are correctly sized, initialized, and used only after
    // successful API returns. The current-process pseudo-handle is not closed.
    unsafe {
        let process = GetCurrentProcess();
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let mut io: IO_COUNTERS = std::mem::zeroed();
        let mut memory: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        memory.cb = std::mem::size_of_val(&memory) as u32;
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) == 0
            || GetProcessIoCounters(process, &mut io) == 0
            || GetProcessMemoryInfo(
                process,
                (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                memory.cb,
            ) == 0
        {
            return None;
        }
        Some(ResourceSample {
            at_ns: codex_protocol::timing::process_monotonic_ns(),
            lifetime: ticks(created),
            cpu_100ns: ticks(kernel).checked_add(ticks(user))?,
            private_bytes: memory.PrivateUsage as u64,
            read_bytes: io.ReadTransferCount,
            write_bytes: io.WriteTransferCount,
            processors: GetActiveProcessorCount(u16::MAX),
        })
    }
}
