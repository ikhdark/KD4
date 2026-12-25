//! Bound snapshot-only candidate work and propagate cancellation to blocking jobs.
use std::sync::Arc;

use codex_utils_path_uri::PathUri;

use crate::ApplyPatchError;
use crate::UpdateFileChunk;
use crate::check_patch_cancelled;
use crate::parser;
use crate::json_edit;

async fn patch_cancellation(is_cancelled: &(dyn Fn() -> bool + Sync)) -> ApplyPatchError {
    loop {
        if let Err(error) = check_patch_cancelled(is_cancelled) {
            return error;
        }
        // Also works for embedders that don't enable Tokio's time driver.
        async_io::Timer::after(std::time::Duration::from_millis(10)).await;
    }
}

/// Derive and check candidates off the async executor when input work is
/// large. The blocking job owns only snapshots and edit data; filesystem
/// checks, publication, rollback, and receipts remain with its caller.
pub(super) async fn run_patch_text_work<T, F>(
    path: &PathUri,
    original_contents: Arc<str>,
    chunks: &[UpdateFileChunk],
    extra_source_bytes: usize,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    work: F,
) -> Result<T, ApplyPatchError>
where
    T: Send + 'static,
    F: FnOnce(&PathUri, Arc<str>, &[UpdateFileChunk], &(dyn Fn() -> bool + Sync))
        -> Result<T, ApplyPatchError> + Send + 'static,
{
    const OFFLOAD_BYTES: usize = 256 * 1024;
    const OFFLOAD_MATCH_WORK: usize = 1024 * 1024;
    static TEXT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

    check_patch_cancelled(is_cancelled)?;
    let mut bytes = original_contents.len().saturating_add(extra_source_bytes);
    let large = bytes >= OFFLOAD_BYTES
        || chunks.iter().any(|chunk| {
            // These operations can amplify small inputs into large outputs.
            if json_edit::is_json_chunk(chunk)
                || chunk
                    .change_context
                    .as_deref()
                    .is_some_and(|context| parser::form_arguments(context, parser::COUNTED_REPLACE_FORM).is_some())
            {
                return true;
            }
            bytes = bytes
                .saturating_add(1)
                .saturating_add(chunk.change_context.as_ref().map_or(0, String::len));
            bytes >= OFFLOAD_BYTES
                || chunk.old_lines.iter().chain(&chunk.new_lines).any(|line| {
                    // Count empty lines too, since matching still visits them.
                    bytes = bytes.saturating_add(line.len()).saturating_add(1);
                    bytes >= OFFLOAD_BYTES
                })
        });
    let estimated_work = if large {
        0
    } else {
        chunks.iter().fold(0_usize, |work, chunk| {
            work.saturating_add(estimated_chunk_work(original_contents.len(), chunk))
        })
    };
    if !large && estimated_work < OFFLOAD_MATCH_WORK {
        return work(path, original_contents, chunks, is_cancelled);
    }

    let permit = match TEXT_SLOTS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => tokio::select! {
            biased;
            error = patch_cancellation(is_cancelled) => return Err(error),
            result = TEXT_SLOTS.acquire() => result.map_err(|error| {
                ApplyPatchError::ComputeReplacements(format!("patch text worker unavailable: {error}"))
            })?,
        },
    };
    check_patch_cancelled(is_cancelled)?;
    let path = path.clone();
    let chunks = chunks.to_vec();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _cancel_on_drop = CancelPatchWorker(Arc::clone(&cancelled));
    let mut job = tokio::task::spawn_blocking(move || {
        // Keep the permit until the read-only CPU work ends.
        let _permit = permit;
        let is_cancelled = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        check_patch_cancelled(&is_cancelled)?;
        work(&path, original_contents, &chunks, &is_cancelled)
    });
    let result = tokio::select! {
        biased;
        error = patch_cancellation(is_cancelled) => {
            // Queued blocking jobs can be aborted. A running job owns only
            // snapshots; it cannot mutate the filesystem after leases release.
            job.abort();
            return Err(error);
        }
        result = &mut job => result,
    };
    result.map_err(|error| {
        ApplyPatchError::ComputeReplacements(format!("patch text worker failed: {error}"))
    })?
}

struct CancelPatchWorker(Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelPatchWorker {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn estimated_chunk_work(source_bytes: usize, chunk: &UpdateFileChunk) -> usize {
    // Source bytes bound line starts and the trimming cost of one complete
    // scan. Pattern length, retries across tiers and candidate trials can
    // multiply it even when the patch itself fits the inline byte budget.
    let pattern_lines = chunk.old_lines.len().saturating_add(usize::from(chunk.change_context.is_some()));
    source_bytes.max(1)
        .saturating_mul(pattern_lines.max(1))
        .saturating_mul(4)
}
