//! Durable SessionMeta append and exact-byte replay under the recorder's writer locks.

use std::future::Future;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::SeekFrom;
use std::path::Path;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMetaLine;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;

use super::CapturedRolloutItem;
use super::JsonlWriter;
use super::RolloutLineRef;
use super::is_unrecoverable_rollout_append_error;
use super::open_rollout_for_append_with_replay_inner;
use super::settle_rollout_tail;
use super::sync_rollout_namespace;
use crate::compression;

/// Opaque, versioned custody for a single physical SessionMeta append. Serialize
/// only into the caller's durable private intent store; this contains rollout
/// bytes and deliberately does not implement Debug.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct RolloutAppendCheckpoint {
    version: u8,
    recipient: ThreadId,
    source_session: SessionId,
    rollout_name: String,
    offset: u64,
    preceding_sha256: [u8; 32],
    record_sha256: [u8; 32],
    record: Vec<u8>,
}

#[derive(Debug)]
pub enum DurableRolloutAppendOutcome {
    /// This call appended, including a failed write proven complete in place.
    Appended,
    /// A prior append was found at its checkpoint and synced without rewriting.
    AlreadyPresent,
    /// The intended record is not present and this attempt made no rollout
    /// change, or the current byte owner verified a rollback to the append point.
    Retryable(IoError),
    /// Publication cannot be ruled out, ownership is unproven, or durability
    /// was not confirmed. Keep the intent; never retry with a fresh checkpoint.
    Unknown(IoError),
    /// The input or the initial append point is unsuitable; no record was written.
    Rejected(IoError),
}

/// Append an immutable compatibility SessionMeta record. The caller owns the
/// logical thread lease and serializes these intents with live writer startup
/// and other updates across retries. This routine owns representation and byte
/// locks (also across the callback), not application-level ordering.
///
/// The callback must durably save this checkpoint before returning success.
/// It must not reenter the rollout writer, nor wait for work that needs its
/// locks. Any newly externalized payload is secured first, but no bytes have
/// been appended to the rollout. Dropping the caller does not cancel the owner.
pub async fn append_checkpointed_session_meta<F, Fut>(
    rollout_path: &Path,
    session_meta: SessionMetaLine,
    persist_checkpoint: F,
) -> DurableRolloutAppendOutcome
where
    F: FnOnce(RolloutAppendCheckpoint) -> Fut + Send + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let path = rollout_path.to_path_buf();
    tokio::spawn(async move {
        append_checkpointed_session_meta_owned(&path, session_meta, persist_checkpoint).await
    })
    .await
    .unwrap_or_else(|_| DurableRolloutAppendOutcome::Unknown(IoError::other(
        "rollout append owner did not confirm its result",
    )))
}

/// Query or complete the exact persisted append; never selects an alternate
/// recipient or re-encodes the record. Supply the same immutable SessionMeta
/// from the intent so a collected, unreferenced external body can be restored.
/// Resolve a unique current active/archive target and retain the logical
/// writer/order custody described by append_checkpointed_session_meta.
pub async fn replay_checkpointed_session_meta(
    rollout_path: &Path,
    session_meta: SessionMetaLine,
    checkpoint: RolloutAppendCheckpoint,
) -> DurableRolloutAppendOutcome {
    let path = rollout_path.to_path_buf();
    tokio::spawn(async move {
        replay_checkpointed_session_meta_owned(&path, session_meta, checkpoint).await
    })
    .await
    .unwrap_or_else(|_| DurableRolloutAppendOutcome::Unknown(IoError::other(
        "rollout replay owner did not confirm its result",
    )))
}

const ROLLOUT_APPEND_CHECKPOINT_VERSION: u8 = 1;
const ROLLOUT_APPEND_ANCHOR_BYTES: u64 = 4096;

fn checkpointed_rollout_name(path: &Path) -> Option<String> {
    let plain = compression::plain_rollout_path(path);
    plain.file_name()?.to_str()
        .filter(|name| name.ends_with(".jsonl"))
        .map(str::to_owned)
}

// Opening leaves the tail alone. A persisted checkpoint has first claim on
// interpreting an unterminated tail; settling it could consume the reserved
// position before the exact-byte comparison.
async fn open_checkpointed_rollout(
    path: &Path,
    recipient: (ThreadId, SessionId),
) -> std::io::Result<(JsonlWriter, compression::RolloutWriteLock)> {
    let (_, writer, _, write_lock) =
        open_rollout_for_append_with_replay_inner(path, |_, _| {}, None, None, Some(recipient)).await?;
    let write_lock = write_lock.ok_or_else(|| IoError::other("missing checkpoint byte lock"))?;
    Ok((writer, write_lock))
}

async fn append_checkpointed_session_meta_owned<F, Fut>(
    path: &Path,
    session_meta: SessionMetaLine,
    persist_checkpoint: F,
) -> DurableRolloutAppendOutcome
where
    F: FnOnce(RolloutAppendCheckpoint) -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    use DurableRolloutAppendOutcome::{Rejected, Retryable, Unknown};

    let Some(rollout_name) = checkpointed_rollout_name(path) else {
        return Rejected(IoError::other("invalid rollout recipient path"));
    };
    let recipient = session_meta.meta.id;
    let source_session = session_meta.meta.session_id;
    let (mut writer, write_lock) = match open_checkpointed_rollout(path, (recipient, source_session)).await {
        Ok(owned) => owned,
        Err(error) if matches!(error.kind(), ErrorKind::InvalidData | ErrorKind::Unsupported) => {
            return Rejected(IoError::other("rollout recipient is invalid or ambiguous"));
        }
        Err(_) => return Retryable(IoError::other("could not open rollout append position")),
    };
    // No checkpoint claims this tail: the caller replays a pending one instead.
    let settled_path = writer.path.clone();
    if !matches!(
        tokio::task::spawn_blocking(move || settle_rollout_tail(&settled_path)).await,
        Ok(Ok(_))
    ) {
        return Retryable(IoError::other("could not settle the end of the rollout"));
    }
    let Ok(offset) = writer.file.metadata().await.map(|metadata| metadata.len()) else {
        return Retryable(IoError::other("could not determine rollout append position"));
    };
    let preceding_sha256 = match preceding_rollout_anchor(&mut writer.file, offset).await {
        Ok(Some(anchor)) => anchor,
        Ok(None) => return Rejected(IoError::other("rollout append position is unterminated")),
        Err(_) => return Retryable(IoError::other("could not read preceding rollout anchor")),
    };
    let captured =
        CapturedRolloutItem::new(RolloutItem::SessionMeta(session_meta), OffsetDateTime::now_utc());
    let Ok(record) = writer.encode_rollout_items(&[&captured]).await else {
        return Retryable(IoError::other("could not encode rollout append"));
    };
    if offset.checked_add(record.len() as u64).is_none() {
        return Rejected(IoError::other("rollout checkpoint offset overflow"));
    }
    let checkpoint = RolloutAppendCheckpoint {
        version: ROLLOUT_APPEND_CHECKPOINT_VERSION,
        recipient,
        source_session,
        rollout_name,
        offset,
        preceding_sha256,
        record_sha256: Sha256::digest(&record).into(),
        record,
    };
    if crate::payload_artifact::sync_payload_artifacts(&writer.path).await.is_err() {
        return Retryable(IoError::other("could not secure rollout payload before checkpoint"));
    }
    if persist_checkpoint(checkpoint.clone()).await.is_err() {
        // A failed acknowledgement cannot tell us whether the caller's store
        // committed the checkpoint. No rollout write was attempted.
        return Unknown(IoError::other("could not confirm durable rollout checkpoint"));
    }
    write_checkpointed_record(&mut writer, &checkpoint, &write_lock).await
}

async fn replay_checkpointed_session_meta_owned(
    path: &Path,
    session_meta: SessionMetaLine,
    checkpoint: RolloutAppendCheckpoint,
) -> DurableRolloutAppendOutcome {
    use DurableRolloutAppendOutcome::{AlreadyPresent, Retryable, Unknown};

    let record_sha256: [u8; 32] = Sha256::digest(&checkpoint.record).into();
    if checkpoint.version != ROLLOUT_APPEND_CHECKPOINT_VERSION
        || checkpoint.recipient != session_meta.meta.id
        || checkpoint.source_session != session_meta.meta.session_id
        || checkpointed_rollout_name(path).as_deref() != Some(checkpoint.rollout_name.as_str())
        || record_sha256 != checkpoint.record_sha256
        || !checkpoint.record.strip_suffix(b"\n")
            .is_some_and(|line| !line.is_empty() && !line.contains(&b'\n'))
        || checkpoint.offset.checked_add(checkpoint.record.len() as u64).is_none()
    {
        return Unknown(IoError::other("rollout checkpoint or recipient did not match"));
    }
    let recipient = (checkpoint.recipient, checkpoint.source_session);
    let Ok((mut writer, write_lock)) = open_checkpointed_rollout(path, recipient).await else {
        return Unknown(IoError::other("could not verify checkpoint rollout recipient"));
    };
    let observed = match observe_checkpoint(&mut writer.file, &checkpoint).await {
        Ok(Some(observed)) => observed,
        _ => return Unknown(IoError::other("rollout bytes did not confirm the checkpoint position")),
    };
    if observed == CheckpointPosition::Partial {
        // A matching prefix alone is not a durable ownership witness after
        // releasing the byte lock. In-call recovery remains in write_transaction.
        return Unknown(IoError::other("rollout has an unowned short tail at the checkpoint"));
    }
    if !verify_checkpointed_metadata(&writer.path, &checkpoint, session_meta).await {
        return Unknown(IoError::other("could not verify the checkpoint payload"));
    }
    if crate::payload_artifact::sync_payload_artifacts(&writer.path).await.is_err() {
        return if observed == CheckpointPosition::Eof {
            Retryable(IoError::other("could not secure rollout payload before retry"))
        } else {
            Unknown(IoError::other("could not sync the already published rollout payload"))
        };
    }
    if observed == CheckpointPosition::Present {
        if sync_checkpointed_rollout(&writer, &write_lock).await.is_err() {
            return Unknown(IoError::other("could not sync the already published rollout record"));
        }
        return AlreadyPresent;
    }
    write_checkpointed_record(&mut writer, &checkpoint, &write_lock).await
}

#[derive(PartialEq, Eq)]
enum CheckpointPosition {
    Eof,
    Partial,
    Present,
}

async fn preceding_rollout_anchor(
    file: &mut tokio::fs::File,
    offset: u64,
) -> std::io::Result<Option<[u8; 32]>> {
    let anchor_len = offset.min(ROLLOUT_APPEND_ANCHOR_BYTES);
    let mut anchor = [0u8; ROLLOUT_APPEND_ANCHOR_BYTES as usize];
    let anchor = &mut anchor[..anchor_len as usize];
    file.seek(SeekFrom::Start(offset - anchor_len)).await?;
    file.read_exact(anchor).await?;
    Ok((anchor.last() == Some(&b'\n')).then(|| Sha256::digest(&*anchor).into()))
}

async fn observe_checkpoint(
    file: &mut tokio::fs::File,
    checkpoint: &RolloutAppendCheckpoint,
) -> std::io::Result<Option<CheckpointPosition>> {
    let file_len = file.metadata().await?.len();
    let Some(available) = file_len.checked_sub(checkpoint.offset) else {
        return Ok(None);
    };
    if preceding_rollout_anchor(file, checkpoint.offset).await? != Some(checkpoint.preceding_sha256) {
        return Ok(None);
    }
    if available == 0 {
        return Ok(Some(CheckpointPosition::Eof));
    }
    let read_len = available.min(checkpoint.record.len() as u64) as usize;
    let mut observed = [0u8; 8192];
    for expected in checkpoint.record[..read_len].chunks(observed.len()) {
        let observed = &mut observed[..expected.len()];
        file.read_exact(observed).await?;
        if &*observed != expected {
            return Ok(None);
        }
    }
    Ok(Some(if read_len == checkpoint.record.len() {
        CheckpointPosition::Present
    } else {
        CheckpointPosition::Partial
    }))
}

async fn verify_checkpointed_metadata(
    path: &Path,
    checkpoint: &RolloutAppendCheckpoint,
    session_meta: SessionMetaLine,
) -> bool {
    let path = path.to_path_buf();
    let record = checkpoint.record.clone();
    let recipient = (checkpoint.recipient, checkpoint.source_session);
    tokio::task::spawn_blocking(move || {
        use crate::payload_artifact::HydratedRecord;
        // IDs identify a recipient, not its immutable update. A checkpoint
        // from another intent for the same session must never settle this one.
        let expected = serde_json::to_value(&session_meta)?;
        let record = String::from_utf8(record)?;
        let hydrated = match crate::payload_artifact::hydrate_record(
            &path, record.clone(), true, true, None, &mut None,
        ) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // A not-yet-referenced body may have been reclaimed while the
                // process was down. Recreate from the immutable intent, not
                // SQLite's current Git info, and demand the same reference.
                let reference: Value = serde_json::from_str(&record)?;
                let timestamp = reference["timestamp"].as_str()
                    .ok_or_else(|| IoError::other("invalid checkpoint payload timestamp"))?;
                let item = RolloutItem::SessionMeta(session_meta);
                let line = RolloutLineRef {
                    timestamp: timestamp.to_owned(),
                    format_version: CURRENT_ROLLOUT_FORMAT_VERSION,
                    diagnostic_origin: None,
                    item: &item,
                };
                if crate::payload_artifact::store_value(&path, &item, serde_json::to_value(&line)?)?
                    .as_deref() != Some(record.as_bytes())
                {
                    return Ok(false);
                }
                crate::payload_artifact::hydrate_record(&path, record, true, true, None, &mut None)?
            }
            result => result?,
        };
        let line: RolloutLine = match hydrated {
            HydratedRecord::Text(line) => serde_json::from_str(&line)?,
            HydratedRecord::Parsed(value) => serde_json::from_value(value)?,
        };
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            match line.item {
                RolloutItem::SessionMeta(meta) => {
                    (meta.meta.id, meta.meta.session_id) == recipient
                        && serde_json::to_value(&meta)? == expected
                }
                _ => false,
            },
        )
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false))
}

async fn write_checkpointed_record(
    writer: &mut JsonlWriter,
    checkpoint: &RolloutAppendCheckpoint,
    write_lock: &compression::RolloutWriteLock,
) -> DurableRolloutAppendOutcome {
    use DurableRolloutAppendOutcome::{Appended, Retryable, Unknown};

    match writer.write_transaction(&checkpoint.record, checkpoint.offset).await {
        Ok(_) => match sync_checkpointed_rollout(writer, write_lock).await {
            Ok(()) => Appended,
            Err(_) => Unknown(IoError::other("could not confirm rollout append durability")),
        },
        Err(error) if is_unrecoverable_rollout_append_error(&error) => {
            Unknown(IoError::other("rollout append recovery did not establish ownership"))
        }
        Err(_) => Retryable(IoError::other("rollout append did not commit")),
    }
}

async fn sync_checkpointed_rollout(
    writer: &JsonlWriter,
    _write_lock: &compression::RolloutWriteLock,
) -> std::io::Result<()> {
    writer.file.sync_data().await?;
    let path = writer.path.clone();
    tokio::task::spawn_blocking(move || sync_rollout_namespace(&path))
        .await
        .map_err(IoError::other)?
}
