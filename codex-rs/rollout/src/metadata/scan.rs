use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;
use crate::payload_artifact::PayloadDependencyVersion;
use crate::wire::RolloutWireFormat;
use crate::wire::decode_rollout_line;
use crate::wire::rollout_record_tag;
use crate::wire::take_string_field;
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
use codex_state::ExtractionOutcome;
use codex_state::ThreadMetadataBuilder;
use std::collections::HashMap;
use std::path::Path;

use super::BackfillReadStop;
use super::BackfillReader;
use super::RolloutMetadataAccumulator;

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
    builder.session_id = Some(session_meta.meta.session_id);
    builder.forked_from_id = session_meta.meta.forked_from_id;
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

pub(crate) async fn extract_metadata_from_rollout(
    rollout_path: &Path,
) -> anyhow::Result<ExtractionOutcome> {
    let (stop, _scope) = BackfillReadStop::for_request();
    extract_metadata_inner(rollout_path, Some(stop)).await
}

pub(super) async fn extract_metadata_inner(
    rollout_path: &Path,
    stop: Option<BackfillReadStop>,
) -> anyhow::Result<ExtractionOutcome> {
    let scan = tokio::task::spawn_blocking({
        let rollout_path = rollout_path.to_path_buf();
        move || scan_rollout_metadata(&rollout_path, stop.as_ref())
    })
    .await
    .map_err(std::io::Error::other)??;
    let RolloutMetadataScan {
        accumulator,
        parse_errors,
        unresolved_payloads,
    } = scan;
    let mut outcome = accumulator
        .finish(rollout_path, parse_errors)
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
    Ok(outcome)
}

/// Size of the buffered window over one rollout; large enough that typical lines
/// are classified in place while the scan stays bounded per concurrent rollout.
const METADATA_SCAN_BUFFER_BYTES: usize = 256 * 1024;

/// Enough lookahead for ordinary writer envelopes, not a record size limit.
const METADATA_RECORD_LOOKAHEAD_BYTES: usize = 1024;

struct RolloutMetadataScan {
    pub(crate) accumulator: RolloutMetadataAccumulator,
    pub(crate) parse_errors: usize,
    pub(crate) unresolved_payloads: usize,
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
        let scan = scan_rollout_metadata(&path, Some(&stop))?;
        Ok(!scan.accumulator.saw_first_session_meta)
    }).await.map_err(std::io::Error::other)?
}

/// Project one rollout into thread metadata on a blocking thread.
///
/// Thread metadata reads only the records named by
/// [`codex_state::rollout_item_affects_thread_metadata`], so everything else is
/// classified from its leading bytes and dropped after version checks without a payload
/// read. Only a referenced `session_meta` body is ever hydrated: an unreadable tool
/// manifest, timing checkpoint or terminal event cannot change this projection and
/// is therefore not a payload gap.
fn scan_rollout_metadata(
    rollout_path: &Path,
    stop: Option<&BackfillReadStop>,
) -> std::io::Result<RolloutMetadataScan> {
    use std::io::BufRead;
    use std::io::Read;

    if let Some(stop) = stop {
        stop.check()?;
    }
    let (physical, file) = compression::open_rollout_file_with_retry(rollout_path)?;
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
    let mut wire_format = RolloutWireFormat::default();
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
                wire_format.observe_skipped(&raw, &mut reader)?;
                decoder.note_undecoded_record();
                accumulator.note_undecoded_record(rollout_path);
                continue;
            }
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            wire_format.advance_record();
            continue;
        }
        let text = decode_rollout_line(std::mem::take(&mut raw));
        if let Err(error) = wire_format.observe_line(&text) {
            return Err(metadata_decode_error(
                error,
                backfill_read,
                unresolved_payloads,
                all_payload_versions_known,
                payload_versions.into_values(),
            ));
        }
        if text.trim().is_empty() {
            continue;
        }
        if !needs_parse || crate::payload_artifact::is_context_replay_reference(&text) {
            decoder.note_undecoded_record();
            accumulator.note_undecoded_record(rollout_path);
            continue;
        }
        let line = if crate::payload_artifact::may_be_reference(&text) {
            if backfill_read {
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
                Err(error) => {
                    // The caller reports the repairable gap once per rollout; one
                    // missing artifact must not warn per record across a whole corpus.
                    tracing::debug!(target: super::LOG_TARGET, path = %rollout_path.display(), %error, "unreadable session metadata payload");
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
                accumulator.push(item, rollout_path);
            }
            Ok(None) => {}
            Err(error) if is_unknown_record_type(&error, &line) => {
                accumulator.note_undecoded_record(rollout_path);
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
    decoder.finish(rollout_path)?;
    Ok(RolloutMetadataScan {
        accumulator,
        parse_errors: decoder.parse_errors(),
        unresolved_payloads,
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
/// including unsupported format versions, keeps the canonical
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

fn event_record_needs_parse(rest: &[u8]) -> bool {
    let Some((event, rest)) = take_string_field(rest, br#","payload":{"type":""#) else {
        return true;
    };
    match event {
        b"token_count"
        | b"thread_settings_applied"
        | b"task_started" => true,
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
        Some((b"tool_manifest" | b"sampling_boundary" | b"context_replay"
            | b"session_diagnostics" | b"event_msg", _)) => false,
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

pub(super) fn is_repairable_payload_gap(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
        .is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                RepairablePayloadGap,
            >,
        )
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

pub(super) fn unsupported_rollout_dependencies(error: &anyhow::Error) -> Option<&[PayloadDependencyVersion]> {
    error
        .downcast_ref::<std::io::Error>()?
        .get_ref()?
        .downcast_ref::<UnsupportedRollout>()
        .map(|failure| failure.dependencies.as_slice())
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
