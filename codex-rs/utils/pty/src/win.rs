// This file is copied from https://github.com/wezterm/wezterm (MIT license).
// Copyright (c) 2018-Present Wez Furlong
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

// Local modifications:
// - Place spawned processes in a Job Object so kill operations terminate the
//   full process tree, while normal root exit preserves background descendants.
// - Hold concrete types instead of portable-pty's traits.

use anyhow::Context as _;
use std::io::Error as IoError;
use std::io::Result as IoResult;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::OwnedHandle;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use windows_sys::Win32::Foundation::WAIT_FAILED;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
use windows_sys::Win32::System::Threading::CloseThreadpoolWait;
use windows_sys::Win32::System::Threading::CreateThreadpoolWait;
use windows_sys::Win32::System::Threading::DisassociateCurrentThreadFromCallback;
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::PTP_CALLBACK_INSTANCE;
use windows_sys::Win32::System::Threading::PTP_WAIT;
use windows_sys::Win32::System::Threading::SetThreadpoolWait;
use windows_sys::Win32::System::Threading::TerminateProcess;
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::Win32::System::Threading::WaitForThreadpoolWaitCallbacks;

/// Follows the name of the launcher that refuses a batch file.
pub(crate) const BATCH_ARGV_REFUSED: &str = "cannot execute batch argv directly; invoke cmd.exe /d /c with an explicit shell script";
const PROCESS_HANDLE_POISONED: &str = "process handle lock poisoned";

pub(crate) mod conpty;
mod job;
mod job_programs;
mod process_details;
mod procthreadattr;
mod pseudo_console;

pub use job::JobCustodyDiagnostic;
pub use job::JobCustodyPhase;
pub use job::JobObject;
pub use job::set_job_custody_sink;
pub use job_programs::JobPrograms;
pub use job_programs::StartedProgram;
pub use process_details::ProcessDetails;
pub(crate) use pseudo_console::PreparedConPtyCommand;

pub(crate) fn is_batch_extension(extension: &std::ffi::OsStr) -> bool {
    extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
}

/// An export whose real signature only its user knows.
pub(crate) type NativeExport = unsafe extern "system" fn() -> isize;

// Kernel32 and ntdll are process-lifetime modules. Resolve exports from the
// loaded system modules without performing a DLL search or loading a library.
pub(crate) fn system_export(module: &str, name: &'static std::ffi::CStr) -> Option<NativeExport> {
    let wide: Vec<u16> = module.encode_utf16().chain(Some(0)).collect();
    // SAFETY: wide is NUL-terminated and name is a C string.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    unsafe { GetProcAddress(module, name.as_ptr().cast()) }
}

type WaitContext = Option<tokio::sync::oneshot::Sender<u32>>;

/// Uses the shared thread pool of Windows, unlike a dedicated waiter thread.
#[derive(Debug)]
struct RegisteredProcessWait {
    wait: PTP_WAIT,
    context: NonNull<WaitContext>,
    receiver: tokio::sync::oneshot::Receiver<u32>,
    _process: Arc<Mutex<OwnedHandle>>,
}

// SAFETY: The Windows wait may be cancelled/closed from any thread. The context
// is used only by the one-shot callback, then freed after callback quiescence.
unsafe impl Send for RegisteredProcessWait {}
// SAFETY: Access to the Rust receiver requires exclusive access to the wait owner.
unsafe impl Sync for RegisteredProcessWait {}

impl RegisteredProcessWait {
    fn new(process: Arc<Mutex<OwnedHandle>>) -> IoResult<Self> {
        let handle = process
            .lock()
            .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))?
            .as_raw_handle();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let context = NonNull::from(Box::leak(Box::new(Some(sender))));
        // SAFETY: The callback and stable context match the Win32 signature.
        // A null environment uses the default pool.
        let wait = unsafe {
            CreateThreadpoolWait(
                Some(process_wait_callback),
                context.as_ptr().cast(),
                std::ptr::null(),
            )
        };
        if wait == 0 {
            let error = IoError::last_os_error();
            // SAFETY: Registration failed without arming a callback.
            drop(unsafe { Box::from_raw(context.as_ptr()) });
            return Err(error);
        }
        // SAFETY: The process handle cannot be replaced, and the resulting
        // wait keeps it live until cancellation or callback completion.
        // A null timeout waits indefinitely without occupying a dedicated thread.
        unsafe { SetThreadpoolWait(wait, handle, std::ptr::null()) };
        Ok(Self {
            wait,
            context,
            receiver,
            _process: process,
        })
    }
}

impl Drop for RegisteredProcessWait {
    fn drop(&mut self) {
        // SAFETY: The null handle disarms the registration. Cancel queued
        // callbacks and wait for any active callback to stop using its context
        // before closing the registration and freeing the context/process.
        unsafe {
            SetThreadpoolWait(self.wait, std::ptr::null_mut(), std::ptr::null());
            WaitForThreadpoolWaitCallbacks(self.wait, 1);
            CloseThreadpoolWait(self.wait);
            drop(Box::from_raw(self.context.as_ptr()));
        }
    }
}

unsafe extern "system" fn process_wait_callback(
    instance: PTP_CALLBACK_INSTANCE,
    context: *mut std::ffi::c_void,
    _wait: PTP_WAIT,
    result: u32,
) {
    // SAFETY: The wait is armed once and remains owned until this callback
    // stops accessing its context. After taking the sender, no borrowed data
    // is needed. Disassociate before waking: a waker may drop the wait inline.
    let sender = unsafe { (*context.cast::<WaitContext>()).take() };
    unsafe { DisassociateCurrentThreadFromCallback(instance) };
    if let Some(sender) = sender {
        // A user-provided waker must not unwind across the callback ABI.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sender.send(result)));
    }
}

#[derive(Debug)]
pub(crate) struct WinChild {
    proc: Arc<Mutex<OwnedHandle>>,
    job: Arc<JobObject>,
    waiter: Option<RegisteredProcessWait>,
}

impl WinChild {
    pub(crate) fn new(proc: OwnedHandle, job: Arc<JobObject>) -> Self {
        Self {
            proc: Arc::new(Mutex::new(proc)),
            job,
            waiter: None,
        }
    }

    pub(crate) fn try_wait(&mut self) -> IoResult<Option<u32>> {
        let mut status = 0;
        let proc = self
            .proc
            .lock()
            .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))?;
        // A terminating process can publish its exit code before its handle is
        // signaled. Only the native wait proves that the process has exited.
        // SAFETY: the mutex guard keeps the process handle live throughout this zero-duration wait.
        match unsafe { WaitForSingleObject(proc.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_FAILED => return Err(IoError::last_os_error()),
            WAIT_OBJECT_0 => {}
            result => {
                return Err(IoError::other(crate::process_group::unexpected_wait_result(result)));
            }
        }
        // SAFETY: proc owns a live process handle and status is writable u32 storage for the
        // exit-code output.
        let res = unsafe { GetExitCodeProcess(proc.as_raw_handle(), &mut status) };
        if res == 0 {
            return Err(IoError::last_os_error());
        }
        drop(proc);
        self.preserve_descendants();
        Ok(Some(status))
    }

    pub(crate) fn killer(&self) -> WinChildKiller {
        WinChildKiller {
            job: Arc::clone(&self.job),
            proc: Arc::clone(&self.proc),
        }
    }

    /// Ends the root alone. The job may still hold descendants.
    pub(crate) fn terminate_root(&self) -> IoResult<()> {
        terminate_locked_process(&self.proc)
    }

    fn preserve_descendants(&self) {
        if let Err(err) = self.job.preserve_descendants_or_reconcile() {
            log::warn!("ConPTY descendant preservation uncertain after root exit; job retained: {err}");
        }
    }
}

#[derive(Debug)]
pub(crate) struct WinChildKiller {
    job: Arc<JobObject>,
    proc: Arc<Mutex<OwnedHandle>>,
}

impl WinChildKiller {
    pub(crate) fn job(&self) -> &Arc<JobObject> {
        &self.job
    }

    pub(crate) fn kill(&self) -> IoResult<()> {
        self.job.terminate().map_err(|job_err| {
            log::warn!(
                "ConPTY failed to terminate process tree; terminating root process: {job_err}"
            );
            root_fallback_error("ConPTY", job_err, terminate_locked_process(&self.proc))
        })
    }
}

pub(crate) fn terminate_process(process: &impl AsRawHandle) -> IoResult<()> {
    // SAFETY: both callers retain the owned handle (or its mutex guard)
    // until TerminateProcess returns.
    let terminated = unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    if terminated == 0 {
        Err(IoError::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn root_fallback_error(
    transport: &str,
    job_error: IoError,
    result: IoResult<()>,
) -> IoError {
    // Killing only the root cannot establish that its descendants stopped.
    let fallback = match result {
        Ok(()) => "succeeded".to_owned(),
        Err(error) => format!("also failed: {error}"),
    };
    IoError::other(format!(
        "failed to terminate {transport} job ({job_error}); root process fallback {fallback}"
    ))
}

fn terminate_locked_process(process: &Mutex<OwnedHandle>) -> IoResult<()> {
    process
        .lock()
        .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))
        .and_then(|handle| terminate_process(&*handle))
}

impl std::future::Future for WinChild {
    type Output = anyhow::Result<u32>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        match self.try_wait() {
            Ok(Some(status)) => {
                self.waiter.take();
                Poll::Ready(Ok(status))
            }
            Err(err) => {
                self.waiter.take();
                Poll::Ready(Err(err).context("Failed to retrieve process exit status"))
            }
            Ok(None) => {
                // The same receiver replaces the registered waker on each poll.
                let waiter = match &mut self.waiter {
                    Some(waiter) => waiter,
                    None => {
                        let waiter = RegisteredProcessWait::new(Arc::clone(&self.proc))?;
                        self.waiter.insert(waiter)
                    }
                };
                match std::future::Future::poll(Pin::new(&mut waiter.receiver), cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(result) => {
                        self.waiter.take();
                        let result = result?;
                        if result != WAIT_OBJECT_0 {
                            return Poll::Ready(Err(anyhow::anyhow!(
                                crate::process_group::unexpected_wait_result(result)
                            )));
                        }
                        Poll::Ready(self.try_wait()?.ok_or_else(|| {
                            anyhow::anyhow!("process remained active after wait was signaled")
                        }))
                    }
                }
            }
        }
    }
}

