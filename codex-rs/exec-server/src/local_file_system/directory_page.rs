use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_utils_path_uri::PathUri;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;
use tokio::io;
use tokio_util::sync::CancellationToken;

use super::check_file_system_cancelled;
use super::directory_entry;
use super::directory_entry_metadata;
use super::run_cancellable_file_system_task;
use crate::ExecutorFileSystemFuture;

pub(super) fn read_directory_page(
    path: &PathUri,
    options: ReadDirectoryPageOptions,
) -> ExecutorFileSystemFuture<'_, ReadDirectoryPage> {
    Box::pin(async move {
        options.validate()?;
        let binding = directory_page_cursor_binding(path);
        let after = options
            .cursor
            .as_deref()
            .map(|cursor| decode_directory_page_cursor(cursor, &binding))
            .transpose()?;
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            read_directory_page_sync(
                path.as_path(),
                options.limit as usize,
                after.as_deref(),
                &binding,
                &cancel,
            )
        })
        .await
    })
}

// Bound the shortlist and the resulting wire response independently. Native
// basenames are much smaller on supported filesystems, which leaves room for
// the cursor's path and instance binding in its separate encoded-size cap.
const MAX_PAGE_NAME_BYTES: usize = 4096;
const MAX_PAGE_TOTAL_NAME_BYTES: usize = 1024 * 1024;

fn directory_page_cursor_binding(path: &PathUri) -> [u8; 32] {
    use sha2::Digest as _;

    static INSTANCE: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);
    let mut hash = sha2::Sha256::new();
    hash.update(INSTANCE.as_bytes());
    hash.update(path.as_str().as_bytes());
    hash.finalize().into()
}

fn decode_directory_page_cursor(cursor: &str, binding: &[u8; 32]) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid directory page cursor");
    let token = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let name = token.strip_prefix(binding.as_slice()).ok_or_else(invalid)?;
    if name.is_empty() || name.len() > MAX_PAGE_NAME_BYTES {
        return Err(invalid());
    }
    // The name is only a lexicographic lower bound; it is never joined to a path.
    String::from_utf8(name.to_vec()).map_err(|_| invalid())
}

fn encode_directory_page_cursor(binding: &[u8; 32], name: &str) -> String {
    let mut token = Vec::with_capacity(binding.len() + name.len());
    token.extend_from_slice(binding);
    token.extend_from_slice(name.as_bytes());
    URL_SAFE_NO_PAD.encode(token)
}

fn read_directory_page_sync(
    path: &Path,
    limit: usize,
    after: Option<&str>,
    binding: &[u8; 32],
    cancel: &CancellationToken,
) -> io::Result<ReadDirectoryPage> {
    check_file_system_cancelled(cancel)?;
    // Native enumeration order is unspecified. Rescan without a held directory
    // snapshot, retaining only the smallest limit + 1 names after the cursor.
    // Classify only emitted candidates, not the entire directory on each page.
    let mut candidates = BTreeMap::<String, std::fs::DirEntry>::new();
    for entry in std::fs::read_dir(path)? {
        check_file_system_cancelled(cancel)?;
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            // An unrepresentable filename has no wire entry or cursor position.
            continue;
        };
        if after.is_some_and(|after| name.as_str() <= after) {
            continue;
        }
        if name.len() > MAX_PAGE_NAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory entry name exceeds the page name limit",
            ));
        }
        if candidates.len() > limit
            && candidates
                .last_key_value()
                .is_some_and(|(last, _)| name.as_str() >= last.as_str())
        {
            continue;
        }
        let _ = candidates.insert(name, entry);
        if candidates.len() > limit + 1 {
            let _ = candidates.pop_last();
        }
    }

    let mut has_more = candidates.len() > limit;
    let mut entries = Vec::with_capacity(candidates.len().min(limit));
    let mut last_name = None;
    let mut bytes = 0;
    for (name, entry) in candidates.into_iter().take(limit) {
        check_file_system_cancelled(cancel)?;
        if bytes + name.len() > MAX_PAGE_TOTAL_NAME_BYTES {
            has_more = true;
            break;
        }
        bytes += name.len();
        let (is_symlink, metadata) = directory_entry_metadata(&entry, true);
        if let Some(entry) = directory_entry(name.clone().into(), metadata.as_ref().ok(), is_symlink, metadata.as_ref().err())? {
            entries.push(entry);
        }
        last_name = Some(name);
    }
    Ok(ReadDirectoryPage {
        entries,
        next_cursor: last_name
            .filter(|_| has_more)
            .map(|name| encode_directory_page_cursor(binding, &name)),
    })
}
