//! Private on-disk indirection; public rollout readers still return full records.
use codex_protocol::items::TurnItem;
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
mod hydration;
mod plain_replay;
mod replay_chunks;
mod replay_wire_splice;

pub use collection::{collect_home_payloads, home_retention_enabled};
pub use dependencies::PayloadDependencyVersion;
pub use dependencies::RolloutHistoryVersion;
pub(crate) use dependencies::named_payload_version;
pub use dependencies::named_payload_versions;
pub(crate) use dependencies::named_payload_versions_for_backfill;
pub use dependencies::payload_dependencies_unchanged;
pub use dependencies::payload_dependency_versions;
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

const MAX_PAYLOAD_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const INLINE_BYTES: usize = 8 * 1024;
pub(crate) const KIND: &str = "rollout_payload_artifact";
pub(crate) const KIND_BYTES: &[u8] = KIND.as_bytes();
/// Directory beside the session collections that holds referenced bodies.
pub(crate) const PAYLOAD_DIRECTORY: &str = "rollout-payloads";

/// A reference is the small fixed-shape record `store_value` writes, always far
/// below the inline threshold. A longer line that only mentions the kind (tool
/// output quoting this source, for example) is ordinary history: classify it
/// without a JSON parse or a blocking-pool hop.
pub(crate) fn may_be_reference(line: &str) -> bool {
    line.len() < INLINE_BYTES && line.contains(KIND)
}

/// Operational history does not consume diagnostic request/context snapshots.
/// Recognize only a well-formed current reference; unknown formats and damaged
/// references still go through the canonical reader and its error handling.
/// Full diagnostic/export readers never use this exclusion.
pub(crate) fn is_context_replay_reference(line: &str) -> bool {
    if !may_be_reference(line) || !line.contains("context_replay") {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct Reference<'a> {
        timestamp: &'a str,
        format_version: u32,
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        payload: Payload<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Payload<'a> {
        sha256: &'a str,
        bytes: u64,
        item_type: &'a str,
    }
    if line.contains(replay_chunks::KEY)
        && !serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|r| replay_chunks::manifest(&r["payload"]).is_ok())
    {
        return false;
    }
    let Ok(reference) = serde_json::from_str::<Reference<'_>>(line) else {
        return false;
    };
    reference.kind == KIND
        && reference.format_version == codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION
        && !reference.timestamp.is_empty()
        && reference.payload.item_type == "context_replay"
        && reference.payload.bytes > 0
        && reference.payload.sha256.len() == 64
        && reference.payload.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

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

const YIELD_SIGNAL: &str = ".retention-yield";

pub(crate) fn request_collection_yield(directory: &Path) {
    let _ = std::fs::File::create_new(directory.join(YIELD_SIGNAL));
}

fn publication_file(directory: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(directory)?;
    std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".retention.lock"))
}

// Maintenance cannot rely on an earlier policy probe: retention can become
// active during compression. Skip rather than preempt a running inventory.
pub(crate) fn try_lock_compression(path: &Path) -> io::Result<Option<std::fs::File>> {
    let file = publication_file(&root(path))?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Held from opening an append owner through its last reference publication.
/// Ordering: retention, physical append/compression lock, append transaction.
pub(crate) fn lock_publication(path: &Path) -> io::Result<std::fs::File> {
    let directory = root(path);
    let file = publication_file(&directory)?;
    match file.try_lock_shared() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Do not leave a foreground writer behind a multi-GiB inventory.
            request_collection_yield(&directory);
            file.lock_shared()?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(file)
}

/// Collection is deferred until every authoritative rollout root and publisher
/// participates in retention ownership. Explicit resume paths can live outside
/// the session directories, and older writers do not take the retention lock.
/// Neither a bounded directory scan nor an age cutoff proves a blob is unused.
/// Without explicit home-authoritative cutover, blobs are retained by design. Only
/// abandoned private stage files are reclaimed; returns how many were removed.
pub async fn reclaim_payload_artifacts(home: &Path) -> io::Result<usize> {
    let directory = home.join("rollout-payloads");
    tokio::task::spawn_blocking(move || {
        reclaim_abandoned_payload_stages(&directory, std::time::SystemTime::now())
    })
    .await
    .map_err(io::Error::other)?
}

const PAYLOAD_STAGE_PREFIX: &str = "payload-stage-v1-";
const PAYLOAD_STAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

fn payload_stage(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix(PAYLOAD_STAGE_PREFIX)
        .suffix(".pending")
        .tempfile_in(directory)?;
    // Admission precedes the first retained byte. Normal Drop still owns error
    // cleanup; after process death this recognizable, unlocked stage is collectible.
    file.as_file().try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn reclaim_abandoned_payload_stages(
    directory: &Path,
    now: std::time::SystemTime,
) -> io::Result<usize> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tag) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PAYLOAD_STAGE_PREFIX))
            .and_then(|name| name.strip_suffix(".pending"))
        else {
            continue;
        };
        if tag.is_empty() || !tag.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        match reclaim_payload_stage(&entry.path(), now) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            // The publisher or another sweeper can settle this name after
            // enumeration, including before either metadata read or the open.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

fn reclaim_payload_stage(path: &Path, now: std::time::SystemTime) -> io::Result<bool> {
    let old_enough = |modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= PAYLOAD_STAGE_GRACE)
    };
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || !old_enough(metadata.modified()?) {
        return Ok(false);
    }
    let owner = std::fs::File::options().read(true).write(true).open(path)?;
    match owner.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    // Recheck after admission; never remove a fresh/replaced pathname based
    // on the inventory's age. Final CAS objects and legacy anonymous names
    // are deliberately outside this private staging contract.
    let current = std::fs::symlink_metadata(path)?;
    let held = owner.metadata()?;
    if !current.is_file()
        || current.len() != held.len()
        || current.modified()? != held.modified()?
        || current.created().ok() != held.created().ok()
        || !old_enough(current.modified()?)
    {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Decide from the canonical item before serializing or scheduling filesystem work.
pub(crate) fn is_artifact_candidate(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::SessionMeta(_) | RolloutItem::ToolManifest(_) | RolloutItem::SessionDiagnostics(_) => true,
        RolloutItem::SamplingBoundary(boundary) => boundary.timing_checkpoint.is_some(),
        RolloutItem::ContextReplay { .. } => true,
        RolloutItem::TurnContext(_) => is_large_validation_context(item),
        RolloutItem::EventMsg(event) => {
            is_file_change_record(item)
                || is_large_turn_diff(item)
                || matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
        }
        _ => false,
    }
}


/// A file-change lifecycle record can carry a large change set either before
/// execution or after settling its effects.
pub(crate) fn is_file_change_record(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => {
            matches!(&event.item, TurnItem::FileChange(_))
        }
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => {
            matches!(&event.item, TurnItem::FileChange(_))
        }
        _ => false,
    }
}

/// Keep ordinary diffs inline. Only large bodies warrant an independent durable
/// object so history metadata scans can skip the bytes. JSON cannot shrink the
/// UTF-8 string, so this decision needs no serialization pass.
pub(crate) fn is_large_turn_diff(item: &RolloutItem) -> bool {
    const MIN_DIFF_BYTES: usize = 256 * 1024;
    matches!(item, RolloutItem::EventMsg(EventMsg::TurnDiff(event))
        if event.unified_diff.len() >= MIN_DIFF_BYTES)
}

/// Only validation-input snapshots make these records large enough for chunking
/// to pay off. Use their unescaped size as a cheap lower bound.
pub(crate) fn is_large_validation_context(item: &RolloutItem) -> bool {
    const MIN_CHECKPOINT_BYTES: usize = 128 * 1024;
    matches!(item, RolloutItem::TurnContext(context)
        if context.validation_attempts.iter().fold(0usize, |sum, (selection, revision)| {
            sum.saturating_add(selection.len()).saturating_add(revision.len())
        }) >= MIN_CHECKPOINT_BYTES)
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

/// A terminal profile is bounded by rows, not bytes. An aggregate diff can
/// span multiple patch calls. Both can outgrow queue admission while still
/// fitting in the payload store.
fn is_spooled_event(event: &EventMsg) -> bool {
    matches!(
        event,
        EventMsg::TurnComplete(_)
            | EventMsg::TurnAborted(_)
            | EventMsg::TurnDiff(_)
    )
}

/// Records whose complete body may exceed the pending queue's byte budget.
pub(crate) fn is_spooled_before_admission(item: &RolloutItem) -> bool {
    matches!(item, RolloutItem::ContextReplay { .. } | RolloutItem::TurnContext(_))
        || matches!(item, RolloutItem::SessionDiagnostics(_))
        || matches!(item, RolloutItem::SamplingBoundary(boundary) if boundary.timing_checkpoint.is_some())
        || is_file_change_record(item)
        || matches!(item, RolloutItem::EventMsg(event) if is_spooled_event(event))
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

fn payload_reference(
    sha256: String,
    bytes: u64,
    item_type: serde_json::Value,
    timestamp: Option<serde_json::Value>,
    format_version: Option<serde_json::Value>,
    review: Option<&serde_json::Value>,
) -> io::Result<Vec<u8>> {
    let mut reference = serde_json::json!({
        "timestamp": timestamp, "format_version": format_version,
        "type": KIND, "payload": {"sha256": sha256, "bytes": bytes}
    });
    reference["payload"]["item_type"] = item_type;
    // A raw JSONL reader can triage a turn without decoding every artifact.
    // This index is advisory; hydration always verifies the original body.
    if reference["payload"]["item_type"] == "event_msg"
        && let Some(review) = review.filter(|value| value["schemaVersion"] == 1)
    {
        reference["payload"]["turnReview"] = review.clone();
        reference["payload"]["reviewSource"] = serde_json::json!(
            "rollout-payloads/<sha256>.json beside sessions; verify bytes and SHA-256; /payload/timing/measurementEvidence/turnReview"
        );
        let mut indexed = serde_json::to_vec(&reference)?;
        indexed.push(b'\n');
        if indexed.len() < INLINE_BYTES {
            return Ok(indexed);
        }
        // Never make a reference undiscoverable by bounded readers.
        if let Some(payload) = reference["payload"].as_object_mut() {
            payload.remove("turnReview");
        }
    }
    let mut serialized = serde_json::to_vec(&reference)?;
    serialized.push(b'\n');
    Ok(serialized)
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
