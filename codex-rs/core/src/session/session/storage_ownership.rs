//! Owns the exclusive on-disk lease of a live thread.

use super::super::*;

pub(in crate::session) struct SessionStorageOwnership {
    _ledger: codex_file_system::AtomicWriteLock,
    _artifacts: Arc<std::fs::File>,
}

/// A session that closes gives its lease back after its last write, and closing and opening a chat or
/// restarting the app falls into that moment.
const CLOSING_OWNER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
const OPEN_ELSEWHERE: &str = "this chat is still open in another KD4 process; close it there first";

pub(super) async fn acquire_session_storage_ownership(
    home: &std::path::Path,
    thread_id: ThreadId,
) -> std::io::Result<Arc<SessionStorageOwnership>> {
    let artifacts = crate::tools::command_output_artifact::acquire_artifact_residency(
        home,
        &thread_id.to_string(),
    )
    .await?;
    if tokio::fs::try_exists(
        home.join("tool-history")
            .join(format!("{thread_id}.retired")),
    )
    .await?
    {
        return Err(std::io::Error::other(
            "thread storage was permanently retired",
        ));
    }
    // Separate lifecycle ownership from the short checkpoint transaction lock.
    let owner_path = home.join("tool-history").join(format!("{thread_id}.owner"));
    let ledger = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + CLOSING_OWNER_WAIT;
        loop {
            if let Some(lock) = codex_file_system::try_acquire_atomic_write_lock(&owner_path)? {
                return Ok(lock);
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, OPEN_ELSEWHERE));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(Arc::new(SessionStorageOwnership {
        _ledger: ledger,
        _artifacts: artifacts,
    }))
}
