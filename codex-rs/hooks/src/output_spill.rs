//! Owns the hook output spool: when output is too large to go inline, and writing it to a file.

mod retention;
mod spool_directory;

use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::approx_token_count;
use tracing::warn;
use uuid::Uuid;
use retention::remove_spill_file;
use retention::schedule_prune;
use spool_directory::ensure_spool_directory;
use spool_directory::prepare_spool;
use spool_directory::retry_if_missing;

const SPILL_FAILED: &str = "hook spill failed";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const HOOK_OUTPUT_TOKEN_LIMIT: usize = 2_500;

/// Check a whole hook fragment before any host-specific framing or turn budget.
pub fn hook_output_fits_inline(text: &str) -> bool {
    approx_token_count(text) <= HOOK_OUTPUT_TOKEN_LIMIT
}

/// Retain the original serialized hook completion in the per-user,
/// thread-scoped spool.
pub async fn retain_hook_completion_output(
    thread_id: ThreadId,
    output: &[u8],
) -> io::Result<AbsolutePathBuf> {
    let (root, thread_dir) = prepare_spool(thread_id).await?;
    let output = output.to_vec();
    let path = write_output(thread_id, &thread_dir, move |dir| write_spill(dir, &output)).await;
    schedule_prune(root);
    AbsolutePathBuf::from_absolute_path_checked(path?)
}

async fn write_output(
    thread_id: ThreadId,
    thread_dir: &Path,
    write: impl FnOnce(&Path) -> io::Result<PathBuf> + Send + 'static,
) -> io::Result<PathBuf> {
    let directory = thread_dir.to_path_buf();
    tokio::task::spawn_blocking(move || write(&directory))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .inspect_err(|error| {
            warn!(operation = "write", path = %thread_dir.display(), %thread_id, %error, "{SPILL_FAILED}");
        })
}

fn write_spill(thread_dir: &Path, output: &[u8]) -> io::Result<PathBuf> {
    let path = thread_dir.join(format!("{}.txt", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }
    let mut file = match options.open(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Cross-process pruning can atomically remove only an empty
            // directory. Recreate it if that raced with opening the first file.
            retry_if_missing(|| ensure_spool_directory(thread_dir))?;
            options.open(&path)?
        }
        result => result?,
    };
    if let Err(error) = file.write_all(output) {
        drop(file);
        remove_spill_file(&path);
        return Err(error);
    }
    Ok(path)
}
