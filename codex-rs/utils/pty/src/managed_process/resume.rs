//! Owns resuming a process that was created suspended.

use std::io;
use std::sync::OnceLock;

type NtResumeProcess =
    unsafe extern "system" fn(windows_sys::Win32::Foundation::HANDLE) -> windows_sys::Win32::Foundation::NTSTATUS;

pub(super) fn nt_resume_process() -> Option<NtResumeProcess> {
    static RESUME: OnceLock<Option<NtResumeProcess>> = OnceLock::new();
    *RESUME.get_or_init(|| {
        let address = crate::win::system_export("ntdll.dll", c"NtResumeProcess")?;
        // SAFETY: NtResumeProcess takes a process HANDLE and returns NTSTATUS using
        // the Windows system ABI. ntdll remains loaded for the cached pointer's lifetime.
        Some(unsafe { std::mem::transmute::<crate::win::NativeExport, NtResumeProcess>(address) })
    })
}

pub(super) fn resume_process(
    process: std::os::windows::io::BorrowedHandle<'_>,
    pid: u32,
    native_resume: Option<NtResumeProcess>,
    before_resume: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    if let Some(native_resume) = native_resume {
        before_resume()?;
        // SAFETY: The borrowed process handle remains live for this call. Windows
        // checks its access rights; NTSTATUS is successful when nonnegative.
        if unsafe { native_resume(process.as_raw_handle()) } >= 0 {
            return Ok(());
        }
    }
    // NtResumeProcess is undocumented: preserve the supported thread APIs as a
    // compatibility path rather than making successful process creation depend on it.
    resume_process_threads(pid, before_resume)
}

fn resume_process_threads(pid: u32, before_resume: impl Fn() -> io::Result<()>) -> io::Result<()> {
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPTHREAD;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::THREADENTRY32;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Thread32First;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Thread32Next;
    use windows_sys::Win32::System::Threading::OpenThread;
    use windows_sys::Win32::System::Threading::ResumeThread;
    use windows_sys::Win32::System::Threading::THREAD_SUSPEND_RESUME;

    // SAFETY: The snapshot flags and PID are scalar values; failure is checked before the
    // returned handle is used.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw_snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateToolhelp32Snapshot succeeded and transfers one handle, which this
    // OwnedHandle closes exactly once.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw_snapshot) };
    // SAFETY: THREADENTRY32 contains only integer fields; zero is a valid value for every field
    // before dwSize is set.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: snapshot owns a live snapshot handle; entry is writable and its dwSize describes
    // the complete THREADENTRY32.
    let mut has_entry = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
    let mut resumed = 0usize;

    while has_entry {
        if entry.th32OwnerProcessID == pid {
            let raw_thread =
                // SAFETY: The requested access and thread ID are scalar arguments; the returned
                // handle is checked for failure.
                unsafe { OpenThread(THREAD_SUSPEND_RESUME, FALSE, entry.th32ThreadID) };
            if raw_thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: OpenThread returned a non-null owned handle that has no other owning
            // wrapper.
            let thread = unsafe { OwnedHandle::from_raw_handle(raw_thread) };
            before_resume()?;
            // SAFETY: thread owns the live handle opened with THREAD_SUSPEND_RESUME access for
            // this call.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed += 1;
        }
        // SAFETY: snapshot and the writable, size-initialized entry remain alive throughout
        // enumeration.
        has_entry = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
    }

    if resumed == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no thread found for suspended process {pid}"),
        ));
    }
    Ok(())
}
