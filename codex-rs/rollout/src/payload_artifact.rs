//! Private on-disk indirection; public rollout readers still return full records.
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

mod collection;
mod dependencies;
mod durability;
mod history_version;
mod hydration;
mod item_routing;
mod plain_replay;
mod reference_record;
mod replay_chunks;
mod replay_wire_splice;
mod retention_lock;
mod stage_files;
mod verification;

pub use collection::{collect_home_payloads, home_retention_enabled};
pub use dependencies::PayloadDependencyVersion;
pub use crate::payload_artifact::history_version::RolloutHistoryVersion;
pub(crate) use dependencies::named_payload_version;
pub(crate) use dependencies::named_payload_versions_for_backfill;
pub use dependencies::payload_dependencies_unchanged;
pub use dependencies::payload_versions_match;
use durability::PayloadBodyVersion;
pub(crate) use durability::PayloadSyncOwner;
use durability::enroll_payload_for_sync;
use durability::enroll_payload_path_for_sync;
pub(crate) use durability::sync_payload_artifacts;
pub(crate) use hydration::AppendPayloadTiming;
pub(crate) use hydration::HydratedRecord;
pub(crate) use hydration::hydrate_line;
pub(crate) use hydration::hydrate_record;
pub(crate) use hydration::time_append_stage;
pub use verification::hydrate_verification_line;
pub use stage_files::reclaim_payload_artifacts;
pub(crate) use item_routing::is_artifact_candidate;
pub(crate) use item_routing::is_file_change_record;
pub(crate) use item_routing::is_large_turn_diff;
pub(crate) use item_routing::is_large_validation_context;
pub(crate) use item_routing::is_spooled_before_admission;
pub(crate) use reference_record::INLINE_BYTES;
pub(crate) use reference_record::KIND;
pub(crate) use reference_record::KIND_BYTES;
pub(crate) use reference_record::is_context_replay_reference;
pub(crate) use reference_record::may_be_reference;
pub(crate) use retention_lock::lock_publication;
pub(crate) use retention_lock::request_collection_yield;
pub(crate) use retention_lock::try_lock_compression;
use item_routing::is_spooled_event;
use reference_record::payload_reference;
use retention_lock::YIELD_SIGNAL;
use stage_files::payload_stage;

const MAX_PAYLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Directory beside the session collections that holds referenced bodies.
pub(crate) const PAYLOAD_DIRECTORY: &str = "rollout-payloads";

// A manifest does not override an existing legacy JSON object. Only confirmed
// absence selects the blocks, both at publication and at subsequent reads.
fn plain_payload_present(plain: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(plain) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn objects(directory: &Path, p: &serde_json::Value) -> io::Result<Vec<(PathBuf, u64)>> {
    let hash = p["sha256"]
        .as_str()
        .ok_or_else(|| io::Error::other("missing payload hash"))?;
    let size = p["bytes"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing payload length"))?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || size > MAX_PAYLOAD_BYTES
    {
        return Err(io::Error::other("invalid rollout payload reference"));
    }
    let plain = directory.join(format!("{hash}.json"));
    // Readers must keep the plain dependency on an inconclusive probe. Returning
    // an error here would let best-effort dependency scans forget the selector.
    if let Some(blocks) = replay_chunks::manifest(p)?
        && matches!(plain_payload_present(&plain), Ok(false))
    {
        return Ok(blocks
            .into_iter()
            .map(|(h, n, _)| {
                (
                    directory.join(format!("{h}.{}", replay_chunks::SUFFIX)),
                    n as u64,
                )
            })
            .collect());
    }
    Ok(vec![(plain, size)])
}

pub(crate) fn root(path: &Path) -> PathBuf {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.file_name().is_some_and(|name| {
            name == crate::SESSIONS_SUBDIR || name == crate::ARCHIVED_SESSIONS_SUBDIR
        }) {
            return ancestor
                .parent()
                .unwrap_or(ancestor)
                .join(PAYLOAD_DIRECTORY);
        }
    }
    path.parent()
        .unwrap_or(Path::new("."))
        .join(PAYLOAD_DIRECTORY)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Artifacts are content-addressed and atomically published before the referencing line.
/// Each new body is synced before its rename; the durable rollout barrier syncs names.
/// Failures and oversized bodies fall back to the original inline record at the writer boundary.
/// The caller selects eligible items and checks the complete JSONL byte threshold.
pub(crate) fn store_value(
    path: &Path,
    mut item: serde_json::Value,
) -> io::Result<Option<Vec<u8>>> {
    // Full tool-manifest definitions are usually byte-identical across threads,
    // so the content address stores one copy for every rollout that uses them.
    let fields = item
        .as_object_mut()
        .ok_or_else(|| io::Error::other("invalid rollout object"))?;
    let timestamp = fields.remove("timestamp");
    let format_version = fields.remove("format_version");
    let chunked_kind = match item["type"].as_str() {
        Some("context_replay") => Some("context_replay"),
        Some("turn_context") => Some("turn_context"),
        Some("event_msg")
            if matches!(item["payload"]["type"].as_str(), Some("turn_diff"))
                || (matches!(item["payload"]["type"].as_str(), Some("item_started" | "item_completed"))
                    && item["payload"]["item"]["type"].as_str() == Some("FileChange")) =>
        {
            Some("event_msg")
        }
        _ => None,
    };
    if let Some(kind) = chunked_kind {
        return replay_chunks::store(
            path,
            &item,
            kind,
            timestamp.unwrap_or_default(),
            format_version.unwrap_or_default(),
        );
    }
    let bytes = serde_json::to_vec(&item)?;
    if bytes.len() as u64 > MAX_PAYLOAD_BYTES {
        return Ok(None);
    }
    let sha256 = digest(&bytes);
    // Preserve the existing fast path: a verified object needs no new stage.
    publish_payload(path, &sha256, bytes.len() as u64, || {
        let mut temporary = payload_stage(&root(path))?;
        temporary.write_all(&bytes)?;
        Ok(temporary)
    })?;
    payload_reference(
        sha256,
        bytes.len() as u64,
        item["type"].clone(),
        timestamp,
        format_version,
        item.pointer("/payload/timing/measurementEvidence/turnReview"),
    )
    .map(Some)
}

/// Validate before accepting any prefix of a bulk append. This counts without
/// allocating a serialized copy or publishing an artifact.
pub(crate) fn validate_replay_size(item: &RolloutItem) -> io::Result<()> {
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            if self.0 > MAX_PAYLOAD_BYTES {
                return Err(io::Error::other("rollout payload exceeds 256 MiB size limit"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Counter(0), item).map_err(io::Error::other)
}

/// Stream a replay or a large timing event, patch observation or turn diff into
/// the existing artifact store without first building a JSON value tree.
pub(crate) fn store_replay(
    path: &Path,
    item: &RolloutItem,
    timestamp: String,
    format_version: u32,
) -> io::Result<Vec<u8>> {
    let chunked_kind = match item {
        RolloutItem::ContextReplay { .. } => Some("context_replay"),
        RolloutItem::TurnContext(_) => Some("turn_context"),
        RolloutItem::EventMsg(EventMsg::TurnDiff(_)) => Some("event_msg"),
        _ if is_file_change_record(item) => Some("event_msg"),
        _ => None,
    };
    if let Some(kind) = chunked_kind {
        let stored = if let Some(compact) = replay_wire_splice::compact(item) {
            replay_chunks::store(path, &compact, kind, timestamp.into(), format_version.into())
        } else {
            replay_chunks::store(path, item, kind, timestamp.into(), format_version.into())
        };
        return stored?.ok_or_else(|| io::Error::other("spooled record exceeds rollout payload size limit"));
    }
    let item_type = match item {
        RolloutItem::SessionDiagnostics(_) => "session_diagnostics",
        RolloutItem::SamplingBoundary(boundary) if boundary.timing_checkpoint.is_some() => {
            "sampling_boundary"
        }
        RolloutItem::EventMsg(event) if is_spooled_event(event) => "event_msg",
        _ => return Err(io::Error::other("unsupported spooled rollout payload")),
    };
    store_serialized(
        path,
        item,
        serde_json::json!(item_type),
        Some(timestamp.into()),
        Some(format_version.into()),
    )?
    .ok_or_else(|| io::Error::other("spooled record exceeds rollout payload size limit"))
}

/// Append preflight for one well-formed current context replay reference: the body
/// must exist at its recorded size, then it is enrolled for the durable barrier.
/// It is not read, hashed or parsed; append visitors never consume replay bodies,
/// and full diagnostic readers still hydrate and verify them.
pub(crate) fn enroll_replay_reference(path: &Path, line: &str) -> io::Result<()> {
    let record: serde_json::Value = serde_json::from_str(line)?;
    for (object, bytes) in objects(&root(path), &record["payload"])? {
        let meta = std::fs::symlink_metadata(&object)?;
        if !meta.file_type().is_file() || meta.len() != bytes {
            return Err(io::Error::other(
                "rollout payload is missing, replaced, or incomplete",
            ));
        }
        enroll_payload_path_for_sync(path, object);
    }
    Ok(())
}

struct PayloadWriter<W> {
    writer: W,
    bytes: u64,
    hasher: Sha256,
    limit_reached: bool,
}

impl<W: Write> PayloadWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            bytes: 0,
            hasher: Sha256::new(),
            limit_reached: false,
        }
    }
}

impl<W: Write> Write for PayloadWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(bytes.len() as u64) > MAX_PAYLOAD_BYTES {
            self.limit_reached = true;
            return Err(io::Error::other("rollout payload exceeds 256 MiB size limit"));
        }
        let written = self.writer.write(bytes)?;
        self.bytes += written as u64;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn store_serialized(
    path: &Path,
    item: &RolloutItem,
    item_type: serde_json::Value,
    timestamp: Option<serde_json::Value>,
    format_version: Option<serde_json::Value>,
) -> io::Result<Option<Vec<u8>>> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let mut temporary = payload_stage(&directory)?;
    let mut writer = PayloadWriter::new(io::BufWriter::new(temporary.as_file_mut()));
    let serialized = serde_json::to_writer(&mut writer, item);
    if writer.limit_reached {
        return Ok(None);
    }
    serialized?;
    writer.flush()?;
    let bytes = writer.bytes;
    let sha256 = hex::encode(writer.hasher.clone().finalize());
    drop(writer);
    publish_payload(path, &sha256, bytes, || Ok(temporary))?;
    let timing = match item {
        RolloutItem::EventMsg(EventMsg::TurnComplete(event)) => event.timing.as_ref(),
        RolloutItem::EventMsg(EventMsg::TurnAborted(event)) => event.timing.as_ref(),
        _ => None,
    };
    let review = timing
        .and_then(|timing| timing.measurement_evidence.as_ref())
        .and_then(|evidence| evidence.get("turnReview"));
    payload_reference(sha256, bytes, item_type, timestamp, format_version, review).map(Some)
}

fn publish_payload(
    path: &Path,
    sha256: &str,
    bytes: u64,
    stage: impl FnOnce() -> io::Result<tempfile::NamedTempFile>,
) -> io::Result<()> {
    publish_object(path, sha256, bytes, "json", stage)
}

fn publish_object(
    path: &Path,
    sha256: &str,
    bytes: u64,
    suffix: &str,
    stage: impl FnOnce() -> io::Result<tempfile::NamedTempFile>,
) -> io::Result<()> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let destination = directory.join(format!("{sha256}.{suffix}"));
    let verify = || verify_object(&destination, bytes, sha256);
    // The caller writes the referencing rollout line as soon as this returns,
    // and the OS may persist that line before the next durable barrier. Sync
    // the staged body before its atomic rename so a content address never
    // names bytes a crash can lose (a referenced body read back with a NUL
    // tail after power loss). The barrier still syncs names and reused objects.
    let stage = || {
        let staged = stage()?;
        staged.as_file().sync_all()?;
        Ok::<_, io::Error>(staged)
    };
    let pre_synced = if destination.exists() {
        if verify().is_err() {
            stage()?
                .persist(&destination)
                .map_err(|error| error.error)?;
        }
        None
    } else {
        match stage()?.persist_noclobber(&destination) {
            // Capture the version of the exact synced handle after publication,
            // not a new path lookup which could observe a replacement.
            Ok(file) => PayloadBodyVersion::from_file(&file),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if verify().is_err() {
                    error
                        .file
                        .persist(&destination)
                        .map_err(|error| error.error)?;
                }
                None
            }
            Err(error) => return Err(error.error),
        }
    };
    // A preexisting object or a concurrent writer that won admission is
    // verified: never reference a partial, corrupted, or substituted object,
    // including a preexisting symlink. Reused and repaired names still take
    // the full barrier path.
    enroll_payload_for_sync(path, destination, pre_synced);
    Ok(())
}

fn verify_object(path: &Path, bytes: u64, expected: &str) -> io::Result<()> {
    let mut file = open_payload_object(path, bytes)?.take(bytes.saturating_add(1));
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut read = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        read += count as u64;
        hasher.update(&buffer[..count]);
    }
    if read != bytes || hex::encode(hasher.finalize()) != expected {
        return Err(io::Error::other("rollout payload checksum mismatch"));
    }
    Ok(())
}

fn open_payload_object(path: &Path, bytes: u64) -> io::Result<std::fs::File> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() != bytes {
        return Err(io::Error::other(
            "rollout payload is missing, replaced, or incomplete",
        ));
    }
    let (file, opened) = codex_file_system::open_regular_file_for_read(path)?;
    if opened.len() != bytes {
        return Err(io::Error::other(
            "rollout payload is missing, replaced, or incomplete",
        ));
    }
    Ok(file)
}

fn read_object(path: &Path, bytes: u64) -> io::Result<Vec<u8>> {
    let mut payload = Vec::new();
    open_payload_object(path, bytes)?
        .take(bytes.saturating_add(1))
        .read_to_end(&mut payload)?;
    Ok(payload)
}
