use super::*;
use crate::{native_pty_system, CommandBuilder, PtySize};
use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::task::Wake;
use std::time::{Duration, Instant};
use winapi::um::processthreadsapi::OpenProcess;
use winapi::um::winnt::{PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE};

const HELPER: &str = "win::audit_tests::disposable_child";
const MODE: &str = "PORTABLE_PTY_AUDIT_HELPER_MODE";
const DEADLINE: Duration = Duration::from_secs(8);

#[test]
fn disposable_child() {
    match std::env::var(MODE).as_deref() {
        Ok("console") => {
            println!("PORTABLE_PTY_READY");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            println!("PORTABLE_PTY_REPLY:{}", line.trim());
        }
        Ok("backpressure") => {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "PORTABLE_PTY_FLOOD_STARTED").unwrap();
            stdout.flush().unwrap();
            let block = vec![b'X'; 1024 * 1024];
            while stdout.write_all(&block).is_ok() {
                if stdout.flush().is_err() {
                    break;
                }
            }
        }
        Ok(status) => {
            let _ = std::io::stdin().read(&mut [0]);
            std::process::exit(status.parse().unwrap());
        }
        Err(_) => {}
    }
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn child(status: u32) -> (ChildGuard, WinChild) {
    let child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", HELPER, "--nocapture"])
            .env(MODE, status.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let handle = OwnedHandle::dup(&child.0).unwrap();
    (child, WinChild::new(handle))
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Windows operation"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn exit_status_uses_signaled_process_not_still_active_code() {
    for expected in [0, 31, 259] {
        let (mut guard, mut process) = child(expected);
        assert!(process.try_wait().unwrap().is_none());
        drop(guard.0.stdin.take());
        until(|| process.try_wait().unwrap().is_some());
        assert_eq!(process.try_wait().unwrap().unwrap().exit_code(), expected);
        assert_eq!(process.wait().unwrap().exit_code(), expected);
    }
}

#[derive(Default)]
struct WakeCounter(AtomicUsize);

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn future_reuses_waiter_and_notifies_replacement_waker_for_259() {
    let (mut guard, mut process) = child(259);
    let first = Arc::new(WakeCounter::default());
    let second = Arc::new(WakeCounter::default());
    let first_waker = Waker::from(Arc::clone(&first));
    let second_waker = Waker::from(Arc::clone(&second));
    let mut cx = Context::from_waker(&first_waker);
    assert!(Pin::new(&mut process).poll(&mut cx).is_pending());
    let waiter = process
        .waiter
        .as_ref()
        .unwrap()
        .worker
        .as_ref()
        .unwrap()
        .thread()
        .id();
    let mut cx = Context::from_waker(&second_waker);
    for _ in 0..128 {
        assert!(Pin::new(&mut process).poll(&mut cx).is_pending());
        assert_eq!(
            process
                .waiter
                .as_ref()
                .unwrap()
                .worker
                .as_ref()
                .unwrap()
                .thread()
                .id(),
            waiter,
        );
    }

    drop(guard.0.stdin.take());
    until(|| second.0.load(Ordering::SeqCst) == 1);
    assert_eq!(first.0.load(Ordering::SeqCst), 0);
    match Pin::new(&mut process).poll(&mut cx) {
        Poll::Ready(Ok(status)) => assert_eq!(status.exit_code(), 259),
        result => panic!("expected a completed future, got {:?}", result),
    }
}

#[test]
fn dropping_pending_future_releases_the_waiter_without_killing_child() {
    let (mut guard, mut process) = child(0);
    let observed_handle = Arc::downgrade(&process.proc);
    let counter = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&counter));
    assert!(Pin::new(&mut process)
        .poll(&mut Context::from_waker(&waker))
        .is_pending());
    let thread = process.waiter.as_mut().unwrap().worker.take().unwrap();
    // No wait for the helper or native waiter to start before initiating drop.
    drop(process);
    until(|| thread.is_finished());
    thread.join().unwrap();
    assert!(observed_handle.upgrade().is_none());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    assert!(guard.0.try_wait().unwrap().is_none());
}

fn with_access(pid: u32, access: DWORD) -> WinChild {
    let handle = unsafe { OpenProcess(access, 0, pid) };
    assert!(
        !handle.is_null(),
        "OpenProcess failed: {}",
        IoError::last_os_error()
    );
    WinChild::new(unsafe { OwnedHandle::from_raw_handle(handle as _) })
}

#[test]
fn direct_and_cloned_killers_preserve_real_failures_and_allow_completed_child() {
    for cloned in [false, true] {
        let (_guard, mut process) = child(0);
        let pid = process.process_id().unwrap();
        let mut limited = with_access(pid, SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION);
        let err = if cloned {
            limited.clone_killer().clone_killer().kill().unwrap_err()
        } else {
            limited.kill().unwrap_err()
        };
        assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        assert!(process.try_wait().unwrap().is_none());

        if cloned {
            process.clone_killer().clone_killer().kill().unwrap();
        } else {
            process.kill().unwrap();
        }
        until(|| process.try_wait().unwrap().is_some());
        assert_eq!(process.wait().unwrap().exit_code(), 1);
        process.kill().unwrap();
        process.clone_killer().kill().unwrap();
    }
}

#[test]
fn wait_and_query_errors_propagate_through_blocking_and_async_paths() {
    let (mut guard, mut process) = child(0);
    let pid = process.process_id().unwrap();
    let mut no_wait = with_access(pid, PROCESS_QUERY_LIMITED_INFORMATION);
    assert_eq!(
        no_wait.try_wait().unwrap_err().raw_os_error(),
        Some(ERROR_ACCESS_DENIED as i32),
    );
    assert_eq!(
        no_wait.wait().unwrap_err().raw_os_error(),
        Some(ERROR_ACCESS_DENIED as i32),
    );
    let counter = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&counter));
    let mut cx = Context::from_waker(&waker);
    match Pin::new(&mut no_wait).poll(&mut cx) {
        Poll::Ready(Err(err)) => assert_eq!(
            err.downcast_ref::<IoError>().unwrap().raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32),
        ),
        result => panic!("expected an immediate wait error, got {:?}", result),
    }

    let mut no_query = with_access(pid, SYNCHRONIZE);
    assert!(Pin::new(&mut no_query).poll(&mut cx).is_pending());
    drop(guard.0.stdin.take());
    until(|| counter.0.load(Ordering::SeqCst) == 1);
    match Pin::new(&mut no_query).poll(&mut cx) {
        Poll::Ready(Err(err)) => assert_eq!(
            err.downcast_ref::<IoError>().unwrap().raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32),
        ),
        result => panic!("expected a deferred query error, got {:?}", result),
    }
    assert_eq!(
        no_query.wait().unwrap_err().raw_os_error(),
        Some(ERROR_ACCESS_DENIED as i32),
    );
    assert_eq!(
        no_query.try_wait().unwrap_err().raw_os_error(),
        Some(ERROR_ACCESS_DENIED as i32),
    );
    assert_eq!(process.wait().unwrap().exit_code(), 0);
}

fn console_command(mode: &str) -> CommandBuilder {
    let mut command = CommandBuilder::new(std::env::current_exe().unwrap());
    command.args(["--exact", HELPER, "--nocapture"]);
    command.env(MODE, mode);
    command
}

struct PtyChild(Box<dyn Child + Send + Sync>);

impl Drop for PtyChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn drop_pair(pair: crate::PtyPair) {
    let (tx, rx) = mpsc::channel();
    let closer = std::thread::spawn(move || {
        drop(pair);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(DEADLINE)
        .expect("dropping a ConPTY blocked");
    closer.join().unwrap();
}

#[test]
fn console_round_trip_and_close_with_retained_inactive_reader() {
    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let inactive = pair.master.try_clone_reader().unwrap();
    let reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let mut size = pair.master.get_size().unwrap();
    size.rows += 1;
    size.cols += 1;
    pair.master.resize(size).unwrap();
    assert_eq!(pair.master.get_size().unwrap(), size);

    let mut process = PtyChild(
        pair.slave
            .spawn_command(console_command("console"))
            .unwrap(),
    );
    let (tx, rx) = mpsc::channel();
    let capture = std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = Vec::new();
            assert_ne!(
                reader.read_until(b'\n', &mut line).unwrap(),
                0,
                "no ready marker"
            );
            if String::from_utf8_lossy(&line).contains("PORTABLE_PTY_READY") {
                break;
            }
        }
        tx.send(None).unwrap();
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining).unwrap();
        tx.send(Some(remaining)).unwrap();
    });
    assert_eq!(rx.recv_timeout(DEADLINE).unwrap(), None);
    writer.write_all(b"hello from pipe\r").unwrap();
    until(|| process.0.try_wait().unwrap().is_some());
    assert_eq!(process.0.wait().unwrap().exit_code(), 0);
    drop(writer);
    drop_pair(pair);
    let captured = rx
        .recv_timeout(DEADLINE)
        .expect("ConPTY reader never saw EOF")
        .unwrap();
    assert!(String::from_utf8_lossy(&captured).contains("PORTABLE_PTY_REPLY:hello from pipe"));
    drop(inactive);
    capture.join().unwrap();
}

#[test]
fn console_undrained_backpressure_does_not_block_drop_with_or_without_clones() {
    for keep_reader in [false, true] {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut reader = BufReader::new(pair.master.try_clone_reader().unwrap());
        let mut process = PtyChild(
            pair.slave
                .spawn_command(console_command("backpressure"))
                .unwrap(),
        );
        let (tx, rx) = mpsc::channel();
        let marker = std::thread::spawn(move || {
            loop {
                let mut line = Vec::new();
                assert_ne!(
                    reader.read_until(b'\n', &mut line).unwrap(),
                    0,
                    "no flood marker"
                );
                if String::from_utf8_lossy(&line).contains("PORTABLE_PTY_FLOOD_STARTED") {
                    break;
                }
            }
            tx.send(reader).ok().unwrap();
        });
        let reader = rx.recv_timeout(DEADLINE).unwrap();
        marker.join().unwrap();
        let reader = if keep_reader {
            Some(reader)
        } else {
            drop(reader);
            None
        };
        std::thread::sleep(Duration::from_millis(60));
        assert!(process.0.try_wait().unwrap().is_none());
        drop_pair(pair);
        // Closing native ConPTY must be able to terminate its process even if
        // the caller still holds a reader without consuming the tail.
        until(|| process.0.try_wait().unwrap().is_some());
        drop(reader);
    }
}

#[test]
fn console_drop_after_failed_spawn_with_retained_reader() {
    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let reader = pair.master.try_clone_reader().unwrap();
    // An absolute path with an existing parent but a non-executable file.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let error = pair
        .slave
        .spawn_command(CommandBuilder::new(path))
        .unwrap_err();
    assert!(error.to_string().contains("CreateProcessW"), "{:?}", error);
    drop_pair(pair);
    let (tx, rx) = mpsc::channel();
    let drain = std::thread::spawn(move || {
        let mut reader = reader;
        let result = reader.read_to_end(&mut Vec::new());
        tx.send(result).unwrap();
    });
    rx.recv_timeout(DEADLINE)
        .expect("failed-spawn console never closed its output")
        .unwrap();
    drain.join().unwrap();
}
