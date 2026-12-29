//! Owns the complete set of physical rollout copies for given threads.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use uuid::Uuid;

use super::file_name::rollout_filename_uuid;
use super::header_identity::read_session_meta_line;
use super::super::ARCHIVED_SESSIONS_SUBDIR;
use super::super::SESSIONS_SUBDIR;
use super::super::compression;

/// One bounded directory inventory for a set of thread IDs. Header validation
/// remains per-ID so callers can preserve their existing database/error order.
#[derive(Debug)]
pub struct ThreadRolloutInventory {
    paths: HashMap<ThreadId, Vec<PathBuf>>,
    enumeration_error: Option<std::sync::Arc<io::Error>>,
}

impl ThreadRolloutInventory {
    pub async fn scan(home: &Path, thread_ids: &[ThreadId]) -> Self {
        let mut visited = 0;
        Self::scan_roots(
            vec![home.join(SESSIONS_SUBDIR), home.join(ARCHIVED_SESSIONS_SUBDIR)],
            thread_ids,
            &mut visited,
        )
        .await
    }

    async fn scan_roots(
        mut stack: Vec<PathBuf>,
        thread_ids: &[ThreadId],
        visited: &mut usize,
    ) -> Self {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let requested: HashMap<_, _> = thread_ids.iter().copied()
            .filter_map(|id| Uuid::parse_str(&id.to_string()).ok().map(|uuid| (uuid, id)))
            .collect();
        let mut inventory = Self { paths: HashMap::new(), enumeration_error: None };
        if requested.is_empty() { return inventory; }
        let result = async {
            while let Some(directory) = stack.pop() {
                let mut entries = match tokio::fs::read_dir(directory).await {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                while let Some(entry) = entries.next_entry().await? {
                    *visited += 1;
                    if *visited > 1_000_000 {
                        return Err(io::Error::other(
                            "rollout enumeration limit exceeded; no mutation performed",
                        ));
                    }
                    let kind = entry.file_type().await?;
                    // Preserve physical siblings for absence decisions. A plain
                    // file with a different header must not hide a compressed
                    // history, nor may a directory silently mask either file.
                    let name = entry.file_name();
                    if let Some(id) = name.to_str()
                        .and_then(compression::parse_rollout_file_name)
                        .and_then(rollout_filename_uuid)
                        .and_then(|uuid| requested.get(&uuid).copied())
                    {
                        inventory.paths.entry(id).or_default().push(entry.path());
                    }
                    if kind.is_dir() {
                        stack.push(entry.path());
                    }
                }
            }
            Ok::<_, io::Error>(())
        }.await;
        // An earlier matching header error must still precede a later scan
        // error. Keep the traversed prefix and report the latter after those
        // headers, exactly where a first per-ID traversal would encounter it.
        inventory.enumeration_error = result.err().map(std::sync::Arc::new);
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "rollout_inventory",
                elapsed_us = started.elapsed().as_micros() as u64, visited_entries = *visited,
                requested_ids = requested.len(), matched_ids = inventory.paths.len(),
                complete = inventory.enumeration_error.is_none());
        }
        inventory
    }

    /// Whether the inventory can establish absence, rather than only presence.
    pub fn is_complete(&self) -> bool {
        self.enumeration_error.is_none()
    }

    /// Every file named for this thread, whether or not its records can be read.
    pub(crate) fn named_paths(&self, thread_id: ThreadId) -> &[PathBuf] {
        self.paths.get(&thread_id).map_or(&[], Vec::as_slice)
    }

    /// Consume one requested ID in the caller's original first-seen order.
    pub async fn take_paths(&mut self, thread_id: ThreadId) -> io::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for path in self.paths.remove(&thread_id).unwrap_or_default() {
            let plain = compression::plain_rollout_path(&path);
            // Compression or materialization can retire the enumerated spelling
            // before we take physical locks. Require a surviving ordinary file
            // and the same owner; disappearance alone never proves absence.
            match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => return Err(io::Error::other("non-regular rollout candidate; absence uncertain")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let current = compression::try_existing_rollout_path(&plain)
                        .await?
                        .ok_or(error)?;
                    if !tokio::fs::symlink_metadata(&current).await?.is_file()
                        || read_session_meta_line(&current).await?.meta.id != thread_id
                    {
                        return Err(io::Error::other("rollout ownership changed during inventory"));
                    }
                    paths.push(current);
                    continue;
                }
                Err(error) => return Err(error),
            }
            if path != plain && tokio::fs::try_exists(&plain).await? {
                // As in normal discovery, the plain copy wins. If its header
                // disagrees we cannot establish who owns the hidden sibling.
                if read_session_meta_line(&plain).await?.meta.id != thread_id {
                    return Err(io::Error::other("ambiguous rollout sibling ownership"));
                }
                paths.push(plain);
            } else if read_session_meta_line(&path).await?.meta.id == thread_id {
                paths.push(path);
            }
        }
        if let Some(error) = &self.enumeration_error {
            return Err(io::Error::new(error.kind(), std::sync::Arc::clone(error)));
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// Locate every physical rollout copy for one thread, retaining header checks.
pub async fn find_thread_rollout_paths(
    home: &Path,
    thread_id: ThreadId,
) -> io::Result<Vec<PathBuf>> {
    let mut inventory = ThreadRolloutInventory::scan(home, &[thread_id]).await;
    inventory.take_paths(thread_id).await
}
