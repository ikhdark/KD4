//! Owns reading process facts from Windows.

use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;
use windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
use windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS;
use windows_sys::Win32::System::Threading::GetProcessTimes;
use windows_sys::Win32::System::Threading::OpenProcess;
use windows_sys::Win32::System::Threading::PROCESS_NAME_WIN32;
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::Details;
use super::Entry;
use super::check_cancelled;

// ProcessCommandLineInformation (Windows 8.1+) needs only a limited-
// information handle, unlike reading another process's PEB. Declared
// here so the build does not need a new windows-sys feature.
const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;
#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: i32,
        information: *mut core::ffi::c_void,
        length: u32,
        return_length: *mut u32,
    ) -> i32;
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by a successful Win32 call
        // and is closed exactly once here.
        unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn snapshot(cancellation: &CancellationToken) -> Result<Vec<Entry>, String> {
    check_cancelled(cancellation)?;
    // SAFETY: plain Win32 call; the result is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Err(format!("process snapshot failed: {}", std::io::Error::last_os_error()));
    }
    let snapshot = Handle(snapshot);
    // SAFETY: PROCESSENTRY32W is plain data; dwSize is set as required.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut entries = Vec::new();
    // SAFETY: the snapshot handle is open and `entry` is initialized.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        check_cancelled(cancellation)?;
        let length = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(entry.szExeFile.len());
        entries.push(Entry {
            pid: entry.th32ProcessID,
            parent_pid: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..length]),
            threads: entry.cntThreads,
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    // FALSE is not necessarily EOF. Do not return a partial inventory as
    // complete if the native enumerator failed after yielding entries.
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES as i32) {
        return Err(format!("process snapshot enumeration failed: {error}"));
    }
    if entries.is_empty() {
        return Err(format!("process snapshot was empty: {}", std::io::Error::last_os_error()));
    }
    Ok(entries)
}

pub(super) struct Process {
    handle: Handle,
}

impl Process {
    pub(super) fn open(pid: u32) -> Option<Self> {
        // SAFETY: plain Win32 call; a null handle means no access.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            None
        } else {
            Some(Self { handle: Handle(handle) })
        }
    }

    pub(super) fn is_running(&self) -> bool {
        // SAFETY: the handle is valid and includes SYNCHRONIZE; zero does not block.
        (unsafe { WaitForSingleObject(self.handle.0, 0) }) == WAIT_TIMEOUT
    }

    pub(super) fn command_line(&self, cancellation: &CancellationToken) -> Option<String> {
        query_command_line(self.handle.0, cancellation)
    }

    pub(super) fn details(
        &self,
        cancellation: &CancellationToken,
        path: &mut Vec<u16>,
    ) -> Result<Details, String> {
        check_cancelled(cancellation)?;
        let handle = &self.handle;
        let mut details = Details::default();
        path.resize(32_768, 0);
        let mut size = path.len() as u32;
        // SAFETY: the buffer holds `size` UTF-16 units.
        if unsafe { QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut size) } != 0 {
            details.path = Some(String::from_utf16_lossy(&path[..size as usize]));
        }
        check_cancelled(cancellation)?;
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: four valid FILETIME out-pointers.
        if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } != 0 {
            let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
            // FILETIME counts 100 ns intervals from 1601-01-01.
            let unix_ms = (ticks(created) as i64 - 116_444_736_000_000_000) / 10_000;
            details.started_at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(unix_ms)
                .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            details.cpu_seconds = Some((ticks(kernel) + ticks(user)) as f64 / 10_000_000.0);
        }
        check_cancelled(cancellation)?;
        // SAFETY: PROCESS_MEMORY_COUNTERS is plain data with its size passed.
        let mut memory: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let memory_size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if unsafe { K32GetProcessMemoryInfo(handle.0, &mut memory, memory_size) } != 0 {
            details.working_set_bytes = Some(memory.WorkingSetSize as u64);
        }
        Ok(details)
    }
}

fn query_command_line(handle: HANDLE, cancellation: &CancellationToken) -> Option<String> {
    if cancellation.is_cancelled() {
        return None;
    }
    let mut length = 0u32;
    // SAFETY: a zero-length query only reports the required size.
    unsafe {
        NtQueryInformationProcess(handle, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut length)
    };
    let needed = (length as usize).max(std::mem::size_of::<UNICODE_STRING>());
    if cancellation.is_cancelled() || needed > 1 << 20 {
        return None;
    }
    // u64 storage keeps the UNICODE_STRING header aligned.
    let mut buffer = vec![0u64; needed.div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes; on success it starts with a
    // UNICODE_STRING whose Buffer points into this allocation.
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_COMMAND_LINE_INFORMATION,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut length,
        )
    };
    if status < 0 {
        return None;
    }
    // SAFETY: success guarantees the header; Length is in bytes.
    let text = unsafe {
        let header = &*buffer.as_ptr().cast::<UNICODE_STRING>();
        if header.Buffer.is_null() || header.Length == 0 {
            return Some(String::new());
        }
        let start = header.Buffer as usize;
        let base = buffer.as_ptr() as usize;
        let end = start.checked_add(usize::from(header.Length))?;
        if start < base || end > base + buffer.len() * 8 {
            return None;
        }
        std::slice::from_raw_parts(header.Buffer, usize::from(header.Length) / 2)
    };
    Some(String::from_utf16_lossy(text))
}
