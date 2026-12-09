use crate::ARCHIVED_SESSIONS_SUBDIR;
use crate::SESSIONS_SUBDIR;
use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;
use crate::payload_artifact::PayloadDependencyVersion;
use crate::state_integration::normalize_cwd_for_state_db;
use chrono::DateTime;
use chrono::NaiveDateTime;
use chrono::Timelike;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_state::BackfillState;
use codex_state::BackfillStats;
use codex_state::BackfillStatus;
use codex_state::DB_ERROR_METRIC;
use codex_state::DB_METRIC_BACKFILL;
use codex_state::DB_METRIC_BACKFILL_DURATION_MS;
use codex_state::ExtractionOutcome;
use codex_state::ThreadMetadataBuilder;
use codex_state::ThreadMetadataRolloutReducer;
use codex_utils_absolute_path::normalize_for_native_workdir;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use tracing::info;
use tracing::warn;

const BACKFILL_BATCH_SIZE: usize = 200;
const EXTRACTION_CACHE_CAPACITY: usize = 256;
/// Concurrent rollout reads within one pass; capped so a cold corpus scan cannot
/// saturate storage or the blocking pool while foreground turns are running.
const MAX_CONCURRENT_BACKFILL_READS: usize = 8;
/// The lease normally outlives a bounded pass. Keep it live while that pass owns
/// the claim, even when a slow operation has not yielded to the pass deadline.
pub(crate) const BACKFILL_LEASE_SECONDS: i64 = 30;
/// How much a killed worker can lose. Short processes must still add up to full coverage.
const BACKFILL_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// A running blocking scan cannot be cancelled by dropping its join handle.
#[derive(Clone)]
pub(crate) struct BackfillReadStop {
    runtime: Option<codex_state::StateRuntime>,
    abandoned: Arc<AtomicBool>,
    speculative_cancel: Option<Arc<AtomicBool>>,
}

impl BackfillReadStop {
    pub(crate) fn for_request() -> (Self, BackfillReadScope) {
        let stop = Self {
            runtime: None,
            abandoned: Arc::new(AtomicBool::new(false)),
            speculative_cancel: None,
        };
        (stop.clone(), BackfillReadScope(stop))
    }

    fn requested(&self) -> bool {
        self.abandoned.load(Ordering::Relaxed)
            || self.speculative_cancel.as_ref().is_some_and(|cancel| cancel.load(Ordering::Relaxed))
            || self
                .runtime
                .as_ref()
                .is_some_and(codex_state::StateRuntime::backfill_stop_requested)
    }

    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.requested() {
            // A buffered read retries Interrupted, so return a terminal error.
            return Err(std::io::Error::other("rollout projection cancelled"));
        }
        Ok(())
    }
}

pub(crate) struct BackfillReadScope(BackfillReadStop);

impl Drop for BackfillReadScope {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// Scoped to one claimed pass. A heartbeat owns no watermark and cannot
/// resurrect a released or superseded claim.
struct BackfillHeartbeat(tokio::task::JoinHandle<()>);

impl BackfillHeartbeat {
    fn start(
        runtime: codex_state::StateRuntime,
        claim: codex_state::BackfillClaim,
        lease_seconds: i64,
        stop: BackfillReadStop,
    ) -> Self {
        let cadence = std::time::Duration::from_secs(lease_seconds.max(1) as u64) / 3;
        Self(tokio::spawn(async move {
            loop {
                tokio::time::sleep(cadence).await;
                if stop.requested() {
                    return;
                }
                if let Err(error) = runtime.renew_backfill_claim(&claim).await {
                    if !stop.requested() {
                        warn!(%error, "failed to renew rollout backfill claim; abandoning the pass");
                        stop.abandon();
                    }
                    return;
                }
            }
        }))
    }
}

impl Drop for BackfillHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct BackfillReader<'a, R>(pub R, pub Option<&'a BackfillReadStop>);

impl<R: std::io::Read> std::io::Read for BackfillReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(stop) = self.1 {
            stop.check()?;
        }
        self.0.read(buf)
    }
}

pub(crate) fn builder_from_session_meta(
    session_meta: &SessionMetaLine,
    rollout_path: &Path,
) -> Option<ThreadMetadataBuilder> {
    let created_at = parse_timestamp_to_utc(session_meta.meta.timestamp.as_str())?;
    let mut builder = ThreadMetadataBuilder::new(
        session_meta.meta.id,
        rollout_path.to_path_buf(),
        created_at,
        session_meta.meta.source.clone(),
    );
    builder.history_mode = session_meta.meta.history_mode;
    builder.session_id = Some(session_meta.meta.session_id);
    builder.parent_thread_id = session_meta.meta.parent_thread_id;
    builder.model_provider = session_meta.meta.model_provider.clone();
    builder.agent_nickname = session_meta.meta.agent_nickname.clone();
    builder.agent_role = session_meta.meta.agent_role.clone();
    builder.agent_path = session_meta.meta.agent_path.clone();
    builder.cwd = session_meta.meta.cwd.clone();
    builder.cli_version = Some(session_meta.meta.cli_version.clone());
    builder.sandbox_policy = SandboxPolicy::new_read_only_policy();
    builder.approval_mode = AskForApproval::OnRequest;
    if let Some(git) = session_meta.git.as_ref() {
        builder.git_sha = git.commit_hash.as_ref().map(|sha| sha.0.clone());
        builder.git_branch = git.branch.clone();
        builder.git_origin_url = git.repository_url.clone();
    }
    Some(builder)
}

pub fn builder_from_items(
    items: &[RolloutItem],
    rollout_path: &Path,
) -> Option<ThreadMetadataBuilder> {
    if let Some(session_meta) = items.iter().find_map(|item| match item {
        RolloutItem::SessionMeta(meta_line) => Some(meta_line),
        RolloutItem::ResponseItem(_)
        | RolloutItem::ToolManifest(_)
        | RolloutItem::ContextReplay { .. }
        | RolloutItem::SamplingBoundary(_)
        | RolloutItem::ReasoningGeneration(_)
        | RolloutItem::SessionDiagnostics(_)
        | RolloutItem::InterAgentCommunication(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::Compacted(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::AdditionalContextState { .. }
        | RolloutItem::EventMsg(_) => None,
    }) && let Some(builder) = builder_from_session_meta(session_meta, rollout_path)
    {
        return Some(builder);
    }

    let file_name = rollout_path.file_name()?.to_str()?;
    let file_name = compression::parse_rollout_file_name(file_name)?;
    let (created_ts, uuid) = parse_timestamp_uuid_from_filename(file_name)?;
    let created_at =
        DateTime::<Utc>::from_timestamp(created_ts.unix_timestamp(), 0)?.with_nanosecond(0)?;
    let id = ThreadId::from_string(&uuid.to_string()).ok()?;
    Some(ThreadMetadataBuilder::new(
        id,
        rollout_path.to_path_buf(),
        created_at,
        SessionSource::default(),
    ))
}

pub(crate) async fn rollout_source_version(
    path: &Path,
) -> anyhow::Result<(PathBuf, u64, Option<SystemTime>)> {
    let path = crate::existing_rollout_path(path)
        .await
        .ok_or_else(|| anyhow::anyhow!("rollout is missing"))?;
    let metadata = tokio::fs::metadata(&path).await?;
    Ok((path, metadata.len(), metadata.modified().ok()))
}

/// Prepare the canonical source fence outside SQLite. After writer admission
/// the callback never waits for a rollout lock: writers already holding one
/// can finish, and a busy source is left pending.
async fn prepare_reconciliation_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
    stamp: Option<RolloutFileStamp>,
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    let (physical, length, modified) = source_version;
    let lock_path = physical.clone();
    let (representation, writer) = tokio::task::spawn_blocking(move || {
        compression::prepare_rollout_source_fence(&lock_path)
    })
    .await??;
    Ok(move || {
        representation.try_lock_shared().map_err(std::io::Error::from)?;
        writer.try_lock_shared().map_err(std::io::Error::from)?;
        let active = compression::existing_rollout_path_blocking(&physical);
        anyhow::ensure!(
            active.as_deref() == Some(physical.as_path()),
            "rollout representation changed during metadata extraction; reconciliation remains pending"
        );
        let file = File::open(&physical)?;
        let current = file.metadata()?;
        anyhow::ensure!(
            current.len() == length
                && current.modified().ok().zip(modified).is_some_and(|(a, b)| a == b)
                && stamp.as_ref().is_none_or(|expected| {
                    RolloutFileStamp::from_file(&file, &current).as_ref() == Some(expected)
                }),
            "rollout changed during metadata extraction; reconciliation remains pending"
        );
        Ok((representation, writer))
    })
}

pub(crate) async fn prepare_request_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    prepare_reconciliation_source_fence(source_version, None).await
}

/// Pre-extraction authority snapshot for a rollout. The index lookup matches
/// the stored path spelling exactly, while reconciliation compares locations
/// as paths. A row indexed under another safe spelling of this same file (such
/// as a Windows verbatim prefix) is its existing authority, not a concurrent insert.
pub(crate) async fn expected_thread_metadata_for_rollout(
    runtime: &codex_state::StateRuntime,
    rollout_path: &Path,
) -> anyhow::Result<Option<codex_state::ThreadMetadata>> {
    if let Some(metadata) = runtime
        .thread_metadata_for_rollout_path(rollout_path)
        .await?
    {
        return Ok(Some(metadata));
    }
    let plain_rollout_path = compression::plain_rollout_path(rollout_path);
    let Some((_, uuid)) = plain_rollout_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_timestamp_uuid_from_filename)
    else {
        return Ok(None);
    };
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = normalize_for_native_workdir(&plain_rollout_path);
    Ok(runtime.get_thread(thread_id).await?.filter(|metadata| {
        // Compare the logical rollout path under the platform's safe spelling
        // rules, without accepting a genuinely moved rollout.
        let plain_stored_path = compression::plain_rollout_path(&metadata.rollout_path);
        normalize_for_native_workdir(&plain_stored_path) == rollout_path
    }))
}

pub(crate) async fn extract_metadata_from_rollout_with_cache_status(
    rollout_path: &Path,
    default_provider: &str,
    populate_cache: bool,
) -> anyhow::Result<(ExtractionOutcome, bool)> {
    let (stop, _scope) = BackfillReadStop::for_request();
    extract_metadata_inner(rollout_path, default_provider, populate_cache, Some(stop)).await
}

async fn extract_metadata_inner(
    rollout_path: &Path,
    default_provider: &str,
    populate_cache: bool,
    stop: Option<BackfillReadStop>,
) -> anyhow::Result<(ExtractionOutcome, bool)> {
    if let Some(outcome) = cached_extraction_outcome(rollout_path, default_provider).await {
        return Ok((outcome, true));
    }
    let scan = tokio::task::spawn_blocking({
        let rollout_path = rollout_path.to_path_buf();
        let default_provider = default_provider.to_string();
        move || {
            scan_rollout_metadata(
                &rollout_path,
                &default_provider,
                populate_cache,
                stop.as_ref(),
                /*tolerate_unknown_record_types*/ true,
                |_, _| {},
            )
        }
    })
    .await
    .map_err(std::io::Error::other)??;
    let RolloutMetadataScan {
        accumulator,
        parse_errors,
        unresolved_payloads,
        cache_guard,
        payload_versions,
        ..
    } = scan;
    let mut outcome = accumulator
        .finish(rollout_path, default_provider, parse_errors)
        .await
        .map_err(|error| {
            if unresolved_payloads != 0 {
                anyhow::Error::from(std::io::Error::other(RepairablePayloadGap(format!(
                    "rollout metadata has repairable payload gaps: {error}"
                ))))
            } else {
                error
            }
        })?;
    outcome.unresolved_payloads = unresolved_payloads;
    if cache_guard.key.is_some() {
        cache_extraction_outcome(
            cache_guard,
            outcome.clone(),
            /*summary*/ None,
            payload_versions,
            /*summary_is_strict*/ false,
        )
        .await;
    }
    Ok((outcome, false))
}

/// Size of the buffered window over one rollout; large enough that typical lines
/// are classified in place while the scan stays bounded per concurrent rollout.
const METADATA_SCAN_BUFFER_BYTES: usize = 256 * 1024;

/// Enough lookahead for ordinary writer envelopes, not a record size limit.
const METADATA_RECORD_LOOKAHEAD_BYTES: usize = 1024;

pub(crate) struct RolloutMetadataScan {
    pub(crate) accumulator: RolloutMetadataAccumulator,
    pub(crate) thread_id: Option<ThreadId>,
    pub(crate) parse_errors: usize,
    pub(crate) unresolved_payloads: usize,
    pub(crate) cache_guard: ExtractionCacheGuard,
    pub(crate) payload_versions: Vec<PayloadDependencyVersion>,
}

/// True only for a rollout of the expected filename identity that yields no
/// readable session metadata: an unreadable or legacy reference, a corrupt or
/// torn record, or other records without any session metadata. Such a rollout
/// proves no identity, so its provisional row stays unavailable. A readable
/// session metadata record that names no agent is not unavailable when the scan
/// completes; lineage is then refused by the caller. The scan reads the whole
/// rollout, so an I/O or hard decode error anywhere in it, even after a readable
/// session metadata record, returns `Err`, as does an empty or whitespace-only
/// rollout ("empty session file"); cold-agent restore treats `Err` as
/// unavailable too.
/// This is an availability observation, never authority for agent lineage.
pub async fn has_unavailable_session_meta(
    rollout_path: &Path,
    expected_id: ThreadId,
) -> std::io::Result<bool> {
    let filename_id = rollout_path.file_name().and_then(|name| name.to_str())
        .and_then(compression::parse_rollout_file_name)
        .and_then(parse_timestamp_uuid_from_filename)
        .and_then(|(_, id)| ThreadId::from_string(&id.to_string()).ok());
    if filename_id != Some(expected_id) {
        return Ok(false);
    }
    let path = rollout_path.to_path_buf();
    let (stop, _scope) = BackfillReadStop::for_request();
    tokio::task::spawn_blocking(move || {
        let scan = scan_rollout_metadata(
            &path,
            "",
            /*populate_cache*/ false,
            Some(&stop),
            /*tolerate_unknown_record_types*/ true,
            |_, _| {},
        )?;
        Ok(!scan.accumulator.saw_first_session_meta)
    }).await.map_err(std::io::Error::other)?
}

/// Project one rollout into thread metadata on a blocking thread.
///
/// Thread metadata reads only the records named by
/// [`codex_state::rollout_item_affects_thread_metadata`], so everything else is
/// classified from its leading bytes and dropped without a JSON parse or a payload
/// read. Only a referenced `session_meta` body is ever hydrated: an unreadable tool
/// manifest, timing checkpoint or terminal event cannot change this projection and
/// is therefore not a payload gap.
pub(crate) fn scan_rollout_metadata(
    rollout_path: &Path,
    default_provider: &str,
    populate_cache: bool,
    stop: Option<&BackfillReadStop>,
    tolerate_unknown_record_types: bool,
    mut visit: impl FnMut(&RolloutItem, usize),
) -> std::io::Result<RolloutMetadataScan> {
    use std::io::BufRead;
    use std::io::Read;

    if let Some(stop) = stop {
        stop.check()?;
    }
    let (physical, file) = compression::open_rollout_file_with_retry(rollout_path)?;
    // Stamp the exact file being decoded, not a second open of its pathname.
    let cache_key = populate_cache
        .then(|| {
            ExtractionCacheKey::from_file(rollout_path, physical.clone(), default_provider, &file)
        })
        .flatten();
    let mut payload_versions = HashMap::new();
    let mut all_payload_versions_known = true;
    let backfill_read = stop.is_some_and(|stop| stop.runtime.is_some());
    let file = BackfillReader(file, stop);
    let input: Box<dyn Read + Send + '_> = if physical
        .extension()
        .is_some_and(|extension| extension == "zst")
    {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut reader =
        std::io::BufReader::with_capacity(METADATA_SCAN_BUFFER_BYTES, BackfillReader(input, stop));
    let mut decoder = crate::recorder::RolloutRecordDecoder::default();
    let mut accumulator = RolloutMetadataAccumulator::default();
    let mut unresolved_payloads = 0usize;
    let mut raw = Vec::new();
    let mut record_number = 0usize;
    let mut wire_format = compression::RolloutWireFormat::default();
    loop {
        if let Some(stop) = stop {
            stop.check()?;
        }
        raw.clear();
        if reader
            .by_ref()
            .take(METADATA_RECORD_LOOKAHEAD_BYTES as u64)
            .read_until(b'\n', &mut raw)?
            == 0
        {
            break;
        }
        let mut terminated = raw.last() == Some(&b'\n');
        let mut needs_parse = metadata_record_needs_parse(&raw);
        if !terminated && raw.len() == METADATA_RECORD_LOOKAHEAD_BYTES {
            if needs_parse {
                // The bounded prefix did not prove irrelevance. Keep the
                // whole line and classify again in case its header was split.
                reader.read_until(b'\n', &mut raw)?;
                terminated = raw.last() == Some(&b'\n');
                needs_parse = metadata_record_needs_parse(&raw);
            } else {
                // The classifier found a complete ignorable header. Drain
                // through the same reader so decode, I/O and stop errors still
                // propagate before this record is counted.
                reader.skip_until(b'\n')?;
            }
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            wire_format.advance_record();
            continue;
        }
        if !needs_parse {
            wire_format.advance_record();
            record_number = record_number.saturating_add(1);
            decoder.note_undecoded_record();
            accumulator.note_undecoded_record(rollout_path, default_provider);
            continue;
        }
        let text = compression::decode_rollout_line(std::mem::take(&mut raw));
        let wire_row = match wire_format.observe_line(&text) {
            Ok(row) => row,
            Err(error) => {
                return Err(metadata_decode_error(
                    error,
                    backfill_read,
                    unresolved_payloads,
                    all_payload_versions_known,
                    payload_versions.into_values(),
                ));
            }
        };
        if text.trim().is_empty() {
            continue;
        }
        record_number = record_number.saturating_add(1);
        // Chunked replay references use a different field order than the
        // ordinary writer prefix. They still occupy a physical record slot.
        let legacy = wire_row == compression::RolloutWireRow::Legacy;
        let detached_marker = wire_row == compression::RolloutWireRow::DetachedMarker;
        if legacy && crate::payload_artifact::is_context_replay_reference(&text) {
            decoder.note_undecoded_record();
            accumulator.note_undecoded_record(rollout_path, default_provider);
            continue;
        }
        let line = if detached_marker
            || (legacy && crate::payload_artifact::may_be_reference(&text))
        {
            if cache_key.is_some() || backfill_read {
                let versions = crate::payload_artifact::named_payload_version(&physical, &text);
                all_payload_versions_known &= !versions.is_empty();
                for version in versions {
                    // Repeated references share one dependency; keep the earliest
                    // observation so a repair during the scan cannot certify it.
                    payload_versions
                        .entry(version.path.clone())
                        .or_insert(version);
                }
            }
            match crate::payload_artifact::hydrate_line(&physical, text) {
                Ok(line) => line,
                Err(error) if detached_marker => {
                    return Err(std::io::Error::other(RepairablePayloadGap(
                        wire_format.invalid_record(error).to_string(),
                    )));
                }
                Err(error) => {
                    // The caller reports the repairable gap once per rollout; one
                    // missing artifact must not warn per record across a whole corpus.
                    tracing::debug!(path = %rollout_path.display(), %error, "unreadable session metadata payload");
                    unresolved_payloads = unresolved_payloads.saturating_add(1);
                    decoder.note_unreadable_record();
                    continue;
                }
            }
        } else {
            text
        };
        match decoder.decode(&line, terminated) {
            Ok(Some(item)) => {
                visit(&item, record_number);
                accumulator.push(item, rollout_path, default_provider);
            }
            Ok(None) => {}
            Err(error)
                if legacy && tolerate_unknown_record_types && is_unknown_record_type(&error, &line) =>
            {
                accumulator.note_undecoded_record(rollout_path, default_provider);
            }
            Err(error) => {
                return Err(metadata_decode_error(
                    error,
                    backfill_read,
                    unresolved_payloads,
                    all_payload_versions_known,
                    payload_versions.into_values(),
                ));
            }
        }
    }
    let thread_id = decoder.finish(rollout_path)?;
    Ok(RolloutMetadataScan {
        accumulator,
        thread_id,
        parse_errors: decoder.parse_errors(),
        unresolved_payloads,
        cache_guard: ExtractionCacheGuard { key: cache_key },
        payload_versions: payload_versions.into_values().collect(),
    })
}

fn metadata_decode_error(
    error: std::io::Error,
    backfill_read: bool,
    unresolved_payloads: usize,
    all_payload_versions_known: bool,
    payload_versions: impl Iterator<Item = PayloadDependencyVersion>,
) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::Unsupported
        && backfill_read
        && unresolved_payloads == 0
        && all_payload_versions_known
    {
        // Unlike the same I/O kind from the filesystem or decompressor, this
        // error is a decision by this build's wire parser or record decoder.
        return std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            UnsupportedRollout {
                error,
                dependencies: payload_versions.collect(),
            },
        );
    }
    error
}

/// A record whose own type this build does not know names nothing its projection reads, so
/// the thread still gets its row: another writer sharing this home, such as a different Codex
/// build, must not keep the index uncertified. Reconstruction keeps refusing such a rollout,
/// and an unknown value nested in a known record stays an error.
fn is_unknown_record_type(error: &std::io::Error, line: &str) -> bool {
    if error.kind() != std::io::ErrorKind::Unsupported {
        return false;
    }
    let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    record
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|record_type| {
            error
                .to_string()
                .contains(&format!("unknown variant `{record_type}`"))
        })
}

/// Whether a raw JSONL record can change thread metadata.
///
/// This recognizes only the exact shape the current writer emits; any other prefix,
/// including legacy records and unsupported format versions, keeps the canonical
/// decoder and its errors. Keep it in step with
/// [`codex_state::rollout_item_affects_thread_metadata`], and with the reference
/// candidates in `payload_artifact::is_artifact_candidate`.
fn metadata_record_needs_parse(line: &[u8]) -> bool {
    let Some((tag, rest)) = rollout_record_tag(line) else {
        return true;
    };
    match tag {
        b"response_item"
        | b"world_state"
        | b"compacted"
        | b"tool_manifest"
        | b"sampling_boundary"
        | b"reasoning_generation"
        | b"session_diagnostics"
        | b"context_replay"
        | b"inter_agent_communication"
        | b"inter_agent_communication_metadata"
        | b"additional_context_state" => false,
        b"event_msg" => event_record_needs_parse(rest),
        crate::payload_artifact::KIND_BYTES => reference_record_needs_parse(rest),
        _ => true,
    }
}

/// Splits the optional writer origin and item tag from a current record envelope.
pub(crate) fn rollout_record_tag(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = line.strip_prefix(br#"{"timestamp":""#)?;
    let rest = &rest[rest.iter().position(|byte| *byte == b'"')? + 1..];
    let rest = rest.strip_prefix(br#","format_version":"#)?;
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let version = std::str::from_utf8(&rest[..digits]).ok()?.parse::<u64>().ok()?;
    if version != 0
        && version != u64::from(codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION)
    {
        return None;
    }
    let mut rest = &rest[digits..];
    if let Some(origin) = rest.strip_prefix(br#","diagnostic_origin":{"id":""#) {
        let (_, origin) = take_string_field(origin, b"")?;
        let (_, origin) = take_string_field(origin, br#","thread_id":""#)?;
        let (_, mut origin) = take_string_field(origin, br#","timestamp":""#)?;
        for key in [br#","event_id":""#.as_slice(), br#","physical_attempt_id":""#.as_slice()] {
            if origin.starts_with(key) {
                (_, origin) = take_string_field(origin, key)?;
            }
        }
        rest = origin.strip_prefix(b"}")?;
    }
    take_string_field(rest, br#","type":""#)
}

/// Returns a JSON string value that cannot contain an escape, and what follows it.
fn take_string_field<'a>(input: &'a [u8], key: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let rest = input.strip_prefix(key)?;
    let end = rest.iter().position(|byte| *byte == b'"')?;
    let value = &rest[..end];
    (!value.iter().any(|byte| *byte == b'\\' || *byte < 0x20))
        .then_some((value, &rest[end + 1..]))
}

fn event_record_needs_parse(rest: &[u8]) -> bool {
    let Some((event, rest)) = take_string_field(rest, br#","payload":{"type":""#) else {
        return true;
    };
    match event {
        b"token_count"
        | b"user_message"
        | b"thread_goal_updated"
        | b"thread_settings_applied"
        | b"task_started"
        | b"turn_started" => true,
        b"item_completed" => completed_item_needs_parse(rest),
        _ => false,
    }
}

/// Completed items dominate rollout bytes, yet only a user message affects metadata.
fn completed_item_needs_parse(rest: &[u8]) -> bool {
    let Some((_, rest)) = take_string_field(rest, br#","thread_id":""#) else {
        return true;
    };
    let Some((_, rest)) = take_string_field(rest, br#","turn_id":""#) else {
        return true;
    };
    match take_string_field(rest, br#","item":{"type":""#) {
        Some((item, _)) => item == b"UserMessage",
        None => true,
    }
}

fn reference_record_needs_parse(rest: &[u8]) -> bool {
    let Some((_, rest)) = take_string_field(rest, br#","payload":{"sha256":""#) else {
        return true;
    };
    let Some(rest) = rest.strip_prefix(br#","bytes":"#) else {
        return true;
    };
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    match take_string_field(&rest[digits..], br#","item_type":""#) {
        // Writers offload only patch ends, terminal events, manifests and timing
        // checkpoints besides session metadata; none of those affect metadata.
        Some((b"tool_manifest" | b"sampling_boundary" | b"context_replay" | b"event_msg", _)) => false,
        _ => true,
    }
}

/// Extraction failed only after referenced payload artifacts were unreadable.
#[derive(Debug)]
struct RepairablePayloadGap(String);

impl std::fmt::Display for RepairablePayloadGap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RepairablePayloadGap {}

fn is_repairable_payload_gap(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
        .is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                RepairablePayloadGap,
            >,
        )
}

/// A filesystem identity in addition to the timestamps and length: a pathname,
/// mtime, and length can all survive an atomic replacement.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RolloutFileStamp {
    identity: (u64, u64),
    created: Option<SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    len: u64,
    modified: SystemTime,
}

impl RolloutFileStamp {
    fn from_file(_file: &File, metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
            use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the live file owns the handle; success initializes info.
            if unsafe { GetFileInformationByHandle(_file.as_raw_handle().cast(), info.as_mut_ptr()) }
                == 0
            {
                return None;
            }
            let info = unsafe { info.assume_init() };
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let identity = return None;
        Some(Self {
            identity,
            created: metadata.created().ok(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ExtractionCacheKey {
    path: PathBuf,
    physical_path: PathBuf,
    stamp: RolloutFileStamp,
    default_provider: String,
}

impl ExtractionCacheKey {
    fn from_file(
        rollout_path: &Path,
        physical_path: PathBuf,
        default_provider: &str,
        file: &File,
    ) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            path: rollout_path.to_path_buf(),
            physical_path,
            stamp: RolloutFileStamp::from_file(file, &metadata)?,
            default_provider: default_provider.to_string(),
        })
    }
}

#[derive(Default)]
struct ExtractionCache {
    entries: HashMap<ExtractionCacheKey, ExtractionCacheEntry>,
    order: VecDeque<ExtractionCacheKey>,
}

struct ExtractionCacheEntry {
    outcome: ExtractionOutcome,
    payload_versions: Vec<PayloadDependencyVersion>,
    summary: Option<crate::list::HeadTailSummary>,
    summary_is_strict: bool,
}

fn extraction_cache() -> &'static Mutex<ExtractionCache> {
    static CACHE: OnceLock<Mutex<ExtractionCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ExtractionCache::default()))
}

/// Snapshot only existing summary paths; callers must still perform normal
/// rollout-key and payload-version validation before reusing a value.
pub(crate) fn cached_summary_paths(default_provider: &str) -> HashSet<PathBuf> {
    extraction_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .iter()
        .filter(|(key, entry)| key.default_provider == default_provider && entry.summary.is_some())
        .map(|(key, _)| key.path.clone())
        .collect()
}

async fn extraction_cache_key(
    rollout_path: &Path,
    default_provider: &str,
) -> Option<ExtractionCacheKey> {
    let rollout_path = rollout_path.to_path_buf();
    let default_provider = default_provider.to_string();
    tokio::task::spawn_blocking(move || {
        let physical_path = compression::existing_rollout_path_blocking(&rollout_path)?;
        let file = File::open(&physical_path).ok()?;
        ExtractionCacheKey::from_file(&rollout_path, physical_path, &default_provider, &file)
    })
    .await
    .ok()?
}

pub(crate) struct ExtractionCacheGuard {
    key: Option<ExtractionCacheKey>,
}

pub(crate) async fn extraction_cache_guard(
    rollout_path: &Path,
    default_provider: &str,
) -> ExtractionCacheGuard {
    ExtractionCacheGuard {
        key: extraction_cache_key(rollout_path, default_provider).await,
    }
}

pub(crate) async fn cache_extraction_outcome(
    guard: ExtractionCacheGuard,
    outcome: ExtractionOutcome,
    summary: Option<crate::list::HeadTailSummary>,
    payload_versions: Vec<PayloadDependencyVersion>,
    summary_is_strict: bool,
) {
    let Some(key) = guard.key else {
        return;
    };
    // Sidecars are independent inputs. Check the streaming reader's pre-read
    // receipts without holding the cache mutex across filesystem work.
    let payloads_unchanged = payload_versions.is_empty()
        || crate::payload_artifact::payload_versions_match(&payload_versions).await;
    let Some(current_key) = extraction_cache_key(&key.path, &key.default_provider).await else {
        return;
    };
    if current_key != key {
        return;
    }
    let mut cache = extraction_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A metadata-only extraction doesn't own the richer head summary. Preserve
    // a concurrently admitted summary (and its independently checked receipts).
    if summary.is_none() && cache.entries.get(&key).is_some_and(|entry| entry.summary.is_some()) {
        return;
    }
    cache.entries.retain(|candidate, _| {
        candidate.path != key.path || candidate.default_provider != key.default_provider
    });
    cache.order.retain(|candidate| {
        candidate.path != key.path || candidate.default_provider != key.default_provider
    });
    // Payload artifacts can be repaired without changing the rollout cache key.
    // Retire any earlier snapshot, but do not retain this incomplete projection.
    if outcome.parse_errors != 0 || outcome.unresolved_payloads != 0 || !payloads_unchanged {
        return;
    }
    cache.order.push_back(key.clone());
    cache.entries.insert(
        key,
        ExtractionCacheEntry {
            outcome,
            payload_versions,
            summary,
            summary_is_strict,
        },
    );
    while cache.order.len() > EXTRACTION_CACHE_CAPACITY {
        if let Some(evicted) = cache.order.pop_front() {
            cache.entries.remove(&evicted);
        }
    }
}

pub(crate) async fn cached_head_summary(
    guard: &ExtractionCacheGuard,
    require_strict: bool,
) -> Option<crate::list::HeadTailSummary> {
    let key = guard.key.as_ref()?;
    let (summary, dependencies) = {
        let cache = extraction_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache.entries.get(key)?;
        if require_strict && !entry.summary_is_strict {
            return None;
        }
        (entry.summary.clone()?, entry.payload_versions.clone())
    };
    (dependencies.is_empty() || crate::payload_artifact::payload_versions_match(&dependencies).await)
        .then_some(summary)
}

async fn cached_extraction_outcome(
    rollout_path: &Path,
    default_provider: &str,
) -> Option<ExtractionOutcome> {
    let key = extraction_cache_key(rollout_path, default_provider).await?;
    let (outcome, dependencies) = {
        let cache = extraction_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache.entries.get(&key)?;
        (entry.outcome.clone(), entry.payload_versions.clone())
    };
    (dependencies.is_empty() || crate::payload_artifact::payload_versions_match(&dependencies).await)
        .then_some(outcome)
}

#[derive(Default)]
pub(crate) struct RolloutMetadataAccumulator {
    metadata: Option<codex_state::ThreadMetadata>,
    reducer: Option<ThreadMetadataRolloutReducer>,
    has_metadata_builder: bool,
    parent_thread_id: Option<ThreadId>,
    saw_item: bool,
    saw_first_session_meta: bool,
    has_canonical_session_meta: bool,
    persisted_recency_at: bool,
}

impl RolloutMetadataAccumulator {
    /// A record classified as irrelevant still proves the rollout is not empty.
    fn note_undecoded_record(&mut self, rollout_path: &Path, default_provider: &str) {
        self.begin_projection(rollout_path, default_provider);
    }

    fn begin_projection(&mut self, rollout_path: &Path, default_provider: &str) {
        self.saw_item = true;
        if self.metadata.is_none() {
            let builder = builder_from_items(&[], rollout_path);
            self.has_metadata_builder = builder.is_some();
            // A late SessionMeta may supply the identity for a nonstandard filename.
            // Until then, fold events into a provisional projection instead of
            // retaining arbitrarily many user messages and settings snapshots.
            let builder = builder.unwrap_or_else(|| {
                ThreadMetadataBuilder::new(
                    ThreadId::new(),
                    rollout_path.to_path_buf(),
                    DateTime::<Utc>::UNIX_EPOCH,
                    SessionSource::default(),
                )
            });
            self.metadata = Some(builder.build(default_provider));
            self.reducer = Some(ThreadMetadataRolloutReducer::default());
        }
    }

    pub(crate) fn push(&mut self, item: RolloutItem, rollout_path: &Path, default_provider: &str) {
        self.begin_projection(rollout_path, default_provider);
        if let RolloutItem::SessionMeta(meta_line) = &item
            && !self.saw_first_session_meta
        {
            self.saw_first_session_meta = true;
            if let Some(builder) = builder_from_session_meta(meta_line, rollout_path) {
                self.parent_thread_id = builder.parent_thread_id;
                let mut canonical = builder.build(default_provider);
                if let Some(projected) = self.metadata.take() {
                    // Before the first SessionMeta, only these non-setting
                    // fields can change. The reducer retains settings in order.
                    canonical.title = projected.title;
                    canonical.preview = projected.preview;
                    canonical.first_user_message = projected.first_user_message;
                    canonical.tokens_used = projected.tokens_used;
                    if self.persisted_recency_at {
                        canonical.recency_at = projected.recency_at;
                    }
                }
                self.metadata = Some(canonical);
                self.has_metadata_builder = true;
                self.has_canonical_session_meta = true;
            }
        }
        if codex_state::latest_rollout_recency_at(std::slice::from_ref(&item)).is_some() {
            self.persisted_recency_at = true;
        }
        if let (Some(projected), Some(streaming_reducer)) =
            (self.metadata.as_mut(), self.reducer.as_mut())
        {
            streaming_reducer.apply_item(projected, &item);
        }
    }

    pub(crate) async fn finish(
        self,
        rollout_path: &Path,
        default_provider: &str,
        parse_errors: usize,
    ) -> anyhow::Result<ExtractionOutcome> {
        if !self.saw_item {
            return Err(anyhow::anyhow!(
                "empty session file: {}",
                rollout_path.display()
            ));
        }

        let mut metadata = self
            .metadata
            .filter(|_| self.has_metadata_builder)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "rollout missing metadata builder: {}",
                    rollout_path.display()
                )
            })?;
        let reducer = self.reducer.ok_or_else(|| {
            anyhow::anyhow!(
                "rollout metadata projection is missing its reducer: {}",
                rollout_path.display()
            )
        })?;
        reducer.finish(&mut metadata, default_provider);
        if let Some(updated_at) = file_modified_time_utc(rollout_path).await {
            metadata.updated_at = updated_at;
            if !self.persisted_recency_at {
                metadata.recency_at = updated_at;
            }
        }
        Ok(ExtractionOutcome {
            metadata,
            parent_thread_id: self.parent_thread_id,
            has_canonical_session_meta: self.has_canonical_session_meta,
            parse_errors,
            unresolved_payloads: 0,
        })
    }
}



/// Preserve the state owner's existing optimistic preflight and additionally
/// require physical identity before reusing a result in this runtime's memo.
#[derive(Debug, Eq, PartialEq)]
struct RolloutSourceVersion {
    state_version: (PathBuf, u64, Option<SystemTime>),
    stamp: Option<RolloutFileStamp>,
}

async fn backfill_source_version(path: &Path) -> std::io::Result<RolloutSourceVersion> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (physical, file) = compression::open_rollout_file_with_retry(&path)?;
        let metadata = file.metadata()?;
        let stamp = RolloutFileStamp::from_file(&file, &metadata);
        let modified = stamp
            .as_ref()
            .map(|stamp| stamp.modified)
            .or_else(|| metadata.modified().ok());
        Ok(RolloutSourceVersion {
            state_version: (physical, metadata.len(), modified),
            stamp,
        })
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Outcomes one runtime already reconciled, keyed by discovered rollout path.
///
/// Reuse requires an unchanged physical source. A provisional or unsupported
/// result also requires its independently mutable payload dependencies to match.
#[derive(Default)]
pub(crate) struct BackfillMemo {
    entries: HashMap<PathBuf, BackfillMemoEntry>,
    last_pass: Option<PassRemainder>,
    discovery: Option<BackfillDiscovery>,
    reported_payload_gaps: usize,
}

struct BackfillDiscovery {
    home: PathBuf,
    pending: Vec<(PathBuf, bool)>,
    current: Option<(tokio::fs::ReadDir, bool)>,
    entry: Option<(tokio::fs::DirEntry, bool)>,
    paths: std::collections::BTreeMap<String, BackfillRolloutPath>,
    failed: bool,
}

/// What a pass that claimed the backfill lease left unsettled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassRemainder {
    /// Every rollout after the checkpoint settled with complete metadata coverage.
    Settled,
    /// Discovery retained a traversal cursor after a bounded slice. The caller
    /// may continue with this memo while its overall deadline permits.
    DiscoveryPending,
    /// The bounded pass stopped with work left; its checkpoint is durable.
    Stopped,
    /// A failure a retry may resolve remains.
    Unresolved,
}

struct BackfillMemoEntry {
    source: RolloutSourceVersion,
    outcome: BackfillMemoOutcome,
    observed_at: std::time::Instant,
}

#[derive(Debug)]
struct UnsupportedRollout {
    error: std::io::Error,
    dependencies: Vec<PayloadDependencyVersion>,
}

impl std::fmt::Display for UnsupportedRollout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for UnsupportedRollout {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

fn unsupported_rollout_dependencies(error: &anyhow::Error) -> Option<&[PayloadDependencyVersion]> {
    error
        .downcast_ref::<std::io::Error>()?
        .get_ref()?
        .downcast_ref::<UnsupportedRollout>()
        .map(|failure| failure.dependencies.as_slice())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackfillMemoStatus {
    Settled,
    PayloadGap,
    MissingCanonicalMetadata,
    Unsupported,
}

enum BackfillMemoOutcome {
    /// Reconciled with canonical session metadata.
    Settled,
    /// The rollout cannot prove a canonical identity or parent at this revision.
    MissingCanonicalMetadata,
    /// Indexed provisionally with an unreadable session metadata payload. It cannot
    /// certify lineage or advance the checkpoint. Retry when the rollout or its
    /// payload dependencies change; `None` until a confirming read stamps them.
    PayloadGap(Option<Vec<PayloadDependencyVersion>>),
    /// Unsupported by this binary; do not advance coverage through it.
    Unsupported(Vec<PayloadDependencyVersion>),
}

impl BackfillMemo {
    /// Returns the last disposition only while its inputs still match.
    async fn reusable_outcome(
        &self,
        path: &Path,
        source: &RolloutSourceVersion,
    ) -> Option<BackfillMemoStatus> {
        source.stamp.as_ref()?;
        let entry = self.entries.get(path).filter(|entry| entry.source == *source)?;
        match &entry.outcome {
            BackfillMemoOutcome::Settled => Some(BackfillMemoStatus::Settled),
            BackfillMemoOutcome::MissingCanonicalMetadata => {
                Some(BackfillMemoStatus::MissingCanonicalMetadata)
            }
            BackfillMemoOutcome::PayloadGap(Some(dependencies)) => {
                if entry.observed_at.elapsed() >= std::time::Duration::from_secs(30) {
                    return None;
                }
                crate::payload_artifact::payload_versions_match(dependencies)
                    .await
                    .then_some(BackfillMemoStatus::PayloadGap)
            }
            BackfillMemoOutcome::PayloadGap(None) => None,
            BackfillMemoOutcome::Unsupported(dependencies) => {
                (dependencies.is_empty()
                    || crate::payload_artifact::payload_versions_match(dependencies).await)
                    .then_some(BackfillMemoStatus::Unsupported)
            }
        }
    }

    /// A gap already seen at this exact rollout version: the rollout has stopped
    /// changing, so stamping its payloads now lets the next read confirm the gap.
    fn payload_gap_at(&self, path: &Path, source: &RolloutSourceVersion) -> bool {
        source.stamp.is_some()
            && self.entries.get(path).is_some_and(|entry| {
                entry.source == *source && matches!(entry.outcome, BackfillMemoOutcome::PayloadGap(_))
            })
    }

    /// What the latest [`backfill_sessions_until`] call left unsettled; `None`
    /// when that call did not claim the lease and run a pass.
    pub(crate) fn last_pass_remainder(&self) -> Option<PassRemainder> {
        self.last_pass
    }
}

/// Work done by one backfill pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillPassReport {
    /// Rollouts whose history this pass read.
    pub(crate) extracted: usize,
    /// Rollouts whose earlier outcome was kept because nothing it read changed.
    pub(crate) unchanged: usize,
}

/// One rollout's independent read work within a backfill pass.
enum BackfillRead {
    SourceUnavailable,
    AuthorityUnavailable,
    Unchanged {
        source_version: RolloutSourceVersion,
        status: BackfillMemoStatus,
    },
    Read {
        source_version: RolloutSourceVersion,
        gap_dependencies: Option<Vec<PayloadDependencyVersion>>,
        expected: Option<codex_state::ThreadMetadata>,
        extraction: anyhow::Result<ExtractionOutcome>,
    },
}

/// A rollout's stamps and row snapshot, taken before its history is read.
struct BackfillReadStart {
    source_version: RolloutSourceVersion,
    gap_dependencies: Option<Vec<PayloadDependencyVersion>>,
    expected: Option<codex_state::ThreadMetadata>,
}

/// Everything a read needs from the database, awaited on the pass's own task. An in-flight read
/// advances only while the pass polls it, so one waiting on a pooled connection would keep it
/// through the pass's writes: enough of them exhaust the pool, the pass cannot write, and every
/// state DB user waits out the pool's acquire timeout.
async fn start_backfill_read(
    runtime: &codex_state::StateRuntime,
    rollout: &BackfillRolloutPath,
    memo: &BackfillMemo,
    stop: &BackfillReadStop,
) -> Result<BackfillReadStart, BackfillRead> {
    let Ok(source_version) = backfill_source_version(&rollout.path).await else {
        return Err(BackfillRead::SourceUnavailable);
    };
    if let Some(status) = memo.reusable_outcome(&rollout.path, &source_version).await {
        return Err(BackfillRead::Unchanged {
            source_version,
            status,
        });
    }
    // Stamp a known gap's payloads before reading it again, so a payload that
    // appears during or after this read is still a change for the next pass.
    let gap_dependencies = if memo.payload_gap_at(&rollout.path, &source_version) {
        crate::payload_artifact::named_payload_versions_for_backfill(
            &source_version.state_version.0,
            stop.clone(),
        )
        .await
        .ok()
    } else {
        None
    };
    let Ok(expected) = expected_thread_metadata_for_rollout(runtime, &rollout.path).await else {
        return Err(BackfillRead::AuthorityUnavailable);
    };
    Ok(BackfillReadStart {
        source_version,
        gap_dependencies,
        expected,
    })
}

async fn finish_backfill_read(
    start: Result<BackfillReadStart, BackfillRead>,
    rollout: &BackfillRolloutPath,
    default_provider: &str,
    stop: BackfillReadStop,
) -> BackfillRead {
    let start = match start {
        Ok(start) => start,
        Err(read) => return read,
    };
    let extraction =
        extract_metadata_inner(&rollout.path, default_provider, false, Some(stop))
            .await
            .map(|(outcome, _cache_hit)| outcome);
    BackfillRead::Read {
        extraction,
        source_version: start.source_version,
        gap_dependencies: start.gap_dependencies,
        expected: start.expected,
    }
}

fn apply_backfill_memo_updates(
    memo: &mut BackfillMemo,
    updates: &mut Vec<(PathBuf, Option<BackfillMemoEntry>)>,
) {
    for (path, entry) in updates.drain(..) {
        match entry {
            Some(entry) => {
                memo.entries.insert(path, entry);
            }
            None => {
                memo.entries.remove(&path);
            }
        }
    }
}

/// Backfill rollout metadata into SQLite under the shared worker lease.
///
/// At the soft deadline, stop admitting work and cancel speculative read-ahead.
/// Only the oldest in-flight rollout may overrun; it must finish to advance the
/// contiguous watermark without starving large rollouts. Shutdown still cancels
/// every cooperative read. The stopped pass checkpoints and releases its claim.
pub(crate) async fn backfill_sessions_until(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    default_provider: &str,
    backfill_lease_seconds: i64,
    memo: &mut BackfillMemo,
    stop_at: tokio::time::Instant,
) -> BackfillPassReport {
    let read_scope = BackfillReadScope(BackfillReadStop {
        runtime: Some(runtime.clone()),
        abandoned: Arc::new(AtomicBool::new(false)),
            speculative_cancel: None,
    });
    let mut should_stop = || read_scope.0.requested() || tokio::time::Instant::now() >= stop_at;
    memo.last_pass = None;
    let metric_client = codex_otel::global();
    let timer = metric_client
        .as_ref()
        .and_then(|otel| otel.start_timer(DB_METRIC_BACKFILL_DURATION_MS, &[]).ok());
    let finish_early = |timer: Option<codex_otel::Timer>| async move {
        if let Some(timer) = timer {
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(error) = timer.finish(&[]) {
                    tracing::error!(%error, "backfill duration metric failed");
                }
            })
            .await;
        }
        BackfillPassReport::default()
    };
    let backfill_state = match runtime.get_backfill_state().await {
        Ok(state) => state,
        Err(err) => {
            warn!(
                "failed to read backfill state at {}: {err}",
                codex_home.display()
            );
            BackfillState::default()
        }
    };
    if backfill_state.status == BackfillStatus::Complete {
        return finish_early(timer).await;
    }
    let claim = match runtime.claim_backfill(backfill_lease_seconds).await {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            info!("state db backfill already running at {}; skipping duplicate worker", codex_home.display());
            return finish_early(timer).await;
        }
        Err(err) => {
            warn!(
                "failed to claim backfill worker at {}: {err}",
                codex_home.display()
            );
            return finish_early(timer).await;
        }
    };
    let heartbeat = BackfillHeartbeat::start(
        runtime.clone(),
        claim.clone(),
        backfill_lease_seconds,
        read_scope.0.clone(),
    );
    let backfill_state = BackfillState {
        status: BackfillStatus::Running,
        last_watermark: claim.last_watermark.clone(),
        ..Default::default()
    };

    let discovery = match &mut memo.discovery {
        Some(discovery) if discovery.home == codex_home => discovery,
        slot => slot.insert(BackfillDiscovery::new(codex_home)),
    };
    let completed = discovery.advance(&mut should_stop).await;
    let Some(discovery) = memo.discovery.take_if(|_| completed) else {
        // A partial tree cannot certify a contiguous durable watermark. Retain
        // the in-memory traversal but release the cross-process claim promptly.
        memo.last_pass = Some(PassRemainder::DiscoveryPending);
        drop(heartbeat);
        if let Err(error) = runtime.release_backfill_claim(&claim).await {
            warn!(%error, "failed to release paused rollout discovery claim");
        }
        return finish_early(timer).await;
    };
    let mut unresolved_failures = discovery.failed;
    let mut rollout_paths = discovery.paths.into_values().collect::<Vec<_>>();
    if !unresolved_failures {
        // Rollouts that moved or disappeared are read again under their new paths.
        let discovered = rollout_paths
            .iter()
            .map(|rollout| rollout.path.as_path())
            .collect::<HashSet<_>>();
        memo.entries
            .retain(|path, _| discovered.contains(path.as_path()));
    }
    if let Some(last_watermark) = backfill_state.last_watermark.as_deref() {
        rollout_paths.retain(|entry| entry.watermark.as_str() > last_watermark);
    }

    let mut stats = BackfillStats {
        scanned: 0,
        upserted: 0,
        failed: 0,
    };
    let mut contiguous_watermark = backfill_state.last_watermark.clone();
    let mut checkpointed_watermark = backfill_state.last_watermark.clone();
    let mut last_checkpoint = std::time::Instant::now();
    let mut stopped = false;
    let mut report = BackfillPassReport::default();
    let mut payload_gaps = 0usize;
    let mut coverage_revoked = false;
    let mut memo_updates: Vec<(PathBuf, Option<BackfillMemoEntry>)> = Vec::new();
    let parallelism = std::thread::available_parallelism()
        .map_or(2, |threads| threads.get() / 2)
        .clamp(2, MAX_CONCURRENT_BACKFILL_READS);
    'batches: for batch in rollout_paths.chunks(BACKFILL_BATCH_SIZE) {
        {
            // Reading is independent per rollout and dominates a pass. Results
            // still apply strictly in watermark order below.
            let memo_view = &*memo;
            let mut unread = batch.iter().enumerate();
            let mut attempts = futures::stream::FuturesUnordered::new();
            let mut ready = HashMap::new();
            let mut attempt_cancels = HashMap::<usize, Arc<AtomicBool>>::new();
            let deadline = tokio::time::sleep_until(stop_at);
            tokio::pin!(deadline);
            let mut soft_overrun = false;
            // Refill from out-of-order completions while the earliest read runs,
            // but cap the combined in-flight/completed window independently of
            // history size. Only the read stage owns concurrent futures.
            let read_ahead = parallelism * 2;
            for (index, rollout) in batch.iter().enumerate() {
                if should_stop() {
                    stopped = true;
                    break 'batches;
                }
                if last_checkpoint.elapsed() >= BACKFILL_CHECKPOINT_INTERVAL {
                    last_checkpoint = std::time::Instant::now();
                    if contiguous_watermark != checkpointed_watermark
                        && let Some(watermark) = contiguous_watermark.as_deref()
                    {
                        if let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await {
                            unresolved_failures = true;
                            warn!(
                                "failed to checkpoint backfill at {}: {err}",
                                codex_home.display()
                            );
                            break 'batches;
                        }
                        checkpointed_watermark = contiguous_watermark.clone();
                    }
                }
                let (attempt, buffered) = loop {
                    while attempts.len() < parallelism
                        && attempts.len() + ready.len() < read_ahead
                        && ((attempts.is_empty() && ready.is_empty()) || !should_stop())
                        && let Some((next_index, next)) = unread.next()
                    {
                        let start =
                            start_backfill_read(runtime, next, memo_view, &read_scope.0).await;
                        if read_scope.0.requested() {
                            stopped = true;
                            break 'batches;
                        }
                        let mut stop = read_scope.0.clone();
                        let cancel = Arc::new(AtomicBool::new(false));
                        stop.speculative_cancel = Some(cancel.clone());
                        attempt_cancels.insert(next_index, cancel);
                        attempts.push(async move {
                            let attempt =
                                finish_backfill_read(start, next, default_provider, stop).await;
                            (next_index, attempt)
                        });
                    }
                    if let Some(attempt) = ready.remove(&index) {
                        break (attempt, true);
                    }
                    let completed = tokio::select! {
                        biased;
                        () = &mut deadline, if !soft_overrun => {
                            soft_overrun = true;
                            for (&pending_index, cancel) in &attempt_cancels {
                                if pending_index != index {
                                    cancel.store(true, Ordering::Relaxed);
                                }
                            }
                            tracing::debug!(
                                "rollout backfill soft budget elapsed; settling only its ordered head"
                            );
                            continue;
                        }
                        completed = attempts.next() => completed,
                    };
                    // A cancelled scan did not observe the whole rollout: do not
                    // count it as a failure or advance the watermark past it.
                    if read_scope.0.requested() {
                        stopped = true;
                        break 'batches;
                    }
                    let Some((finished_index, attempt)) = completed else {
                        unresolved_failures = true;
                        warn!("backfill read queue exhausted before its next ordered result");
                        break 'batches;
                    };
                    attempt_cancels.remove(&finished_index);
                    if finished_index == index {
                        break (attempt, false);
                    }
                    if !soft_overrun {
                        ready.insert(finished_index, attempt);
                    }
                };
                // Read-ahead can leave a completed result waiting behind other
                // paths. Recheck identity at application, not in the read task.
                let recheck_source = match &attempt {
                    BackfillRead::Read { source_version, .. } => Some(source_version),
                    BackfillRead::Unchanged { source_version, .. } if buffered => {
                        Some(source_version)
                    }
                    _ => None,
                };
                let attempt = if let Some(source_version) = recheck_source
                    && source_version.stamp.is_some()
                    && !backfill_source_version(&rollout.path)
                        .await
                        .is_ok_and(|current| current == *source_version)
                {
                    BackfillRead::SourceUnavailable
                } else {
                    attempt
                };
                if read_scope.0.requested() {
                    stopped = true;
                    break 'batches;
                }
                stats.scanned = stats.scanned.saturating_add(1);
                let metadata_gap = match &attempt {
                    BackfillRead::Unchanged { status, .. } => {
                        matches!(
                            status,
                            BackfillMemoStatus::PayloadGap
                                | BackfillMemoStatus::MissingCanonicalMetadata
                        )
                    }
                    BackfillRead::Read { extraction: Ok(outcome), .. } => {
                        outcome.unresolved_payloads != 0 || !outcome.has_canonical_session_meta
                    }
                    BackfillRead::Read { extraction: Err(err), .. } => {
                        is_repairable_payload_gap(err)
                            || err.downcast_ref::<std::io::Error>()
                                .is_none_or(|err| err.kind() == std::io::ErrorKind::InvalidData)
                    }
                    _ => false,
                };
                // Revoke before publishing a provisional row, not at the end of a
                // potentially long pass. Readers may otherwise trust incomplete lineage.
                if metadata_gap && !coverage_revoked {
                    if let Err(err) = runtime.invalidate_backfill_coverage(&claim).await {
                        stats.failed = stats.failed.saturating_add(1);
                        unresolved_failures = true;
                        warn!("failed to invalidate incomplete thread index coverage: {err}");
                        break 'batches;
                    }
                    coverage_revoked = true;
                }
                let (source_version, gap_dependencies, expected, extraction) = match attempt {
                    BackfillRead::SourceUnavailable | BackfillRead::AuthorityUnavailable => {
                        memo_updates.push((rollout.path.clone(), None));
                        stats.failed = stats.failed.saturating_add(1);
                        unresolved_failures = true;
                        continue;
                    }
                    // Re-reading unchanged inputs reproduces the same outcome, so keep it.
                    BackfillRead::Unchanged { status, .. } => {
                        report.unchanged = report.unchanged.saturating_add(1);
                        if status != BackfillMemoStatus::Settled {
                            if status == BackfillMemoStatus::PayloadGap {
                                payload_gaps = payload_gaps.saturating_add(1);
                            }
                            stats.failed = stats.failed.saturating_add(1);
                            unresolved_failures = true;
                        }
                        if !unresolved_failures {
                            contiguous_watermark = Some(rollout.watermark.clone());
                        }
                        continue;
                    }
                    BackfillRead::Read {
                        source_version,
                        gap_dependencies,
                        expected,
                        extraction,
                    } => (source_version, gap_dependencies, expected, extraction),
                };
                report.extracted = report.extracted.saturating_add(1);
                let (settled, remembered) = match extraction {
                    Ok(outcome) => {
                        if outcome.parse_errors > 0
                            && let Some(ref metric_client) = metric_client
                        {
                            let metric_client = metric_client.clone();
                            let parse_errors = outcome.parse_errors as i64;
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = metric_client.counter(
                                    DB_ERROR_METRIC,
                                    parse_errors,
                                    &[("stage", "backfill_sessions")],
                                );
                            })
                            .await;
                        }
                        let recoverable_gap = outcome.unresolved_payloads != 0;
                        let has_canonical_session_meta = outcome.has_canonical_session_meta;
                        let parent_thread_id = outcome.parent_thread_id;
                        let mut metadata = outcome.metadata;
                        metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
                        if let Ok(Some(existing_metadata)) = runtime.get_thread(metadata.id).await {
                            metadata.prefer_existing_git_info(&existing_metadata);
                            metadata.prefer_existing_explicit_title(&existing_metadata);
                        }
                        if rollout.archived && metadata.archived_at.is_none() {
                            let fallback_archived_at = metadata.updated_at;
                            metadata.archived_at = file_modified_time_utc(&rollout.path)
                                .await
                                .or(Some(fallback_archived_at));
                        }
                        let reconciled = match prepare_reconciliation_source_fence(
                            source_version.state_version.clone(),
                            source_version.stamp.clone(),
                        )
                        .await
                        {
                            Ok(source_fence) => runtime.reconcile_backfill_thread_metadata(
                                &claim,
                                &metadata,
                                expected.as_ref(),
                                source_fence,
                                parent_thread_id,
                            )
                            .await,
                            Err(error) => Err(error),
                        };
                        if let Err(err) = reconciled {
                            warn!("failed to reconcile rollout {}: {err}", rollout.path.display());
                            (false, None)
                        } else {
                            stats.upserted = stats.upserted.saturating_add(1);
                            // A provisional row keeps the rollout listed, but missing session
                            // metadata may hide a parent edge. It cannot certify coverage.
                            if recoverable_gap {
                                (false, Some(BackfillMemoOutcome::PayloadGap(gap_dependencies)))
                            } else if !has_canonical_session_meta {
                                (false, Some(BackfillMemoOutcome::MissingCanonicalMetadata))
                            } else {
                                (true, Some(BackfillMemoOutcome::Settled))
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "failed to extract rollout {}: {err}",
                            rollout.path.display()
                        );
                        // Even a permanent decode failure is not evidence of
                        // complete lineage. Retain a memo for stable invalid
                        // input, without advancing the contiguous checkpoint.
                        let retryable_io = err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|err| err.kind() != std::io::ErrorKind::InvalidData);
                        if !retryable_io {
                            (false, Some(BackfillMemoOutcome::MissingCanonicalMetadata))
                        } else if is_repairable_payload_gap(&err) {
                            (false, Some(BackfillMemoOutcome::PayloadGap(gap_dependencies)))
                        } else if let Some(dependencies) = unsupported_rollout_dependencies(&err) {
                            (false, Some(BackfillMemoOutcome::Unsupported(dependencies.to_vec())))
                        } else {
                            (false, None)
                        }
                    }
                };
                if matches!(remembered, Some(BackfillMemoOutcome::PayloadGap(_))) {
                    payload_gaps = payload_gaps.saturating_add(1);
                }
                memo_updates.push((
                    rollout.path.clone(),
                    remembered.filter(|_| source_version.stamp.is_some()).map(|outcome| {
                        BackfillMemoEntry {
                            source: source_version,
                            outcome,
                            observed_at: std::time::Instant::now(),
                        }
                    }),
                ));
                if settled {
                    if !unresolved_failures {
                        contiguous_watermark = Some(rollout.watermark.clone());
                    }
                } else {
                    stats.failed = stats.failed.saturating_add(1);
                    unresolved_failures = true;
                }
            }
        }
        apply_backfill_memo_updates(memo, &mut memo_updates);

        if contiguous_watermark != checkpointed_watermark
            && let Some(watermark) = contiguous_watermark.as_deref()
        {
            if let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await {
                unresolved_failures = true;
                warn!(
                    "failed to checkpoint backfill at {}: {err}",
                    codex_home.display()
                );
                break;
            } else {
                checkpointed_watermark = contiguous_watermark.clone();
            }
        }
    }
    apply_backfill_memo_updates(memo, &mut memo_updates);
    stopped |= read_scope.0.requested();
    // A stopped run skipped its batch checkpoint; save the contiguous progress so the next
    // claim resumes after it instead of rescanning the batch.
    if stopped
        && contiguous_watermark != checkpointed_watermark
        && let Some(watermark) = contiguous_watermark.as_deref()
        && let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await
    {
        warn!(
            "failed to checkpoint stopped backfill at {}: {err}",
            codex_home.display()
        );
    }
    stopped |= read_scope.0.requested();
    // Dropped queue entries may still own a blocking scan. Stop those before
    // handing back the claim or awaiting final metric emission.
    read_scope.0.abandon();
    drop(heartbeat);
    if unresolved_failures || stopped {
        if stopped {
            info!(
                "state db backfill paused at {}; a later worker resumes from its checkpoint",
                codex_home.display()
            );
        }
        if let Err(err) = runtime.release_backfill_claim(&claim).await {
            warn!(
                "failed to release incomplete backfill at {}: {err}",
                codex_home.display()
            );
        }
    } else if let Err(err) = runtime
        .complete_backfill_claim(&claim, contiguous_watermark.as_deref())
        .await
    {
        unresolved_failures = true;
        warn!(
            "failed to mark backfill complete at {}: {err}",
            codex_home.display()
        );
        if let Err(pending_err) = runtime.release_backfill_claim(&claim).await {
            warn!(
                "failed to release backfill after completion error at {}: {pending_err}",
                codex_home.display()
            );
        }
    }
    // Provisional rows are usable for listing, not proof of complete lineage.
    if !stopped && payload_gaps != memo.reported_payload_gaps {
        memo.reported_payload_gaps = payload_gaps;
        if payload_gaps > 0 {
            warn!(
                "{payload_gaps} rollouts at {} have unreadable session metadata payloads; rows are provisional and thread index coverage remains uncertified",
                codex_home.display()
            );
        }
    }
    memo.last_pass = Some(if stopped {
        PassRemainder::Stopped
    } else if unresolved_failures {
        PassRemainder::Unresolved
    } else {
        PassRemainder::Settled
    });

    info!(
        "state db backfill scanned={}, extracted={}, unchanged={}, upserted={}, failed={}, payload_gaps={}",
        stats.scanned, report.extracted, report.unchanged, stats.upserted, stats.failed, payload_gaps
    );
    if metric_client.is_some() || timer.is_some() {
        // SDK instrument creation and measurement may take shared SDK locks or
        // invoke configured tracing subscribers. Keep these synchronous operations
        // off the executor that drives embedded archive/startup backfill.
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(metric_client) = metric_client {
                let _ = metric_client.counter(
                    DB_METRIC_BACKFILL,
                    stats.upserted as i64,
                    &[("status", "upserted")],
                );
                let _ = metric_client.counter(
                    DB_METRIC_BACKFILL,
                    stats.failed as i64,
                    &[("status", "failed")],
                );
            }
            if let Some(timer) = timer {
                let status = if stats.failed == 0 {
                    "success"
                } else if stats.upserted == 0 {
                    "failed"
                } else {
                    "partial_failure"
                };
                if let Err(error) = timer.finish(&[("status", status)]) {
                    tracing::error!(%error, "backfill duration metric failed");
                }
            }
        })
        .await;
    }
    report
}

#[derive(Debug, Clone)]
struct BackfillRolloutPath {
    watermark: String,
    path: PathBuf,
    archived: bool,
}

fn backfill_watermark_for_path(codex_home: &Path, path: &Path) -> String {
    path.strip_prefix(codex_home)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = compression::file_modified_time(path).await.ok()??;
    DateTime::<Utc>::from_timestamp(modified.unix_timestamp(), modified.nanosecond())
}

fn parse_timestamp_to_utc(ts: &str) -> Option<DateTime<Utc>> {
    const FILENAME_TS_FORMAT: &str = "%Y-%m-%dT%H-%M-%S";
    if let Ok(naive) = NaiveDateTime::parse_from_str(ts, FILENAME_TS_FORMAT) {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
        return dt.with_nanosecond(0);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(ts) {
        return Some(dt.with_timezone(&Utc));
    }
    None
}

impl BackfillDiscovery {
    fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            pending: vec![(home.join(SESSIONS_SUBDIR), false), (home.join(ARCHIVED_SESSIONS_SUBDIR), true)],
            current: None,
            entry: None,
            paths: std::collections::BTreeMap::new(),
            failed: false,
        }
    }

    async fn advance(&mut self, should_stop: &mut impl FnMut() -> bool) -> bool {
        // Retain traversal and in-flight entry ownership at every await so a
        // cancelled pass cannot silently omit a directory or consumed entry.
        for _ in 0..4096 {
            if should_stop() { return false; }
            if self.entry.is_none() {
                if self.current.is_none() {
                    let Some((dir, archived)) = self.pending.last().cloned() else { return true; };
                    let opened = tokio::fs::read_dir(&dir).await;
                    self.pending.pop();
                    match opened {
                        Ok(reader) => self.current = Some((reader, archived)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            self.failed = true;
                            warn!(path = %dir.display(), %error, "rollout discovery remains incomplete");
                            continue;
                        }
                    }
                }
                let Some((reader, archived)) = self.current.as_mut() else { continue; };
                let archived = *archived;
                match reader.next_entry().await {
                    Ok(Some(entry)) => self.entry = Some((entry, archived)),
                    Ok(None) => { self.current = None; continue; }
                    Err(error) => {
                        self.failed = true;
                        self.current = None;
                        warn!(%error, "rollout directory enumeration remains incomplete");
                        continue;
                    }
                }
            }
            let Some((entry, archived)) = self.entry.as_ref() else { continue; };
            let archived = *archived;
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error) => {
                    self.failed = true;
                    warn!(path = %path.display(), %error, "rollout entry inspection remains incomplete");
                    self.entry.take();
                    continue;
                }
            };
            if file_type.is_dir() {
                self.pending.push((path, archived));
            } else if file_type.is_file()
                && let Some(rollout_file) = compression::RolloutFile::from_path_async(path).await
            {
                let path = rollout_file.into_path();
                let watermark = backfill_watermark_for_path(&self.home, &path);
                self.paths.insert(watermark.clone(), BackfillRolloutPath { watermark, path, archived });
            }
            self.entry.take();
        }
        false
    }
}

