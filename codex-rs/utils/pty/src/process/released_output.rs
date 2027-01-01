//! Owns how long output may keep draining after a process releases its handles.

use std::sync::Mutex as StdMutex;

use tokio::task::AbortHandle;
use tokio::task::JoinHandle;

use crate::win::conpty::ConPtyTerminal;

/// Bounds native output drain after root exit, including inherited write handles
/// and a consumer that stops reading. An aborted producer leaves capture incomplete.
pub(crate) const RELEASED_OUTPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Releases PTY handles without blocking the async executor.
pub(crate) fn release_pty_handles(pty_handles: &StdMutex<Option<ConPtyTerminal>>) {
    let handles = pty_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        // ClosePseudoConsole can wait for output to drain. Leave the async
        // executor free to run the reader (or complete its cancellation).
        if let Some(handles) = handles {
            runtime.spawn_blocking(move || drop(handles));
        }
        return;
    }
    drop(handles);
}

/// Keep the authoritative native reader through EOF or an explicit bounded
/// cutoff. Its producer receipt, not channel closure, certifies complete capture.
pub(super) fn drain_released_pty_reader(reader: JoinHandle<()>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        reader.abort();
        return;
    };
    let abort = reader.abort_handle();
    runtime.spawn(async move {
        if tokio::time::timeout(RELEASED_OUTPUT_DRAIN_TIMEOUT, reader)
            .await
            .is_err()
        {
            abort.abort();
        }
    });
}

/// Reader custody is independent of the Windows job's process accounting:
/// a tracked descendant may produce the last pipe bytes after the root exits,
/// and a live descendant need not hold an output handle at all. Let the readers
/// observe actual EOF within the existing native drain bound. The caller
/// separately retains job control when descendants may still be alive.
pub(super) fn drain_released_pipe_readers(reader: JoinHandle<()>, streams: Vec<AbortHandle>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        reader.abort();
        streams.iter().for_each(AbortHandle::abort);
        return;
    };
    let deadline = tokio::time::Instant::now() + RELEASED_OUTPUT_DRAIN_TIMEOUT;
    let abort = reader.abort_handle();
    runtime.spawn(async move {
        if tokio::time::timeout_at(deadline, reader).await.is_err() {
            abort.abort();
        }
        // Keep the same drain deadline for any unfinished sibling stream.
        if streams.iter().any(|stream| !stream.is_finished()) {
            tokio::time::sleep_until(deadline).await;
            streams.iter().for_each(AbortHandle::abort);
        }
    });
}
