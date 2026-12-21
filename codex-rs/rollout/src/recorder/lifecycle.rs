use std::io::Error as IoError;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::MAX_PENDING_ROLLOUT_BYTES;
use super::RolloutCmd;
use super::RolloutRecorder;

/// Observable state for the background rollout writer task.
pub(super) struct RolloutWriterTask {
    handle: Mutex<Option<JoinHandle<()>>>,
    terminal_failure: Mutex<Option<Arc<IoError>>>,
    // Clones share custody, not independent lease references. A stopped handle
    // must not keep a terminated writer's logical ownership alive.
    pub(super) writer_lease: Mutex<Option<Arc<std::fs::File>>>,
    lease_custody_released: tokio::sync::watch::Sender<bool>,
    lifecycle: AtomicU8,
    pub(super) shutdown_confirmed: std::sync::atomic::AtomicBool,
    /// Serializes the lifecycle check with command enqueue across recorder
    /// clones so no command can be accepted behind Shutdown.
    enqueue_gate: Arc<tokio::sync::Semaphore>,
    pub(super) pending_bytes: Arc<tokio::sync::Semaphore>,
}

/// The writer future, not its observers, owns release on cancellation or panic.
pub(super) struct RolloutLeaseCustody(pub(super) Arc<RolloutWriterTask>);

impl Drop for RolloutLeaseCustody {
    fn drop(&mut self) {
        if !matches!(
            self.0.lifecycle.load(Ordering::Acquire),
            WRITER_SHUT_DOWN | WRITER_FAILED
        ) {
            self.0.mark_failed(
                IoError::other("rollout writer stopped before terminal settlement").into(),
            );
        }
        // Close the file after the guard, still before signalling release.
        let writer_lease = self
            .0
            .writer_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(writer_lease);
        self.0.lease_custody_released.send_replace(true);
    }
}

const WRITER_ACTIVE: u8 = 0;
const WRITER_SHUTTING_DOWN: u8 = 1;
const WRITER_SHUT_DOWN: u8 = 2;
const WRITER_FAILED: u8 = 3;

pub(super) enum MaintenanceDecision {
    Resume,
    Commit,
    RestoreFailed(Arc<IoError>),
}

/// Temporarily closes the physical writer while retaining ordered admission and
/// logical ownership. Restore files and release maintenance locks before dropping
/// this guard. Cancellation then resumes the same writer, not a replacement task.
pub struct RolloutMaintenanceGuard {
    decision: Option<oneshot::Sender<MaintenanceDecision>>,
    writer_task: Arc<RolloutWriterTask>,
    _enqueue_guard: tokio::sync::OwnedSemaphorePermit,
    _writer_lease: Option<Arc<std::fs::File>>,
}

impl std::fmt::Debug for RolloutMaintenanceGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RolloutMaintenanceGuard")
            .finish_non_exhaustive()
    }
}

impl RolloutMaintenanceGuard {
    /// Reject later admission before releasing the enqueue gate.
    pub fn commit(mut self) {
        self.writer_task.finish_shutdown(true);
        if let Some(decision) = self.decision.take() {
            let _ = decision.send(MaintenanceDecision::Commit);
        }
    }

    /// A failed restore must never reopen/create a replacement rollout.
    pub fn restore_failed(mut self) {
        let error = Arc::new(IoError::other("rollout maintenance restoration failed"));
        self.writer_task.mark_failed(Arc::clone(&error));
        if let Some(decision) = self.decision.take() {
            let _ = decision.send(MaintenanceDecision::RestoreFailed(error));
        }
    }
}

impl Drop for RolloutMaintenanceGuard {
    fn drop(&mut self) {
        if let Some(decision) = self.decision.take() {
            let _ = decision.send(MaintenanceDecision::Resume);
        }
    }
}

impl RolloutWriterTask {
    /// Create task observability state before spawning the writer.
    pub(super) fn new() -> Self {
        Self {
            handle: Mutex::new(None),
            terminal_failure: Mutex::new(None),
            writer_lease: Mutex::new(None),
            lease_custody_released: tokio::sync::watch::Sender::new(false),
            lifecycle: AtomicU8::new(WRITER_ACTIVE),
            shutdown_confirmed: std::sync::atomic::AtomicBool::new(false),
            enqueue_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            pending_bytes: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_ROLLOUT_BYTES)),
        }
    }

    /// Store the spawned task handle so it remains owned for the lifetime of recorder clones.
    pub(super) fn set_handle(&self, handle: JoinHandle<()>) {
        let mut guard = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(handle);
    }

    /// Remember a terminal task failure for future recorder API calls.
    pub(super) fn mark_failed(&self, err: Arc<IoError>) {
        let mut guard = self
            .terminal_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A maintenance guard can publish the failure before the writer exits.
        guard.get_or_insert(err);
        self.lifecycle.store(WRITER_FAILED, Ordering::Release);
    }

    /// Return the terminal writer-task failure, if the task exited with an error.
    pub(super) fn terminal_failure(&self) -> Option<IoError> {
        let guard = self
            .terminal_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(share_io_error)
    }

    async fn acquire_gate(&self) -> std::io::Result<tokio::sync::SemaphorePermit<'_>> {
        self.enqueue_gate
            .acquire()
            .await
            .map_err(|_| IoError::other("rollout enqueue gate is closed"))
    }

    // Blocking staging and maintenance must keep custody after caller cancellation.
    pub(super) async fn acquire_owned_active_gate(
        &self,
        operation: &str,
    ) -> std::io::Result<tokio::sync::OwnedSemaphorePermit> {
        let guard = Arc::clone(&self.enqueue_gate)
            .acquire_owned()
            .await
            .map_err(|_| IoError::other("rollout enqueue gate is closed"))?;
        self.ensure_active(operation)?;
        Ok(guard)
    }

    fn ensure_active(&self, operation: &str) -> std::io::Result<()> {
        match self.lifecycle.load(Ordering::Acquire) {
            WRITER_ACTIVE => Ok(()),
            WRITER_SHUTTING_DOWN => Err(IoError::other(format!(
                "cannot {operation} while rollout shutdown is in progress"
            ))),
            WRITER_SHUT_DOWN => Err(IoError::other(format!(
                "cannot {operation} after rollout shutdown completed"
            ))),
            _ => Err(self.writer_task_failure(operation)),
        }
    }

    fn writer_task_failure(&self, operation: &str) -> IoError {
        self.terminal_failure().unwrap_or_else(|| {
            IoError::other(format!(
                "cannot {operation} after the rollout writer task failed"
            ))
        })
    }

    fn begin_shutdown(&self) -> std::io::Result<()> {
        self.lifecycle
            .compare_exchange(
                WRITER_ACTIVE,
                WRITER_SHUTTING_DOWN,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|state| {
                if state == WRITER_FAILED {
                    return self.writer_task_failure("shut down the rollout");
                }
                let phase = if state == WRITER_SHUTTING_DOWN {
                    "already in progress"
                } else {
                    "already completed"
                };
                IoError::other(format!("rollout shutdown is {phase}"))
            })
    }

    pub(super) fn finish_shutdown(&self, succeeded: bool) {
        if succeeded {
            let writer_lease = self.writer_lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(writer_lease);
        }
        self.lifecycle.store(
            if succeeded {
                WRITER_SHUT_DOWN
            } else {
                WRITER_ACTIVE
            },
            Ordering::Release,
        );
    }
}

pub(super) fn share_io_error(err: &Arc<IoError>) -> IoError {
    if let Some(code) = err.raw_os_error() {
        IoError::from_raw_os_error(code)
    } else {
        // Keep the original error rather than flattening it to text.
        IoError::new(err.kind(), Arc::clone(err))
    }
}

impl RolloutRecorder {
    pub fn writer_lease(&self) -> Option<Arc<std::fs::File>> {
        self.writer_task
            .writer_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// On a terminal/closing writer, wait until its lease custody has unwound.
    /// An active writer remains eligible for retry and must not be retired.
    pub async fn wait_for_writer_retirement(&self) -> bool {
        let phase = self.writer_task.lifecycle.load(Ordering::Acquire);
        if phase == WRITER_ACTIVE {
            return false;
        }
        if phase == WRITER_SHUT_DOWN {
            // Successful shutdown releases the lease before publishing this phase.
            return true;
        }
        let mut released = self.writer_task.lease_custody_released.subscribe();
        if phase == WRITER_FAILED {
            return released.wait_for(|released| *released).await.is_ok();
        }
        // A concurrent normal shutdown can fail and return to Active.
        // Do not wait indefinitely for a writer that can still be reused.
        *released.borrow_and_update()
    }

    /// Identity of the append owner, independent of path reuse or recorder clones.
    pub fn same_writer(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.writer_task, &other.writer_task)
    }

    /// Quiesce this recorder before acquiring rollout-move or maintenance locks.
    /// Bounded admission prevents blocked storage from stranding a delete caller.
    pub async fn pause_for_maintenance(&self) -> std::io::Result<RolloutMaintenanceGuard> {
        self.pause_for_maintenance_inner(false, None).await
    }

    /// Quiesce under the caller's per-thread publication order. Keep a share
    /// until the writer completes rollback, including after caller cancellation.
    /// An outstanding intent owns its exact bytes: do not flush or repair them.
    pub async fn pause_for_maintenance_ordered(
        &self,
        publication_order: Arc<tokio::sync::OwnedMutexGuard<()>>,
        preserve_bytes: bool,
    ) -> std::io::Result<RolloutMaintenanceGuard> {
        self.pause_for_maintenance_inner(preserve_bytes, Some(publication_order))
            .await
    }

    async fn pause_for_maintenance_inner(
        &self,
        preserve_bytes: bool,
        publication_order: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    ) -> std::io::Result<RolloutMaintenanceGuard> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let enqueue_guard = self
                .writer_task
                .acquire_owned_active_gate("pause for maintenance")
                .await?;
            let permit = self.tx.reserve().await.map_err(|_| {
                self.writer_task
                    .writer_task_failure("pause for maintenance")
            })?;
            let (decision, receiver) = oneshot::channel();
            let guard = RolloutMaintenanceGuard {
                decision: Some(decision),
                writer_task: Arc::clone(&self.writer_task),
                _enqueue_guard: enqueue_guard,
                _writer_lease: self.writer_lease(),
            };
            let (ack, ready) = oneshot::channel();
            permit.send(RolloutCmd::Maintenance {
                ack,
                decision: receiver,
                preserve_bytes,
                publication_order,
            });
            ready.await.map_err(|_| {
                self.writer_task
                    .writer_task_failure("pause for maintenance")
            })??;
            Ok(guard)
        })
        .await
        .map_err(|_| {
            IoError::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for rollout maintenance",
            )
        })?
    }

    /// Materialize the rollout file and persist all buffered items.
    ///
    /// This is idempotent. If materialization fails, the recorder keeps all pending items in memory
    /// and a later `persist()` or `flush()` can retry opening and writing the rollout file.
    pub async fn persist(&self) -> std::io::Result<()> {
        let enqueue_guard = self.writer_task.acquire_gate().await?;
        self.writer_task.ensure_active("persist the rollout")?;
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Persist { ack: tx })
            .await
            .map_err(|e| {
                self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed to queue rollout persist: {e}"))
                })
            })?;
        drop(enqueue_guard);
        rx.await.map_err(|e| {
            self.writer_task.terminal_failure().unwrap_or_else(|| {
                IoError::other(format!("failed waiting for rollout persist: {e}"))
            })
        })?
    }

    /// Flush all queued writes and wait until they are committed by the writer task.
    ///
    /// If the first writer attempt fails, the writer drops and reopens the file handle before
    /// retrying. This returns an error only when that retry also fails or the writer task is gone.
    pub async fn flush(&self) -> std::io::Result<()> {
        self.flush_with_durability(/*durable*/ false).await
    }

    /// Like [`Self::flush`], then waits for the rollout bytes to reach stable storage so
    /// they survive an operating-system crash, not only a process crash. Use it at terminal
    /// checkpoints; ordinary flushes stay cheap.
    pub async fn flush_durable(&self) -> std::io::Result<()> {
        self.flush_with_durability(/*durable*/ true).await
    }

    async fn flush_with_durability(&self, durable: bool) -> std::io::Result<()> {
        let requested_at = (durable && codex_protocol::timing::observations::runtime_async_enabled())
            .then(std::time::Instant::now);
        let enqueue_guard = self.writer_task.acquire_gate().await?;
        self.writer_task.ensure_active("flush the rollout")?;
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(RolloutCmd::Flush { ack: tx, durable, requested_at })
            .await
            .map_err(|e| {
                self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed to queue rollout flush: {e}"))
                })
            })?;
        drop(enqueue_guard);
        rx.await.map_err(|e| {
            self.writer_task
                .terminal_failure()
                .unwrap_or_else(|| IoError::other(format!("failed waiting for rollout flush: {e}")))
        })?
    }

    /// Stop without materializing buffered records or deleting already-written data.
    /// A queued discard remains owned by the writer if the caller is cancelled.
    /// Earlier commands may be blocked on storage; do not wait indefinitely for them.
    pub async fn discard(&self) -> std::io::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(30), self.discard_owned())
            .await
            .map_err(|_| {
                IoError::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for rollout discard",
                )
            })?
    }

    /// Await actual terminal settlement from an independently owned lifecycle
    /// task. Its observer may time out, but must not cancel registry cleanup.
    pub async fn discard_owned(&self) -> std::io::Result<()> {
        let enqueue_guard = self.writer_task.acquire_gate().await?;
        if self.writer_task.lifecycle.load(Ordering::Acquire) == WRITER_SHUT_DOWN {
            return Ok(());
        }
        let permit = match self.tx.reserve().await {
            Ok(permit) => permit,
            Err(error) => {
                drop(enqueue_guard);
                self.wait_for_discard_custody_release().await;
                return Err(self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed to reserve rollout discard command: {error}"))
                }));
            }
        };
        if let Err(error) = self.writer_task.begin_shutdown() {
            drop(permit);
            drop(enqueue_guard);
            if self.writer_task.lifecycle.load(Ordering::Acquire) == WRITER_FAILED {
                self.wait_for_discard_custody_release().await;
            }
            return Err(error);
        }
        let (ack, done) = oneshot::channel();
        permit.send(RolloutCmd::Discard { ack });
        drop(enqueue_guard);
        match done.await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.wait_for_discard_custody_release().await;
                Err(self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed waiting for rollout discard: {error}"))
                }))
            }
        }
    }

    async fn wait_for_discard_custody_release(&self) {
        // A published failure or a dropped receiver/reply is not lease release.
        // The writer's actual unwind signals custody release.
        let mut released = self.writer_task.lease_custody_released.subscribe();
        let _ = released.wait_for(|released| *released).await;
    }

    /// Drain pending items before stopping the writer task.
    ///
    /// If draining fails, the writer stays alive so callers can continue retrying flush/shutdown.
    pub async fn shutdown(&self) -> std::io::Result<()> {
        let enqueue_guard = self.writer_task.acquire_gate().await?;
        if self.writer_task.shutdown_confirmed.load(Ordering::Acquire) {
            return Ok(());
        }
        let permit = self.tx.reserve().await.map_err(|e| {
            self.writer_task.terminal_failure().unwrap_or_else(|| {
                IoError::other(format!("failed to reserve rollout shutdown command: {e}"))
            })
        })?;
        self.writer_task.begin_shutdown()?;
        let (tx_done, rx_done) = oneshot::channel();
        permit.send(RolloutCmd::Shutdown { ack: tx_done });
        drop(enqueue_guard);
        rx_done.await.map_err(|e| {
            self.writer_task.terminal_failure().unwrap_or_else(|| {
                IoError::other(format!("failed waiting for rollout shutdown: {e}"))
            })
        })?
    }
}
