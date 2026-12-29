//! Stable logical writer ownership, independent of active/archive file paths.
//!
//! Every executable that changes a shared storage home must take part in this
//! lifetime lease and in representation ownership. One that does not may read
//! the home, but must be stopped before another writes it: no marker, idle-turn
//! scan or momentarily free physical lock can prevent it from publishing later.
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// Nonblocking OS lease. Lock files are never removed: unlinking an open lock
/// would permit a second inode to represent the same logical conversation.
pub async fn acquire_thread_writer(
    home: &Path,
    id: codex_protocol::ThreadId,
) -> io::Result<Arc<File>> {
    let path = home.join("thread-writer-locks").join(format!("{id}.lock"));
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| io::Error::other("missing lease parent"))?,
        )?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(Arc::new(file))
    })
    .await
    .map_err(io::Error::other)?
}

