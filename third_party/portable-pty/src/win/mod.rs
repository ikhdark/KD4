use crate::{Child, ChildKiller, ExitStatus};
use anyhow::Context as _;
use filedescriptor::OwnedHandle;
use std::io::{Error as IoError, Result as IoResult};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::pin::Pin;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use winapi::shared::minwindef::DWORD;
use winapi::shared::winerror::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
use winapi::um::processthreadsapi::{GetExitCodeProcess, GetProcessId, TerminateProcess};
use winapi::um::synchapi::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use winapi::um::winbase::{INFINITE, WAIT_FAILED, WAIT_OBJECT_0};

pub mod conpty;
mod procthreadattr;
mod psuedocon;

#[cfg(test)]
mod audit_tests;

#[derive(Debug)]
pub struct WinChild {
    // Cancel before releasing the child's share of the handle.
    waiter: Option<ProcessWaiter>,
    proc: Arc<OwnedHandle>,
}

impl WinChild {
    fn new(proc: OwnedHandle) -> Self {
        Self {
            waiter: None,
            proc: Arc::new(proc),
        }
    }
}

fn exit_status(proc: &OwnedHandle) -> IoResult<ExitStatus> {
    let mut status: DWORD = 0;
    if unsafe { GetExitCodeProcess(proc.as_raw_handle() as _, &mut status) } == 0 {
        return Err(IoError::last_os_error());
    }
    Ok(ExitStatus::with_exit_code(status))
}

fn wait_error(outcome: DWORD) -> IoError {
    if outcome == WAIT_FAILED {
        IoError::last_os_error()
    } else {
        IoError::other(format!("unexpected process wait result: {outcome}"))
    }
}

fn wait_process(proc: &OwnedHandle, timeout: DWORD) -> IoResult<Option<ExitStatus>> {
    // The signaled state, not the exit code, distinguishes a live process
    // from one that really exited with STILL_ACTIVE (259).
    match unsafe { WaitForSingleObject(proc.as_raw_handle() as _, timeout) } {
        WAIT_OBJECT_0 => exit_status(proc).map(Some),
        WAIT_TIMEOUT if timeout != INFINITE => Ok(None),
        outcome => Err(wait_error(outcome)),
    }
}

fn kill_process(proc: &OwnedHandle) -> IoResult<()> {
    if unsafe { TerminateProcess(proc.as_raw_handle() as _, 1) } != 0 {
        return Ok(());
    }
    let error = IoError::last_os_error();
    // Windows reports ACCESS_DENIED for an already terminated process.
    // Do not suppress genuine access failures for a process still running.
    if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
        && unsafe { WaitForSingleObject(proc.as_raw_handle() as _, 0) } == WAIT_OBJECT_0
    {
        return Ok(());
    }
    Err(error)
}

impl ChildKiller for WinChild {
    fn kill(&mut self) -> IoResult<()> {
        kill_process(&self.proc)
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(WinChildKiller {
            proc: Arc::clone(&self.proc),
        })
    }
}

#[derive(Debug)]
pub struct WinChildKiller {
    proc: Arc<OwnedHandle>,
}

impl ChildKiller for WinChildKiller {
    fn kill(&mut self) -> IoResult<()> {
        kill_process(&self.proc)
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Self {
            proc: Arc::clone(&self.proc),
        })
    }
}

impl Child for WinChild {
    fn try_wait(&mut self) -> IoResult<Option<ExitStatus>> {
        wait_process(&self.proc, 0)
    }

    fn wait(&mut self) -> IoResult<ExitStatus> {
        match wait_process(&self.proc, INFINITE)? {
            Some(status) => Ok(status),
            None => Err(wait_error(WAIT_TIMEOUT)),
        }
    }

    fn process_id(&self) -> Option<u32> {
        match unsafe { GetProcessId(self.proc.as_raw_handle() as _) } {
            0 => None,
            id => Some(id),
        }
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        Some(self.proc.as_raw_handle())
    }
}

#[derive(Debug, Default)]
struct Notification {
    result: Option<IoResult<ExitStatus>>,
    waker: Option<Waker>,
}

#[derive(Debug)]
struct ProcessWaiter {
    cancel: Arc<OwnedHandle>,
    notification: Arc<Mutex<Notification>>,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ProcessWaiter {
    fn start(proc: Arc<OwnedHandle>, waker: Waker) -> IoResult<Self> {
        let handle = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(IoError::last_os_error());
        }
        let cancel = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle as _) });
        let notification = Arc::new(Mutex::new(Notification {
            result: None,
            waker: Some(waker),
        }));
        let owned_cancel = Arc::clone(&cancel);
        let owned_notification = Arc::clone(&notification);
        let _worker = std::thread::Builder::new()
            .name("portable-pty process wait".into())
            .spawn(move || {
                // This thread owns both handles for the full native wait, even
                // when the child or the future is dropped before the thread starts.
                let handles = [owned_cancel.as_raw_handle() as _, proc.as_raw_handle() as _];
                let result =
                    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) } {
                        WAIT_OBJECT_0 => return,
                        outcome if outcome == WAIT_OBJECT_0 + 1 => exit_status(&proc),
                        outcome => Err(wait_error(outcome)),
                    };
                let waker = {
                    let mut state = owned_notification.lock().unwrap();
                    state.result = Some(result);
                    state.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            })?;
        Ok(Self {
            cancel,
            notification,
            #[cfg(test)]
            worker: Some(_worker),
        })
    }

    fn poll(&self, cx: &Context<'_>) -> Poll<IoResult<ExitStatus>> {
        let mut state = self.notification.lock().unwrap();
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        if !state
            .waker
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            state.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for ProcessWaiter {
    fn drop(&mut self) {
        // Release the executor's waker and wake the worker even if the child
        // never exits. The worker keeps these handles alive until it returns.
        let waker = self.notification.lock().unwrap().waker.take();
        if unsafe { SetEvent(self.cancel.as_raw_handle() as _) } == 0 {
            log::error!(
                "failed to cancel Windows process wait: {}",
                IoError::last_os_error()
            );
        }
        drop(waker);
    }
}

impl std::future::Future for WinChild {
    type Output = anyhow::Result<ExitStatus>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(waiter) = &self.waiter {
            let result = waiter.poll(cx);
            if result.is_ready() {
                self.waiter = None;
            }
            return result.map(|r| r.context("failed to wait for Windows process"));
        }
        match self.try_wait() {
            Ok(Some(status)) => Poll::Ready(Ok(status)),
            Err(err) => Poll::Ready(Err(err).context("failed to query Windows process")),
            Ok(None) => match ProcessWaiter::start(Arc::clone(&self.proc), cx.waker().clone()) {
                Ok(waiter) => {
                    self.waiter = Some(waiter);
                    Poll::Pending
                }
                Err(err) => {
                    Poll::Ready(Err(err).context("failed to register Windows process wait"))
                }
            },
        }
    }
}
