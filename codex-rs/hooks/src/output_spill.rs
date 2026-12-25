//! Keeping or spilling hook output, and writing the spilled file.

mod retention;
mod spool_directory;

use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::items::HookPromptFragment;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::approx_token_count;
use tracing::warn;
use uuid::Uuid;
use retention::remove_spill_file;
use retention::schedule_prune;
use spool_directory::ensure_spool_directory;
use spool_directory::prepare_spool;
use spool_directory::retry_if_missing;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const HOOK_OUTPUT_TOKEN_LIMIT: usize = 2_500;
const OMITTED_HOOK_INSTRUCTIONS: &str = "Hook instructions omitted in full because they exceed the inline budget; no partial instructions were admitted. Recover the full source before acting on it.";

/// Check a whole hook fragment before any host-specific framing or turn budget.
pub fn hook_output_fits_inline(text: &str) -> bool {
    approx_token_count(text) <= HOOK_OUTPUT_TOKEN_LIMIT
}

/// Retain the original serialized hook completion in the same per-user,
/// thread-scoped spool as omitted standalone hook instructions.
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

#[derive(Clone)]
pub(crate) struct HookOutputSpiller;

impl HookOutputSpiller {
    pub(crate) fn new() -> Self {
        Self
    }

    /// Replaces oversized text only after storing the entire fragment under
    /// the user's home/profile directory. The original is returned verbatim
    /// if storage fails: completeness wins over the standalone inline budget.
    pub(crate) async fn maybe_spill_text(&self, thread_id: ThreadId, mut text: String) -> String {
        self.spill_oversized(thread_id, std::slice::from_mut(&mut text), |text| text)
            .await;
        text
    }

    pub(crate) async fn maybe_spill_texts(
        &self,
        thread_id: ThreadId,
        mut texts: Vec<String>,
    ) -> Vec<String> {
        self.spill_oversized(thread_id, &mut texts, |text| text)
            .await;
        texts
    }

    pub(crate) async fn maybe_spill_prompt_fragments(
        &self,
        thread_id: ThreadId,
        mut fragments: Vec<HookPromptFragment>,
    ) -> Vec<HookPromptFragment> {
        self.spill_oversized(thread_id, &mut fragments, |fragment| &mut fragment.text)
            .await;
        fragments
    }

    async fn spill_oversized<T: Send>(
        &self,
        thread_id: ThreadId,
        items: &mut [T],
        text_of: fn(&mut T) -> &mut String,
    ) {
        let mut spool = None;
        // Avoid carrying closure-backed iterator adapters across awaits.
        for item in items {
            let text = text_of(item);
            if hook_output_fits_inline(text) {
                continue;
            }
            let (_, thread_dir) = match spool {
                Some(ref paths) => paths,
                None => {
                    let Ok(paths) = prepare_spool(thread_id).await else {
                        return;
                    };
                    spool.insert(paths)
                }
            };
            // Retain ownership of the original even if the blocking task fails.
            let original = Arc::new(std::mem::take(text));
            let payload = Arc::clone(&original);
            let path = write_output(thread_id, thread_dir, move |dir| {
                write_spill(dir, payload.as_bytes())
            })
            .await;
            *text = match path {
                Ok(path) => format!(
                    "{OMITTED_HOOK_INSTRUCTIONS}\n\nFull hook output saved to: {}\n                     Temporary recovery: quota cleanup may remove this file after one hour, and                      age cleanup may remove it after seven days. If it is gone, ask the hook                      owner for the full instructions instead of acting on the omission.",
                    path.display()
                ),
                Err(_) => Arc::unwrap_or_clone(original),
            };
        }

        if let Some((root, _)) = spool {
            // Queue best-effort maintenance only after delivery has finished its
            // filesystem work. Neither the pass nor its cross-process lock is
            // awaited by a writer.
            schedule_prune(root);
        }
    }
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
            warn!(operation = "write", path = %thread_dir.display(), %thread_id, %error, "hook spill failed");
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
