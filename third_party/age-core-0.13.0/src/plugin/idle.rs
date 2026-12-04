//! Windows watchdog for an owned plugin connection's parent pipe ends.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::process::{ChildStdin, ChildStdout};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::IO::CancelIoEx;

const CANCEL_RETRY: Duration = Duration::from_millis(2);

/// Times individual pipe calls, not protocol processing or user callbacks.
pub(super) struct Idle {
    control: Arc<Control>,
    watchdog: Option<JoinHandle<()>>,
    serial: Mutex<()>,
}

struct Control {
    timeout: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    pending: Option<Pending>,
    shutdown: bool,
}

struct Pending {
    pipe: PipeHandle,
    started: Instant,
    fired: bool,
}

struct PipeHandle(RawHandle);

// SAFETY: the OS permits CancelIoEx from another thread. Only the two typed
// entrypoints arm the handle; each owns a mutable borrow of the pipe until
// disarm, and the watchdog never uses a handle outside the state lock.
unsafe impl Send for PipeHandle {}

impl Idle {
    pub(super) fn new(timeout: Duration) -> io::Result<Self> {
        let control = Arc::new(Control {
            timeout,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        });
        let watched = Arc::clone(&control);
        let watchdog = thread::Builder::new()
            .name("age-plugin-idle".into())
            .spawn(move || watched.watch())?;
        Ok(Self {
            control,
            watchdog: Some(watchdog),
            serial: Mutex::new(()),
        })
    }

    pub(super) fn read(&self, pipe: &mut ChildStdout, buf: &mut [u8]) -> io::Result<usize> {
        self.run(PipeHandle(pipe.as_raw_handle()), || pipe.read(buf))
    }

    pub(super) fn write(&self, pipe: &mut ChildStdin, buf: &[u8]) -> io::Result<usize> {
        self.run(PipeHandle(pipe.as_raw_handle()), || pipe.write(buf))
    }

    // Keep this private: the operation must not replace or close the watched
    // handle, retry an I/O call, or perform any other I/O under the same arm.
    fn run<T>(&self, pipe: PipeHandle, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _serial = self.serial.lock().unwrap_or_else(|err| err.into_inner());
        if self.control.timeout.is_zero() {
            return Err(Self::elapsed());
        }

        let mut state = self.control.state.lock().unwrap();
        state.pending = Some(Pending {
            pipe,
            started: Instant::now(),
            fired: false,
        });
        self.control.changed.notify_one();
        drop(state);

        let mut armed = Armed(Some(&self.control));
        let result = operation();
        let finished = Instant::now();
        let pending = armed.disarm().unwrap();
        if pending.fired || finished.duration_since(pending.started) >= self.control.timeout {
            Err(Self::elapsed())
        } else {
            result
        }
    }

    fn elapsed() -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, "age plugin pipe I/O timed out")
    }
}

impl Drop for Idle {
    fn drop(&mut self) {
        self.control.state.lock().unwrap().shutdown = true;
        self.control.changed.notify_one();
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

struct Armed<'a>(Option<&'a Control>);

impl Armed<'_> {
    fn disarm(&mut self) -> Option<Pending> {
        let control = self.0.take()?;
        // Any in-flight CancelIoEx call finishes while acquiring this lock.
        // After removing the arm no cancellation can target subsequent I/O.
        let pending = control.state.lock().unwrap().pending.take();
        control.changed.notify_one();
        pending
    }
}

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        self.disarm();
    }
}

impl Control {
    fn watch(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.shutdown {
            let wait = state.pending.as_mut().and_then(|pending| {
                let remaining = self.timeout.saturating_sub(pending.started.elapsed());
                if !remaining.is_zero() {
                    return Some(remaining);
                }
                pending.fired = true;

                // Rust uses overlapped I/O for these parent pipe ends, so
                // CancelSynchronousIo on the calling thread is insufficient.
                // SAFETY: the armed operation keeps the handle live, and
                // this connection alone uses this parent pipe end. There is
                // only one operation to cancel. No future operation starts
                // until the state lock lets the current operation disarm.
                let canceled = unsafe { CancelIoEx(pending.pipe.0, std::ptr::null()) };
                // Windows may not see an IRP yet if the caller was preempted
                // before issuing it. Retry at a bounded rate until Windows
                // accepts cancellation or the call disarms.
                (canceled == 0).then_some(CANCEL_RETRY)
            });
            state = match wait {
                Some(duration) => self.changed.wait_timeout(state, duration).unwrap().0,
                None => self.changed.wait(state).unwrap(),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_millis(150);
    const FALLBACK: Duration = Duration::from_secs(8);

    struct Fixture {
        child: Child,
        input: ChildStdin,
        output: ChildStdout,
    }

    impl Fixture {
        fn start(mode: &str) -> Self {
            let (_, module) = module_path!().split_once("::").unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{module}::idle_pipe_fixture"),
                    "--ignored",
                    "--nocapture",
                ])
                .env("AGE_CORE_TEST_IDLE_PIPE", mode)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut fixture = Self {
                input: child.stdin.take().unwrap(),
                output: child.stdout.take().unwrap(),
                child,
            };
            let mut reader = BufReader::new(&mut fixture.output);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0, "no ready marker");
                if line.trim() == "idle-pipe-ready" {
                    break;
                }
            }
            fixture
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "run only as a disposable child with piped stdio"]
    fn idle_pipe_fixture() {
        let Ok(mode) = std::env::var("AGE_CORE_TEST_IDLE_PIPE") else {
            return;
        };

        println!("idle-pipe-ready");
        io::stdout().flush().unwrap();
        if mode == "read" {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut byte = [0];
                if io::stdin().read_exact(&mut byte).is_ok() {
                    let _ = tx.send(byte);
                }
            });
            if let Ok(byte) = rx.recv_timeout(FALLBACK) {
                io::stdout().write_all(&byte).unwrap();
                io::stdout().flush().unwrap();
            }
        } else {
            // Leave stdin unread so the parent stops making write progress.
            thread::sleep(FALLBACK);
        }
    }

    #[test]
    fn times_out_blocked_read_without_canceling_later_io() {
        let mut fixture = Fixture::start("read");
        let idle = Idle::new(TIMEOUT).unwrap();
        let mut byte = [0];
        let start = Instant::now();
        let err = idle.read(&mut fixture.output, &mut byte).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < FALLBACK / 2, "child fallback ended read");

        fixture.input.write_all(b"x").unwrap();
        // The same parent handle must remain usable after cancellation.
        assert_eq!(idle.read(&mut fixture.output, &mut byte).unwrap(), 1);
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn times_out_blocked_write() {
        let mut fixture = Fixture::start("write");
        let idle = Idle::new(TIMEOUT).unwrap();
        let data = vec![0; 2 * 1024 * 1024];
        let start = Instant::now();
        // Account for a platform allowing a partial write into the free
        // buffer before the subsequent call blocks.
        let err = loop {
            match idle.write(&mut fixture.input, &data) {
                Ok(count) => assert_ne!(count, 0),
                Err(err) => break err,
            }
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < FALLBACK / 2, "child fallback ended write");
    }

    #[test]
    fn retries_when_firing_precedes_the_syscall_and_disarms_on_unwind() {
        fn require_send_sync<T: Send + Sync>() {}
        require_send_sync::<Idle>();

        let mut fixture = Fixture::start("read");
        let idle = Idle::new(TIMEOUT).unwrap();
        let mut byte = [0];
        let res = catch_unwind(AssertUnwindSafe(|| {
            let _ = idle.run::<()>(PipeHandle(fixture.output.as_raw_handle()), || {
                panic!("unwind while armed");
            });
        }));
        assert!(res.is_err());
        assert!(idle.control.state.lock().unwrap().pending.is_none());

        let start = Instant::now();
        let err = idle
            .run(PipeHandle(fixture.output.as_raw_handle()), || {
                while !idle
                    .control
                    .state
                    .lock()
                    .unwrap()
                    .pending
                    .as_ref()
                    .unwrap()
                    .fired
                {
                    assert!(start.elapsed() < FALLBACK / 2, "watchdog did not fire");
                    thread::sleep(Duration::from_millis(1));
                }
                // Observe the raw error independently of the TimedOut wrapper.
                let err = fixture.output.read(&mut byte).unwrap_err();
                assert_eq!(
                    err.raw_os_error(),
                    Some(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED as i32)
                );
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < FALLBACK / 2, "child fallback ended read");

        fixture.input.write_all(b"x").unwrap();
        assert_eq!(idle.read(&mut fixture.output, &mut byte).unwrap(), 1);
        assert_eq!(&byte, b"x");
    }
}
