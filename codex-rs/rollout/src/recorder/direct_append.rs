//! Exact-content receipts for payload-free direct appends. The Windows data
//! handle and ordinary rollout locks must cover both proof and publication.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::Mutex;

use codex_protocol::protocol::RolloutItem;
use time::OffsetDateTime;

use sha2::Digest;
use sha2::Sha256;

use super::InlineRolloutLine;
use super::RolloutAppendRecoveryError;
use super::RolloutLineRef;
use super::RolloutRecordDecoder;
use crate::compression::RolloutWireFormat;
use crate::compression::RolloutWireRow;
use crate::windows_append_file::WindowsAppendCommit;
use crate::windows_append_file::WindowsAppendError;
use crate::windows_append_file::WindowsAppendFile;
use crate::windows_append_file::WindowsAppendFileIdentity;


/// Bounded, process-local optimization only. Failed publication or validation
/// consumes its receipt. The next attempt must start from independently proved
/// bytes, never from the intended result of an interrupted append.
struct Receipt<I> {
    identity: I,
    history: VerifiedInlineHistory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppendDisposition {
    Fallback,
    Appended,
}

const MAX_ROLLOUT_RECEIPTS: usize = 16;

struct AppendReceipts<I>(Mutex<VecDeque<(PathBuf, Receipt<I>)>>);

impl<I> AppendReceipts<I> {
    fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    fn take(&self, path: &Path) -> Option<Receipt<I>> {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = entries.iter().position(|(key, _)| key == path)?;
        entries.remove(index).map(|(_, receipt)| receipt)
    }

    fn put(&self, path: PathBuf, receipt: Receipt<I>) {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_ROLLOUT_RECEIPTS {
            entries.pop_back();
        }
        entries.push_front((path, receipt));
    }
}

/// Bound the speculative encoding even for records that never externalize.
/// Small metadata and ContextReplay use the ordinary inline encoding;
/// publication of larger records belongs to the normal append owner.
fn encode_inline_item(item: &RolloutItem) -> Option<Vec<u8>> {
    let line = RolloutLineRef::new(item, OffsetDateTime::now_utc()).ok()?;
    let mut inline = InlineRolloutLine::default();
    line.write_jsonl(&mut inline).ok()?;
    (!inline.limit_reached).then_some(inline.bytes)
}

static RECEIPTS: LazyLock<AppendReceipts<WindowsAppendFileIdentity>> = LazyLock::new(AppendReceipts::new);

pub(super) fn may_attempt(path: &Path, item: &RolloutItem) -> bool {
    path.is_absolute()
        && path.extension().is_some_and(|extension| extension == "jsonl")
        && (!crate::payload_artifact::is_artifact_candidate(item)
            || matches!(
                item,
                RolloutItem::SessionMeta(_)
                    | RolloutItem::ToolManifest(_)
                    | RolloutItem::ContextReplay { .. }
            ))
}

/// A miss is returned only before issuing a write. An interrupted or
/// unreconciled write must not be retried through ordinary replay.
pub(super) fn try_append(path: &Path, item: &RolloutItem) -> std::io::Result<AppendDisposition> {
    use AppendDisposition::Appended;
    use AppendDisposition::Fallback;

    let Some(bytes) = encode_inline_item(item) else {
        return Ok(Fallback);
    };
    // Match the existing retention, representation and byte-lock order.
    let Ok(_retention) = crate::payload_artifact::lock_publication(path) else {
        return Ok(Fallback);
    };
    let Ok(_append) = crate::compression::lock_rollout_before_append_blocking(path) else {
        return Ok(Fallback);
    };
    let Ok(_write) = crate::compression::lock_rollout_for_write_blocking(path) else {
        return Ok(Fallback);
    };
    let prior = RECEIPTS.take(path);
    // The full owner reconciles duplicate or compressed representations.
    if !plain_only(path) {
        return Ok(Fallback);
    }
    let Ok(mut file) = WindowsAppendFile::open(path) else {
        return Ok(Fallback);
    };
    let identity = file.identity();
    let Ok(metadata) = file.file().metadata() else {
        return Ok(Fallback);
    };
    let len = metadata.len();
    let warm = prior.is_some();
    let (mut history, digest) = match prior {
        Some(receipt) => {
            if receipt.identity != identity {
                return Ok(Fallback);
            }
            let Some(digest) = receipt.history.verify(file.file(), len) else {
                return Ok(Fallback);
            };
            (receipt.history, digest)
        }
        None => {
            let Some(proof) = VerifiedInlineHistory::scan(file.file(), path, len) else {
                return Ok(Fallback);
            };
            proof
        }
    };

    // No detached body has been admitted, so there is no dependency to
    // re-enroll. That proof covers the actual committed suffix as well.
    if history.extend(digest, &bytes).is_none() || !plain_only(path) {
        return Ok(Fallback);
    }
    let _payload_owner = crate::payload_artifact::PayloadSyncOwner::new(path);
    match file.append(len, &bytes) {
        Ok(WindowsAppendCommit::Written) => {
            RECEIPTS.put(path.to_path_buf(), Receipt { identity, history });
            tracing::debug!(warm, prefix_bytes = len, "direct rollout append used exact inline proof");
            Ok(Appended)
        }
        Ok(WindowsAppendCommit::Recovered) => Ok(Appended),
        Err(WindowsAppendError::Unavailable(cause)) => {
            tracing::trace!(%cause, "exact inline append unavailable before commit");
            Ok(Fallback)
        }
        Err(WindowsAppendError::RolledBack(error)) => Err(error),
        Err(WindowsAppendError::Unrecoverable { append_error, recovery_error }) => {
            Err(std::io::Error::other(RolloutAppendRecoveryError {
                path: path.to_path_buf(),
                append_error,
                recovery_error,
            }))
        }
    }
}

fn plain_only(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path.with_extension("jsonl.zst")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

const READ_BUFFER_BYTES: usize = 128 * 1024;
const MAX_WARMABLE_LINE_BYTES: u64 = 1024 * 1024;

struct VerifiedInlineHistory {
    len: u64,
    digest: [u8; 32],
    wire: RolloutWireFormat,
    decoder: RolloutRecordDecoder,
}

impl VerifiedInlineHistory {
    /// This deliberately supports a strict subset of ordinary replay. It does
    /// not interpret payload-looking rows, unterminated tails, damaged records,
    /// or unknown formats. Any such input goes to the ordinary preflight.
    fn scan(mut file: &File, path: &Path, len: u64) -> Option<(Self, Sha256)> {
        file.rewind().ok()?;
        let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
        let mut line = Vec::new();
        let mut digest = Sha256::new();
        let mut seen = 0_u64;
        let mut wire = RolloutWireFormat::default();
        let mut decoder = RolloutRecordDecoder::default();
        loop {
            line.clear();
            let bytes = (&mut reader)
                .take(MAX_WARMABLE_LINE_BYTES + 1)
                .read_until(b'\n', &mut line)
                .ok()?;
            if bytes == 0 {
                break;
            }
            seen = seen.checked_add(bytes as u64)?;
            if seen > len || bytes as u64 > MAX_WARMABLE_LINE_BYTES {
                return None;
            }
            Self::observe_inline_line(&mut wire, &mut decoder, &line)?;
            digest.update(&line);
        }
        if seen != len {
            return None;
        }
        decoder.finish(path).ok()?;
        Some((
            Self {
                len,
                digest: digest.clone().finalize().into(),
                wire,
                decoder,
            },
            digest,
        ))
    }

    /// Reread the actual prefix under Windows write/delete exclusion. This
    /// saves JSON parsing and hydration work, not historical byte reads, and
    /// uses neither timestamps nor a journal that can miss mapped writes.
    fn verify(&self, mut file: &File, len: u64) -> Option<Sha256> {
        if len != self.len {
            return None;
        }
        file.rewind().ok()?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0_u8; READ_BUFFER_BYTES];
        let mut remaining = len;
        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..count]).ok()?;
            digest.update(&buffer[..count]);
            remaining -= count as u64;
        }
        if file.read(&mut buffer[..1]).ok()? != 0 {
            return None;
        }
        let seen: [u8; 32] = digest.clone().finalize().into();
        (seen == self.digest).then_some(digest)
    }

    fn observe_inline_line(
        wire: &mut RolloutWireFormat,
        decoder: &mut RolloutRecordDecoder,
        line: &[u8],
    ) -> Option<()> {
        let text = std::str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
        let text = text.strip_suffix('\r').unwrap_or(text);
        let row = wire.observe_history_line(text).ok()?;
        if row == RolloutWireRow::DetachedMarker
            || crate::payload_artifact::may_be_reference(text)
        {
            return None;
        }
        if !text.trim().is_empty() {
            decoder.decode(text, true).ok()?;
            if decoder.parse_errors() != 0 {
                return None;
            }
        }
        Some(())
    }

    fn extend(&mut self, mut digest: Sha256, line: &[u8]) -> Option<()> {
        if line.len() as u64 > MAX_WARMABLE_LINE_BYTES
            || line.strip_suffix(b"\n")?.contains(&b'\n')
        {
            return None;
        }
        Self::observe_inline_line(&mut self.wire, &mut self.decoder, line)?;
        self.len = self.len.checked_add(line.len() as u64)?;
        digest.update(line);
        self.digest = digest.finalize().into();
        Some(())
    }
}
