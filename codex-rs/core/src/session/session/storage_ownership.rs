//! Owns the exclusive on-disk lease of a live thread.

use super::super::*;

pub(in crate::session) struct SessionStorageOwnership {
    _ledger: codex_file_system::AtomicWriteLock,
    _artifacts: Arc<std::fs::File>,
}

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
        codex_file_system::try_acquire_atomic_write_lock(&owner_path)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "completed-tool history has another live owner; retry after it closes",
            )
        })
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(Arc::new(SessionStorageOwnership {
        _ledger: ledger,
        _artifacts: artifacts,
    }))
}
