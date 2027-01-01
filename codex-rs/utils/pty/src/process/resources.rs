/// Final direct-child counters. A missing counter is not a zero measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProcessResources {
    pub cpu_time_ms: Option<u64>,
    pub peak_working_set_bytes: Option<u64>,
    #[serde(skip)]
    tree: Option<TreeUsage>,
}

/// Totals for every process the launch has contained, including exited ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TreeUsage {
    pub(crate) written_bytes: u64,
    pub(crate) processes: u32,
}

/// Whether a launch wrote exactly its captured output and ran no other program.
/// Windows counts pipe and file writes together, and adds one console host to a
/// launch without a window. Deletions and network traffic are not counted. An
/// unmeasured launch is never reported as harmless.
pub fn only_printed(
    captured: Option<[crate::pipe::StreamDigest; 2]>,
    used: Option<ProcessResources>,
) -> bool {
    captured.zip(used.and_then(|used| used.tree)).is_some_and(|([stdout, stderr], tree)| {
        tree.written_bytes == stdout.bytes + stderr.bytes && tree.processes <= 2
    })
}

impl ProcessResources {
    /// How many processes the launch had started when its first one ended, by Windows' own count.
    pub fn started_processes(&self) -> Option<u32> {
        self.tree.map(|tree| tree.processes)
    }

    pub(crate) fn observe(
        process: &std::os::windows::io::OwnedHandle,
        tree: Option<TreeUsage>,
    ) -> Self {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
        use windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS;
        use windows_sys::Win32::System::Threading::GetProcessTimes;

        let handle = process.as_raw_handle();
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut start, mut end, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: The pipe waiter retains the process handle and owns all output buffers.
        let times = unsafe { GetProcessTimes(handle, &mut start, &mut end, &mut kernel, &mut user) };
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let cpu_time_ms = (times != 0).then(|| (ticks(kernel) + ticks(user)) / 10_000);

        // SAFETY: The integer counters admit zero; cb matches the writable structure.
        let mut memory: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        memory.cb = size;
        // SAFETY: Same owned handle and correctly sized buffer as above.
        let read = unsafe { K32GetProcessMemoryInfo(handle, &mut memory, size) };
        Self {
            cpu_time_ms,
            peak_working_set_bytes: (read != 0).then_some(memory.PeakWorkingSetSize as u64),
            tree,
        }
    }
}
