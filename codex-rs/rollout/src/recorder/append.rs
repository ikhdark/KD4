use std::fs;
use std::fs::File;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;

use crate::compression;
#[cfg(windows)]
use super::direct_append;

use super::AppendWriterTiming;
use super::CapturedRolloutItem;
use super::JsonlWriter;
use super::RolloutAppendRecoveryError;
use super::RolloutRecorder;

pub(super) struct LockedRolloutFile {
    path: PathBuf,
    file: File,
    payload_sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
    append_lock: compression::RolloutAppendLock,
    payload_retention: std::fs::File,
}

impl LockedRolloutFile {
    pub(super) fn into_jsonl_writer(self) -> JsonlWriter {
        JsonlWriter {
            path: self.path,
            file: tokio::fs::File::from_std(self.file),
            settled_end: None,
            synced_end: None,
            index_checkpoint: None,
            _payload_sync_owner: self.payload_sync_owner,
            _append_lock: Arc::new(self.append_lock),
            _payload_retention: Arc::new(self.payload_retention),
        }
    }
}

pub(super) fn open_log_file(path: &Path) -> std::io::Result<LockedRolloutFile> {
    open_log_file_with_options(path, /*create*/ true, /*repair_tail*/ true)
        .map(|(_, file)| file)
}

pub(super) fn open_log_file_with_options(
    path: &Path,
    create: bool,
    repair_tail: bool,
) -> std::io::Result<(PathBuf, LockedRolloutFile)> {
    let payload_retention = crate::payload_artifact::lock_publication(path)?;
    let (path, append_lock, _write_lock) = compression::lock_rollout_for_append_blocking(path)?;
    let Some(parent) = path.parent() else {
        return Err(IoError::other(format!(
            "rollout path has no parent: {}",
            path.display()
        )));
    };
    fs::create_dir_all(parent)?;

    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(create);

    let mut file = options.open(&path)?;

    if repair_tail {
        let _ = ensure_rollout_is_newline_terminated(&mut file)?;
    }
    let locked_file = LockedRolloutFile {
        path: path.clone(),
        file,
        payload_sync_owner: crate::payload_artifact::PayloadSyncOwner::new(&path),
        append_lock,
        payload_retention,
    };
    Ok((path, locked_file))
}

/// Append one already-filtered rollout item to an existing rollout JSONL file.
///
/// This is for metadata updates to unloaded threads. Live sessions should use
/// `RolloutRecorder::record_canonical_items` so rollout writes remain ordered
/// with the rest of the session stream.
pub async fn append_rollout_item_to_path(
    rollout_path: &Path,
    item: &RolloutItem,
) -> std::io::Result<()> {
    let rollout_path = rollout_path.to_path_buf();
    let item = item.clone();
    // The task, not the cancellable caller, owns the append locks and any
    // partial-write reconciliation until all filesystem work has settled.
    tokio::spawn(async move {
        #[cfg(windows)]
        let item = if direct_append::may_attempt(&rollout_path, &item) {
            let result = tokio::task::spawn_blocking({
                let rollout_path = rollout_path.clone();
                move || {
                    let result = direct_append::try_append(&rollout_path, &item);
                    (result, item)
                }
            })
            .await
            .map_err(IoError::other)?;
            if result.0? == direct_append::AppendDisposition::Appended {
                return Ok(());
            }
            result.1
        } else {
            item
        };
        let (_rollout_path, mut writer) = open_rollout_for_append(&rollout_path).await?;
        writer.write_rollout_item(&item).await
    })
    .await
    .map_err(IoError::other)?
}

pub(super) async fn open_rollout_for_append(path: &Path) -> std::io::Result<(PathBuf, JsonlWriter)> {
    let (path, writer, _) = open_rollout_for_append_with_replay(path, None, |_, _| {}).await?;
    Ok((path, writer))
}

type AppendReplayIntegrity = (Option<ThreadId>, usize, usize, usize);

pub(super) async fn open_rollout_for_append_with_replay<F>(
    path: &Path,
    expected_thread: Option<ThreadId>,
    visit: F,
) -> std::io::Result<(PathBuf, JsonlWriter, Option<AppendReplayIntegrity>)>
where
    F: FnMut(RolloutItem, usize),
{
    use codex_protocol::timing::observations;

    let started = observations::prepare_runtime_async_lane().then(Instant::now);
    let mut timing = started.map(|_| AppendWriterTiming::default());
    let result = open_rollout_for_append_with_replay_inner(path, visit, timing.as_mut(), expected_thread, None)
        .await
        .map(|(path, writer, integrity, _)| (path, writer, integrity));
    if let (Some(started), Some(timing)) = (started, timing) {
        let total_ns = started.elapsed().as_nanos();
        let integrity = result.as_ref().ok().and_then(|(_, _, integrity)| *integrity);
        let thread_id = integrity.and_then(|(id, ..)| id).map(|id| id.to_string());
        let store_id = crate::diagnostic_revision::store_id(path);
        // This receipt is queue admission only. The journal writer owns disk I/O.
        let _ = observations::enqueue_runtime(
            "rollout_writer_open_summary",
            thread_id.as_deref().unwrap_or_default(),
            "",
            &store_id,
            serde_json::json!({
                "outcome": if result.is_ok() { "ok" } else { "error" },
                "total_ns": total_ns,
                "parse_errors": integrity.map(|(_, errors, ..)| errors),
                "partial_tail": integrity.map(|(_, _, partial, _)| partial),
                "unresolved_payloads": integrity.map(|(_, _, _, unresolved)| unresolved),
                "lock_ns": timing.lock.as_nanos(),
                "preflight_ns": timing.preflight.as_nanos(),
                "payload_candidates": timing.payload.candidates,
                "payload_bytes_read": timing.payload.bytes_read,
                "payload_read_ns": timing.payload.read.as_nanos(),
                "payload_sha256_ns": timing.payload.sha256.as_nanos(),
                "payload_parse_ns": timing.payload.parse.as_nanos(),
                "plain_replay_projected": timing.payload.plain_replay_projected,
                "replay_size_checked": timing.payload.replay_size_checked,
                "payload_enroll_ns": timing.payload.enroll.as_nanos(),
                "payload_envelope_ns": timing.payload.envelope.as_nanos(),
                "canonical_decode_ns": timing.decode.as_nanos(),
                "replay_discard_ns": timing.replay_discard.as_nanos(),
                "writer_materialize_ns": timing.writer_materialize.as_nanos(),
            }),
        );
    }
    result
}

pub(super) async fn open_rollout_for_append_with_replay_inner<F>(
    path: &Path,
    mut visit: F,
    mut timing: Option<&mut AppendWriterTiming>,
    expected_thread: Option<ThreadId>,
    checkpoint_recipient: Option<(ThreadId, SessionId)>,
) -> std::io::Result<(
    PathBuf,
    JsonlWriter,
    Option<AppendReplayIntegrity>,
    Option<compression::RolloutWriteLock>,
)>
where
    F: FnMut(RolloutItem, usize),
{
    let path = path.to_path_buf();
    let lock_path = path.clone();
    let lock_started = timing.as_ref().map(|_| Instant::now());
    let locks = tokio::task::spawn_blocking(move || {
        // Same order as ordinary publication: payload lease, representation,
        // then byte writer. Keep all three across preflight and materialization.
        let retention = crate::payload_artifact::lock_publication(&lock_path)?;
        let append = compression::lock_rollout_before_append_blocking(&lock_path)?;
        let snapshot = compression::lock_rollout_for_write_blocking(&lock_path)?;
        if checkpoint_recipient.is_some() {
            let plain = compression::plain_rollout_path(&lock_path);
            if plain.try_exists()? && plain.with_extension("jsonl.zst").try_exists()? {
                return Err(IoError::new(ErrorKind::InvalidData, "ambiguous rollout representations"));
            }
        }
        Ok::<_, IoError>((retention, append, snapshot))
    })
    .await
    .map_err(IoError::other);
    if let (Some(timing), Some(started)) = (timing.as_mut(), lock_started) {
        timing.lock = started.elapsed();
    }
    let (payload_retention, append_lock, snapshot) = locks??;
    let payload_sync_owner = crate::payload_artifact::PayloadSyncOwner::new(&path);
    // Collection and append preflight share this one verified observation,
    // while all publication/representation/byte-write owners remain held.
    let preflight_started = timing.as_ref().map(|_| Instant::now());
    let mut actual_recipient = None;
    let replay = RolloutRecorder::visit_rollout_with_origins(
        &path,
        true,
        false,
        false,
        false,
        timing.as_deref_mut(),
        |item, record, _| {
            if checkpoint_recipient.is_some()
                && actual_recipient.is_none()
                && let RolloutItem::SessionMeta(meta) = &item
            {
                actual_recipient = Some((meta.meta.id, meta.meta.session_id));
            }
            visit(item, record);
        },
    )
    .await;
    if let (Some(timing), Some(started)) = (timing.as_mut(), preflight_started) {
        timing.preflight = started.elapsed();
    }
    let integrity = match replay {
        // A live owner can reopen an empty file after an interrupted initial
        // write. There is no unknown semantic record to fence in that case.
        Err(error)
            if error.kind() == ErrorKind::InvalidData
                && error.to_string() == "empty session file" => None,
        result => {
            let (id, errors, partial, unresolved, _) = result?;
            Some((id, errors, partial, unresolved))
        }
    };
    if let Some(expected) = expected_thread {
        let (actual, ..) = integrity
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "empty session file"))?;
        if actual != Some(expected) {
            return Err(IoError::other("resume rollout belongs to a different thread"));
        }
    }
    // A checkpoint additionally requires canonical session metadata; the
    // decoder's filename fallback is not sufficient proof of its recipient.
    if checkpoint_recipient.is_some() && checkpoint_recipient != actual_recipient {
        return Err(IoError::new(ErrorKind::InvalidData, "rollout recipient mismatch"));
    }
    let materialize_started = timing.as_ref().map(|_| Instant::now());
    let revision = timing.as_mut().and_then(|timing| timing.source_revision.take());
    let materialized = tokio::task::spawn_blocking(move || {
        let path = compression::materialize_rollout_for_append_locked(&path)?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)?;
        // The existing preflight read and materialization share the byte lock.
        // A repaired final line no longer has the observed framing.
        let index_checkpoint = if checkpoint_recipient.is_none() {
            ensure_rollout_is_newline_terminated(&mut file)?.zip(revision)
        } else {
            None
        };
        let file = LockedRolloutFile {
            path: path.clone(),
            file,
            payload_sync_owner,
            append_lock,
            payload_retention,
        };
        let write_lock = checkpoint_recipient.is_some().then_some(snapshot);
        let mut writer = file.into_jsonl_writer();
        writer.index_checkpoint = index_checkpoint;
        Ok::<_, IoError>((path, writer, write_lock))
    })
    .await
    .map_err(IoError::other);
    if let (Some(timing), Some(started)) = (timing, materialize_started) {
        timing.writer_materialize = started.elapsed();
    }
    let (path, writer, write_lock) = materialized??;
    Ok((path, writer, integrity, write_lock))
}

/// Return the unmodified physical end only if the original framing survived.
pub(super) fn ensure_rollout_is_newline_terminated(file: &mut File) -> std::io::Result<Option<u64>> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(Some(0));
    }

    file.seek(SeekFrom::End(-1))?;
    let mut final_byte = [0];
    file.read_exact(&mut final_byte)?;
    if final_byte[0] != b'\n' {
        file.write_all(b"\n")?;
        file.flush()?;
        return Ok(None);
    }
    Ok(Some(len))
}

// A file sync alone does not persist its name or freshly created date directories.
// Do this once per writer lifetime, never on every append or ordinary flush.
pub(super) fn sync_rollout_namespace(path: &Path) -> std::io::Result<()> {
    for directory in path
        .ancestors()
        .skip(1)
        .filter(|path| !path.as_os_str().is_empty())
    {
        #[cfg(unix)]
        let result = std::fs::File::open(directory).and_then(|file| file.sync_all());
        #[cfg(windows)]
        let result = {
            use std::os::windows::fs::OpenOptionsExt;
            // Windows directory flushing is best effort, matching artifact publication.
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(0x0200_0000)
                .open(directory)
                .and_then(|file| file.sync_all())
        };
        #[cfg(not(any(unix, windows)))]
        let result: std::io::Result<()> = Ok(());
        // The walk reaches ancestors this writer never created. An unreadable
        // one (for example an execute-only `/home`) or a filesystem without
        // directory sync cannot be fixed by retrying, so it must not fail every
        // later durable barrier. A missing directory still fails.
        if let Err(error) = result
            && !matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::InvalidInput
            )
        {
            return Err(error);
        }
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum FailedAppendRecovery {
    Committed,
    RolledBack,
}

impl JsonlWriter {
    async fn write_rollout_item(&mut self, rollout_item: &RolloutItem) -> std::io::Result<()> {
        // A direct append has no queue between capture and write.
        let captured = CapturedRolloutItem::new(rollout_item.clone(), OffsetDateTime::now_utc());
        let path = self.path.clone();
        let write_lock = tokio::task::spawn_blocking(move || {
            compression::lock_rollout_for_write_blocking(&path)
        })
        .await
        .map_err(IoError::other)??;
        self.write_rollout_items_locked(&[&captured], &write_lock, None)
            .await
            .map(|_| ())
    }

    pub(super) async fn write_rollout_items_locked(
        &mut self,
        rollout_items: &[&CapturedRolloutItem],
        _write_lock: &compression::RolloutWriteLock,
        append_start: Option<u64>,
    ) -> std::io::Result<u64> {
        let append_start = match append_start {
            Some(start) => start,
            None => self.file.metadata().await?.len(),
        };
        if rollout_items.is_empty() {
            return Ok(append_start);
        }
        let revision = if !codex_protocol::timing::observations::runtime_async_enabled() {
            None
        } else if append_start == 0 {
            Some(Default::default())
        } else {
            self.index_checkpoint.take()
                .filter(|(end, _)| *end == append_start)
                .map(|(_, revision)| revision)
        };
        let (bytes, revision) = self.encode_with_revision(rollout_items, revision).await?;
        let end = self.write_transaction(&bytes, append_start).await?;
        self.index_checkpoint = revision.map(|revision| (end, revision));
        Ok(end)
    }

    pub(super) async fn write_transaction(&mut self, bytes: &[u8], append_start: u64) -> std::io::Result<u64> {
        // Every append attempt voids the sync frontier, including one that
        // fails, is cancelled, or is only established by recovery.
        self.settled_end = None;
        self.synced_end = None;
        self.index_checkpoint = None;
        let committed_end = append_start.checked_add(bytes.len() as u64)
            .ok_or_else(|| IoError::other("rollout append offset overflow"))?;
        let write_result = self.write_line_bytes(bytes).await;
        let Err(append_error) = write_result else {
            self.settled_end = Some(committed_end);
            return Ok(committed_end);
        };

        match self.recover_failed_append(append_start, bytes).await {
            Ok(FailedAppendRecovery::Committed) => Ok(committed_end),
            Ok(FailedAppendRecovery::RolledBack) => Err(append_error),
            Err(recovery_error) => Err(IoError::other(RolloutAppendRecoveryError {
                path: self.path.clone(),
                append_error,
                recovery_error,
            })),
        }
    }

    /// Durable barrier for this data handle. `sync_data` is skipped only when
    /// the file is exactly as long as the settled end the last successful sync
    /// covered and nothing was appended through this handle since. Any other
    /// owner's append changes the length, and no rollback reaches below a
    /// settled end, so equal length means the synced bytes are the whole file.
    /// A new handle starts without a frontier.
    /// Returns the observed pre-sync length and whether a prior sync covered it.
    pub(super) async fn sync_data_unless_covered(&mut self) -> std::io::Result<(Option<u64>, bool)> {
        // An unreadable length proves nothing; sync as before.
        let len = self.file.metadata().await.ok().map(|metadata| metadata.len());
        if len.is_some() && self.synced_end == len {
            return Ok((len, true));
        }
        // A failed or cancelled sync must leave no frontier behind.
        self.synced_end = None;
        self.file.sync_data().await?;
        // Only a file that ended exactly at the settled end earns a frontier.
        // A shorter file was cut by something outside the append protocol. A
        // longer one holds another owner's bytes; if that append is rolled
        // back to this end, the next barrier must still sync the truncation.
        self.synced_end = self
            .settled_end
            .filter(|settled_end| len == Some(*settled_end));
        Ok((len, false))
    }

    async fn write_line_bytes(&mut self, line: &[u8]) -> std::io::Result<()> {

        self.file.write_all(line).await?;
        self.file.flush().await
    }

    async fn recover_failed_append(
        &self,
        append_start: u64,
        expected_line: &[u8],
    ) -> std::io::Result<FailedAppendRecovery> {
        let mut file = tokio::fs::File::open(&self.path).await?;
        let file_len = file.metadata().await?.len();
        if file_len == append_start {
            return Ok(FailedAppendRecovery::RolledBack);
        }
        if file_len < append_start {
            return Err(IoError::other(format!(
                "rollout shrank from byte {append_start} to {file_len} during append"
            )));
        }

        let expected_len = u64::try_from(expected_line.len())
            .map_err(|_| IoError::other("rollout line length exceeds u64"))?;
        let observed_len = usize::try_from((file_len - append_start).min(expected_len))
            .map_err(|_| IoError::other("rollout append length exceeds usize"))?;
        file.seek(SeekFrom::Start(append_start)).await?;
        let mut observed = vec![0; observed_len];
        file.read_exact(&mut observed).await?;

        if observed == expected_line[..observed_len] {
            if observed_len == expected_line.len() {
                return Ok(FailedAppendRecovery::Committed);
            }

            let rollback_file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&self.path)
                .await?;
            rollback_file.set_len(append_start).await?;
            return Ok(FailedAppendRecovery::RolledBack);
        }

        Err(IoError::other(format!(
            "rollout contains unexpected bytes after failed append at byte {append_start}"
        )))
    }
}
