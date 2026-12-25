use std::io;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;
use super::ChildTerminator;

type ProcessReconciliation = Box<dyn FnMut() -> io::Result<()> + Send>;

#[derive(Default)]
struct ReconciliationQueue {
    pending: Vec<ProcessReconciliation>,
    worker_started: bool,
    retry_scheduled: bool,
}

fn reconciliation_queue() -> &'static (StdMutex<ReconciliationQueue>, std::sync::Condvar) {
    static QUEUE: std::sync::OnceLock<(StdMutex<ReconciliationQueue>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(Default::default)
}

fn start_reconciliation_worker() -> io::Result<()> {
    let (queue, ready) = reconciliation_queue();
    let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !state.worker_started {
        std::thread::Builder::new()
            .name("codex-process-cleanup".into())
            .spawn(reconcile_processes)?;
        state.worker_started = true;
    }
    ready.notify_one();
    Ok(())
}

fn reconcile_processes() {
    use std::time::{Duration, Instant};
    let (queue, ready) = reconciliation_queue();
    let mut retry = Vec::<ProcessReconciliation>::new();
    let mut retry_at = Instant::now();
    loop {
        let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.pending.is_empty() {
            if retry.is_empty() {
                state = ready.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            } else {
                let remaining = retry_at.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                state = ready.wait_timeout(state, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }
        let mut work = std::mem::take(&mut state.pending);
        drop(state);
        if Instant::now() >= retry_at && !retry.is_empty() {
            work.append(&mut retry);
            retry_at = Instant::now() + Duration::from_secs(1);
        }
        let first_failure = retry.is_empty();
        for mut operation in work {
            // A driver-supplied callback must not take down the worker or
            // discard unrelated cleanup owners.
            if !matches!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut operation)),
                Ok(Ok(()))
            ) {
                retry.push(operation);
            }
        }
        if first_failure && !retry.is_empty() {
            retry_at = Instant::now() + Duration::from_secs(1);
        }
    }
}

// Arbitrary driver or observer callbacks may never return. Bound their
// concurrent native threads, but never run them on the finite cleanup worker
// or abandon custody when that separate capacity is full.
pub(crate) fn retain_blocking_process_reconciliation(
    thread_name: &str,
    operation: impl FnMut() -> io::Result<()> + Send + 'static,
    on_spawn_failure: impl FnOnce(io::Error),
) {
    use std::sync::atomic::{AtomicU8, AtomicUsize};

    const MAX_BLOCKING: usize = 4;
    const READY: u8 = 0;
    const RUNNING: u8 = 1;
    const SETTLED: u8 = 2;
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);

    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Release);
        }
    }

    let name = thread_name.to_owned();
    let status = Arc::new(AtomicU8::new(READY));
    let operation = Arc::new(StdMutex::new(operation));
    retain_process_reconciliation(
        thread_name,
        move || {
            match status.load(Ordering::Acquire) {
                SETTLED => return Ok(()),
                RUNNING => return Err(io::ErrorKind::WouldBlock.into()),
                _ => {}
            }
            ACTIVE.try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_BLOCKING).then_some(active + 1)
            }).map_err(|_| io::ErrorKind::WouldBlock)?;
            let slot = Slot;
            status.store(RUNNING, Ordering::Release);
            let worker_status = Arc::clone(&status);
            let operation = Arc::clone(&operation);
            if let Err(error) = std::thread::Builder::new().name(name.clone()).spawn(move || {
                let _slot = slot;
                let settled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut operation = operation.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    operation()
                }));
                worker_status.store(if matches!(settled, Ok(Ok(()))) { SETTLED } else { READY }, Ordering::Release);
            }) {
                status.store(READY, Ordering::Release);
                return Err(error);
            }
            Err(io::ErrorKind::WouldBlock.into())
        },
        on_spawn_failure,
    );
}

pub(crate) fn retain_process_reconciliation(
    _thread_name: &str,
    operation: impl FnMut() -> io::Result<()> + Send + 'static,
    on_spawn_failure: impl FnOnce(io::Error),
) {
    let (queue, _) = reconciliation_queue();
    queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending.push(Box::new(operation));
    if let Err(error) = start_reconciliation_worker() {
        // Every new submission can retry startup. Also retry without needing
        // another process when the current runtime is still available.
        let runtime = tokio::runtime::Handle::try_current().ok();
        if let Some(runtime) = runtime {
            let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.worker_started && !state.retry_scheduled {
                state.retry_scheduled = true;
                drop(state);
                let retry = ReconciliationStartupRetry;
                runtime.spawn(async move {
                    let _retry = retry;
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        if start_reconciliation_worker().is_ok() {
                            break;
                        }
                    }
                });
            }
        }
        on_spawn_failure(error);
    }
}

struct ReconciliationStartupRetry;

impl Drop for ReconciliationStartupRetry {
    fn drop(&mut self) {
        reconciliation_queue().0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).retry_scheduled = false;
    }
}

pub(super) fn reconcile_kill(result: io::Result<()>, reported_failure: &mut bool) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        Err(error) => {
            if error.kind() != io::ErrorKind::WouldBlock && !*reported_failure {
                log::warn!(target: super::LOG_TARGET, "process shutdown not confirmed; retaining cleanup owner: {error}");
                *reported_failure = true;
            }
            Err(error)
        }
        Ok(()) => Ok(()),
    }
}

#[cfg(windows)]
pub(crate) fn require_tree_empty(result: io::Result<bool>) -> io::Result<()> {
    if result? {
        Ok(())
    } else {
        Err(io::ErrorKind::WouldBlock.into())
    }
}

pub(crate) fn retain_terminator(killer: Box<dyn ChildTerminator>) {
    let mut killer = Some(killer);
    let mut reported_failure = false;
    retain_process_reconciliation(
        "codex-tree-cleanup",
        move || {
            match killer.as_mut().and_then(|killer| killer.try_kill()) {
                Some(result) => reconcile_kill(result, &mut reported_failure),
                None => {
                    if let Some(mut killer) = killer.take() {
                        retain_blocking_process_reconciliation(
                            "codex-driver-tree-cleanup",
                            move || reconcile_kill(killer.kill(), &mut reported_failure),
                            |error| log::error!(target: super::LOG_TARGET, "could not schedule driver tree cleanup; terminator retained: {error}"),
                        );
                    }
                    Ok(())
                }
            }
        },
        |error| log::error!(
            target: super::LOG_TARGET, "could not start tree cleanup reconciliation; shutdown uncertain, terminator retained: {error}"
        ),
    );
}
