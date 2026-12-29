#![allow(clippy::unwrap_used)]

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

use anyhow::Context as _;
use filedescriptor::OwnedHandle;
use portable_pty::Child;
use portable_pty::ChildKiller;
use portable_pty::ExitStatus;
use std::io::Error as IoError;
use std::io::Result as IoResult;
use std::os::windows::io::AsRawHandle;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use winapi::shared::minwindef::BOOL;
use winapi::shared::minwindef::DWORD;
use winapi::shared::minwindef::FARPROC;
use winapi::shared::minwindef::PFILETIME;
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::libloaderapi::GetProcAddress;
use winapi::um::processthreadsapi::*;
use winapi::um::synchapi::WaitForSingleObject;
use winapi::um::winbase::INFINITE;
use winapi::um::winnt::HANDLE;
use winapi::um::winnt::PTP_CALLBACK_ENVIRON;
use winapi::um::winnt::PTP_CALLBACK_INSTANCE;
use winapi::um::winnt::PTP_WAIT;
use winapi::um::winnt::PTP_WAIT_CALLBACK;
use winapi::um::winnt::PVOID;
use winapi::um::winnt::TP_WAIT;
use winapi::um::winnt::TP_WAIT_RESULT;

/// Follows the name of the launcher that refuses a batch file.
pub(crate) const BATCH_ARGV_REFUSED: &str = "cannot execute batch argv directly; invoke cmd.exe /d /c with an explicit shell script";
const PROCESS_HANDLE_POISONED: &str = "process handle lock poisoned";

const WAIT_OBJECT_0_RESULT: DWORD = 0;
const WAIT_FAILED_RESULT: DWORD = u32::MAX;

pub(crate) mod conpty;
mod job;
mod job_programs;
mod process_details;
mod procthreadattr;
mod pseudo_console;

pub use conpty::ConPtySystem;
pub use job::JobCustodyDiagnostic;
pub use job::JobCustodyPhase;
pub use job::JobObject;
pub use job::set_job_custody_sink;
pub use job_programs::JobPrograms;
pub use job_programs::StartedProgram;
pub use process_details::ProcessDetails;
pub use pseudo_console::PsuedoCon;

pub(crate) fn is_batch_extension(extension: &std::ffi::OsStr) -> bool {
    extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
}

// Kernel32 and ntdll are process-lifetime modules. Resolve exports from the
// loaded system modules without performing a DLL search or loading a library.
pub(crate) fn system_export(module: &str, name: &'static std::ffi::CStr) -> Option<FARPROC> {
    let wide: Vec<u16> = module.encode_utf16().chain(Some(0)).collect();
    // SAFETY: wide is NUL-terminated and name is a C string.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    let address = unsafe { GetProcAddress(module, name.as_ptr()) };
    (!address.is_null()).then_some(address)
}

// These kernel32 declarations mirror winapi's optional threadpoolapiset
// module. Unlike a dedicated waiter thread they use the Windows shared pool.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateThreadpoolWait(
        callback: PTP_WAIT_CALLBACK,
        context: PVOID,
        environment: PTP_CALLBACK_ENVIRON,
    ) -> PTP_WAIT;
    fn SetThreadpoolWait(wait: PTP_WAIT, handle: HANDLE, timeout: PFILETIME);
    fn WaitForThreadpoolWaitCallbacks(wait: PTP_WAIT, cancel_pending: BOOL);
    fn CloseThreadpoolWait(wait: PTP_WAIT);
    fn DisassociateCurrentThreadFromCallback(instance: PTP_CALLBACK_INSTANCE);
}

type WaitContext = Option<tokio::sync::oneshot::Sender<DWORD>>;

#[derive(Debug)]
struct RegisteredProcessWait {
    wait: NonNull<TP_WAIT>,
    context: NonNull<WaitContext>,
    receiver: tokio::sync::oneshot::Receiver<DWORD>,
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
                std::ptr::null_mut(),
            )
        };
        let Some(wait) = NonNull::new(wait) else {
            let error = IoError::last_os_error();
            // SAFETY: Registration failed without arming a callback.
            drop(unsafe { Box::from_raw(context.as_ptr()) });
            return Err(error);
        };
        // SAFETY: The process handle cannot be replaced, and the resulting
        // wait keeps it live until cancellation or callback completion.
        // A null timeout waits indefinitely without occupying a dedicated thread.
        unsafe { SetThreadpoolWait(wait.as_ptr(), handle.cast(), std::ptr::null_mut()) };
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
            SetThreadpoolWait(self.wait.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut());
            WaitForThreadpoolWaitCallbacks(self.wait.as_ptr(), 1);
            CloseThreadpoolWait(self.wait.as_ptr());
            drop(Box::from_raw(self.context.as_ptr()));
        }
    }
}

unsafe extern "system" fn process_wait_callback(
    instance: PTP_CALLBACK_INSTANCE,
    context: PVOID,
    _wait: PTP_WAIT,
    result: TP_WAIT_RESULT,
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
pub struct WinChild {
    proc: Arc<Mutex<OwnedHandle>>,
    job: Arc<JobObject>,
    waiter: Option<RegisteredProcessWait>,
}

impl WinChild {
    pub(crate) fn job(&self) -> Arc<JobObject> {
        Arc::clone(&self.job)
    }

    pub(crate) fn new(proc: OwnedHandle, job: Arc<JobObject>) -> Self {
        Self {
            proc: Arc::new(Mutex::new(proc)),
            job,
            waiter: None,
        }
    }

    fn is_complete(&mut self) -> IoResult<Option<ExitStatus>> {
        let mut status: DWORD = 0;
        let proc = self
            .proc
            .lock()
            .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))?;
        // A terminating process can publish its exit code before its handle is
        // signaled. Only the native wait proves that the process has exited.
        // SAFETY: the mutex guard keeps the process handle live throughout this zero-duration wait.
        match unsafe { WaitForSingleObject(proc.as_raw_handle() as _, 0) } {
            winapi::shared::winerror::WAIT_TIMEOUT => return Ok(None),
            WAIT_FAILED_RESULT => return Err(IoError::last_os_error()),
            WAIT_OBJECT_0_RESULT => {}
            result => {
                return Err(IoError::other(crate::process_group::unexpected_wait_result(result)));
            }
        }
        // SAFETY: proc owns a live process handle and status is writable DWORD storage for the
        // exit-code output.
        let res = unsafe { GetExitCodeProcess(proc.as_raw_handle() as _, &mut status) };
        if res == 0 {
            return Err(IoError::last_os_error());
        }
        drop(proc);
        self.preserve_descendants();
        Ok(Some(ExitStatus::with_exit_code(status)))
    }

    fn do_kill(&mut self) -> IoResult<()> {
        terminate_job_or_process(&self.job, self.proc.as_ref())
    }

    fn preserve_descendants(&self) {
        if let Err(err) = self.job.preserve_descendants_or_reconcile() {
            log::warn!("ConPTY descendant preservation uncertain after root exit; job retained: {err}");
        }
    }
}

impl ChildKiller for WinChild {
    fn kill(&mut self) -> IoResult<()> {
        self.do_kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(WinChildKiller {
            job: Arc::clone(&self.job),
            proc: Arc::clone(&self.proc),
        })
    }
}

#[derive(Debug)]
pub struct WinChildKiller {
    job: Arc<JobObject>,
    proc: Arc<Mutex<OwnedHandle>>,
}

impl ChildKiller for WinChildKiller {
    fn kill(&mut self) -> IoResult<()> {
        terminate_job_or_process(&self.job, self.proc.as_ref())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(WinChildKiller {
            job: Arc::clone(&self.job),
            proc: Arc::clone(&self.proc),
        })
    }
}

pub(crate) fn terminate_process(process: &impl AsRawHandle) -> IoResult<()> {
    // SAFETY: both callers retain the owned handle (or its mutex guard)
    // until TerminateProcess returns.
    let terminated = unsafe { TerminateProcess(process.as_raw_handle() as _, 1) };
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

fn terminate_job_or_process(job: &JobObject, process: &Mutex<OwnedHandle>) -> IoResult<()> {
    match job.terminate() {
        Ok(()) => Ok(()),
        Err(job_err) => {
            log::warn!(
                "ConPTY failed to terminate process tree; terminating root process: {job_err}"
            );
            let fallback = process
                .lock()
                .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))
                .and_then(|handle| terminate_process(&*handle));
            Err(root_fallback_error("ConPTY", job_err, fallback))
        }
    }
}

impl Child for WinChild {
    fn try_wait(&mut self) -> IoResult<Option<ExitStatus>> {
        self.is_complete()
    }

    fn wait(&mut self) -> IoResult<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        let process = self
            .proc
            .lock()
            .map_err(|_| IoError::other(PROCESS_HANDLE_POISONED))?
            .as_raw_handle();
        // SAFETY: self owns the process for this call; other owners can
        // terminate it but cannot replace or close its handle. Do not hold
        // the lock across the wait, since a concurrent killer may need it.
        let wait_result = unsafe { WaitForSingleObject(process.cast(), INFINITE) };
        if wait_result == WAIT_FAILED_RESULT {
            return Err(IoError::last_os_error());
        }
        if wait_result != WAIT_OBJECT_0_RESULT {
            return Err(IoError::other(crate::process_group::unexpected_wait_result(wait_result)));
        }
        let mut status: DWORD = 0;
        // SAFETY: self keeps process live, and status is writable DWORD storage.
        let res = unsafe { GetExitCodeProcess(process.cast(), &mut status) };
        if res != 0 {
            self.preserve_descendants();
            Ok(ExitStatus::with_exit_code(status))
        } else {
            Err(IoError::last_os_error())
        }
    }

    fn process_id(&self) -> Option<u32> {
        // SAFETY: The mutex guard keeps the owned process handle live while GetProcessId reads
        // its process identity.
        let proc = self.proc.lock().ok()?;
        let res = unsafe { GetProcessId(proc.as_raw_handle() as _) };
        if res == 0 { None } else { Some(res) }
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        let proc = self.proc.lock().ok()?;
        Some(proc.as_raw_handle())
    }
}

impl std::future::Future for WinChild {
    type Output = anyhow::Result<ExitStatus>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<anyhow::Result<ExitStatus>> {
        match self.is_complete() {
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
                        if result != WAIT_OBJECT_0_RESULT {
                            return Poll::Ready(Err(anyhow::anyhow!(
                                crate::process_group::unexpected_wait_result(result)
                            )));
                        }
                        Poll::Ready(self.is_complete()?.ok_or_else(|| {
                            anyhow::anyhow!("process remained active after wait was signaled")
                        }))
                    }
                }
            }
        }
    }
}

