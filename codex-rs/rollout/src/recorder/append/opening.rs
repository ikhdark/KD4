//! Owns opening a rollout for append under its locks after a verified replay.

use std::fs::File;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::payload_artifact::AppendPayloadTiming;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use crate::compression;
use crate::wire::decode_rollout_line;
use crate::wire::is_unwritten_tail;
use crate::wire::rollout_record_tag;
use std::fs;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::time::Instant;
use tracing::warn;
use super::JsonlWriter;
use super::super::RolloutRecorder;

#[derive(Default)]
pub(in crate::recorder) struct AppendWriterTiming {
    pub(in crate::recorder) payload: AppendPayloadTiming,
    lock: Duration,
    preflight: Duration,
    pub(in crate::recorder) decode: Duration,
    pub(in crate::recorder) replay_discard: Duration,
    writer_materialize: Duration,
    pub(in crate::recorder) source_revision: Option<crate::diagnostic_revision::Revision>,
}

pub(in crate::recorder) struct LockedRolloutFile {
    path: PathBuf,
    file: File,
    payload_sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
    append_lock: compression::RolloutAppendLock,
    payload_retention: std::fs::File,
}

impl LockedRolloutFile {
    pub(in crate::recorder) fn into_jsonl_writer(self) -> JsonlWriter {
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

pub(in crate::recorder) fn open_log_file(path: &Path) -> std::io::Result<LockedRolloutFile> {
    open_log_file_with_options(path, /*create*/ true, /*repair_tail*/ true)
        .map(|(_, file)| file)
}

pub(in crate::recorder) fn open_log_file_with_options(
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

    let file = options.open(&path)?;

    if repair_tail {
        settle_rollout_tail(&path)?;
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

pub(in crate::recorder) async fn open_rollout_for_append(path: &Path) -> std::io::Result<(PathBuf, JsonlWriter)> {
    let (path, writer, _) = open_rollout_for_append_with_replay(path, None, |_, _| {}).await?;
    Ok((path, writer))
}

type AppendReplayIntegrity = (Option<ThreadId>, crate::history_gap::Integrity);

pub(in crate::recorder) async fn open_rollout_for_append_with_replay<F>(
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
                "parse_errors": integrity.map(|(_, status)| status.parse_errors),
                "unresolved_payloads": integrity.map(|(_, status)| status.unresolved_payloads),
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

pub(in crate::recorder) async fn open_rollout_for_append_with_replay_inner<F>(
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
            if plain.try_exists()? && compression::compressed_rollout_path(&plain).try_exists()? {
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
                && error.to_string() == crate::recorder::EMPTY_SESSION_FILE => None,
        result => {
            let (id, integrity, _) = result?;
            Some((id, integrity))
        }
    };
    if let Some(expected) = expected_thread {
        let (actual, ..) = integrity
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, crate::recorder::EMPTY_SESSION_FILE))?;
        if actual != Some(expected) {
            return Err(IoError::other(crate::recorder::RESUME_THREAD_MISMATCH));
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
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)?;
        // The existing preflight read and materialization share the byte lock.
        // A repaired final line no longer has the observed framing.
        let index_checkpoint = if checkpoint_recipient.is_none() {
            settle_rollout_tail(&path)?.zip(revision)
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

/// Make the next append start behind the last record that readers accept: remove what an
/// interrupted append left, or end a complete last line. The caller holds the byte lock.
/// Return the physical end only if the file already ended that way.
pub(in crate::recorder) fn settle_rollout_tail(path: &Path) -> std::io::Result<Option<u64>> {
    // Enough for the envelope that names the record type.
    const RECORD_HEAD_BYTES: u64 = 1024;

    // An append handle cannot truncate.
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let mut end = len;
    let tail_start = line_start(&mut file, len)?;
    let mut terminated = tail_start == len;
    if !terminated {
        let mut tail = Vec::new();
        file.seek(SeekFrom::Start(tail_start))?;
        file.read_to_end(&mut tail)?;
        if is_unwritten_tail(&decode_rollout_line(tail)) {
            end = tail_start;
            terminated = true;
        }
    }
    let last_start = line_start(&mut file, end.saturating_sub(u64::from(terminated)))?;
    let mut head = Vec::new();
    file.seek(SeekFrom::Start(last_start))?;
    (&mut file).take(RECORD_HEAD_BYTES.min(end - last_start)).read_to_end(&mut head)?;
    // The writer appends a checkpoint together with the record after it.
    if matches!(rollout_record_tag(&head), Some((b"compacted", _))) {
        end = last_start;
        terminated = true;
    }
    if end != len {
        warn!(target: super::super::LOG_TARGET, path = %path.display(), bytes = len - end,
            "removed an interrupted append from the end of the rollout");
        file.set_len(end)?;
    } else if !terminated {
        file.seek(SeekFrom::Start(end))?;
        file.write_all(b"\n")?;
    } else {
        return Ok(Some(len));
    }
    Ok(None)
}

/// Offset of the line that holds the last byte before `end`, or `end` behind a line ending.
fn line_start(file: &mut File, end: u64) -> std::io::Result<u64> {
    let mut buffer = [0; 8 * 1024];
    let mut upper = end;
    while upper != 0 {
        let count = upper.min(buffer.len() as u64);
        let lower = upper - count;
        let chunk = &mut buffer[..count as usize];
        file.seek(SeekFrom::Start(lower))?;
        file.read_exact(chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(lower + index as u64 + 1);
        }
        upper = lower;
    }
    Ok(0)
}
