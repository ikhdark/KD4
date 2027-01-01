//! Scans one rollout for metadata and classifies why a scan failed.

mod record_filter;

use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;
use crate::wire::RolloutWireFormat;
use crate::wire::decode_rollout_line;
use crate::wire::is_unwritten_tail;
use codex_protocol::ThreadId;
use codex_state::ExtractionOutcome;
use codex_state::UnreadableRollout;
use std::path::Path;

use super::BackfillReadStop;
use super::BackfillReader;
use super::RolloutMetadataAccumulator;
use record_filter::metadata_record_needs_parse;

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
        payload_error,
    } = scan;
    let mut outcome = accumulator.finish(rollout_path, parse_errors).await?;
    outcome.payload_error = payload_error;
    Ok(outcome)
}

/// Why the bytes on disk yield no canonical metadata for a rollout.
pub(crate) struct UnreadableCause {
    pub(crate) text: String,
    /// The same rollout file can read differently next time.
    pub(crate) may_recover: bool,
}

/// Tells a rollout that nobody can read as it is from one that is still to be read.
/// `None` covers both a complete extraction and a read that is worth repeating. Parse
/// failures alone are no cause: the metadata scan omits records that cannot affect this
/// projection and reads on after a damaged one.
pub(crate) fn unreadable_cause(
    extraction: Result<&ExtractionOutcome, &anyhow::Error>,
) -> Option<UnreadableCause> {
    match extraction {
        Ok(outcome) => match &outcome.payload_error {
            Some(error) => Some(UnreadableCause {
                text: format!("the payload file with its session metadata cannot be read: {error}"),
                may_recover: true,
            }),
            None => (!outcome.has_canonical_session_meta).then(|| UnreadableCause {
                text: "it has no valid session metadata".to_string(),
                may_recover: false,
            }),
        },
        Err(error) => {
            let io_error = error.downcast_ref::<std::io::Error>();
            (!io_error.is_some_and(is_transient)).then(|| UnreadableCause {
                text: error.to_string(),
                may_recover: io_error.is_some_and(|error| error.raw_os_error().is_some()),
            })
        }
    }
}

/// Whether repeating the read can succeed without a repair. Errors that this build raises
/// about the content carry no system code.
fn is_transient(error: &std::io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_CRC: i32 = 23;
    const ERROR_IO_DEVICE: i32 = 1117;
    const ERROR_FILE_CORRUPT: i32 = 1392;
    match error.raw_os_error() {
        Some(code) => {
            !matches!(code, ERROR_ACCESS_DENIED | ERROR_CRC | ERROR_IO_DEVICE | ERROR_FILE_CORRUPT)
        }
        None => error.kind() == std::io::ErrorKind::Interrupted
            || matches!(crate::history_gap::Failure::from_io(error).cause, crate::history_gap::Cause::TransientIo),
    }
}

/// The rollout file named for this thread, if it cannot be read as it is.
pub async fn unreadable_rollout_of_thread(
    codex_home: &Path,
    thread_id: ThreadId,
) -> Option<UnreadableRollout> {
    let inventory = crate::ThreadRolloutInventory::scan(codex_home, &[thread_id]).await;
    for path in inventory.named_paths(thread_id) {
        if let Some(mut rollout) = unreadable_rollout(path).await {
            // No indexed row exists. Only a canonical read can identify the
            // source revision; the metadata scan deliberately skips bodies.
            match crate::RolloutRecorder::inspect_records(path, true, |_| {}).await {
                Ok((_, integrity)) => {
                    if let Some(gap) = integrity.first_gap {
                        rollout.cause = format!("{}; {gap}", rollout.cause);
                    }
                }
                Err(error) if matches!(error.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::Unsupported) => {
                    rollout.cause = format!("{}; {error}", rollout.cause);
                }
                Err(_) => {}
            }
            return Some(rollout);
        }
    }
    None
}

pub async fn unreadable_rollout(path: &Path) -> Option<UnreadableRollout> {
    let extraction = extract_metadata_from_rollout(path).await;
    unreadable_cause(extraction.as_ref()).map(|cause| UnreadableRollout {
        path: path.to_path_buf(),
        cause: cause.text,
    })
}

/// Size of the buffered window over one rollout; large enough that typical lines
/// are classified in place while the scan stays bounded per concurrent rollout.
const METADATA_SCAN_BUFFER_BYTES: usize = 256 * 1024;

/// Enough lookahead for ordinary writer envelopes, not a record size limit.
const METADATA_RECORD_LOOKAHEAD_BYTES: usize = 1024;

struct RolloutMetadataScan {
    pub(crate) accumulator: RolloutMetadataAccumulator,
    pub(crate) parse_errors: usize,
    pub(crate) payload_error: Option<String>,
}

/// True only for a rollout of the expected filename identity that yields no
/// readable session metadata: an unreadable reference, a corrupt or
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

    let file = BackfillReader(file, stop);
    let input = compression::scan_input(&physical, file)?;
    let mut reader =
        std::io::BufReader::with_capacity(METADATA_SCAN_BUFFER_BYTES, BackfillReader(input, stop));
    let mut decoder = crate::recorder::RolloutRecordDecoder::default();
    let mut accumulator = RolloutMetadataAccumulator::default();
    let mut payload_error = None;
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
        if !terminated && is_unwritten_tail(&text) {
            break;
        }
        wire_format.observe_line(&text)?;

        if text.trim().is_empty() {
            continue;
        }
        if !needs_parse || crate::payload_artifact::is_context_replay_reference(&text) {
            decoder.note_undecoded_record();
            accumulator.note_undecoded_record(rollout_path);
            continue;
        }
        let line = if crate::payload_artifact::may_be_reference(&text) {

            let reference = text.clone();
            match crate::payload_artifact::hydrate_line(&physical, text) {
                Ok(line) => line,
                // The rollout names this payload, so its absence is as final as damage.
                Err(error) if is_transient(&error) && error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error);
                }
                Err(error) => {
                    // The caller reports the repairable gap once per rollout; one
                    // missing artifact must not warn per record across a whole corpus.
                    let error = crate::history_gap::Failure::from_io(&error);
                    tracing::debug!(target: super::LOG_TARGET, path = %rollout_path.display(), %error, "unreadable session metadata payload");
                    // Later session metadata only amends the first, which names the thread.
                    if !accumulator.saw_first_session_meta {
                        payload_error.get_or_insert_with(|| {
                            let named = crate::payload_artifact::named_payload_version(&physical, &reference);
                            let object = match error.chunk_hash() {
                                Some(hash) => named.iter().find(|object| {
                                    object.path.file_stem().and_then(|s| s.to_str()) == Some(hash.as_str())
                                }),
                                None => named.first(),
                            };
                            match object {
                                Some(payload) => format!("{}: {error}", payload.path.display()),
                                None => error.to_string(),
                            }
                        });
                    }
                    decoder.note_unreadable_record();
                    continue;
                }
            }
        } else {
            text
        };
        match decoder.decode(&line) {
            Ok(Some(item)) => {
                accumulator.push(item, rollout_path);
            }
            Ok(None) => {}
            Err(error) if is_unknown_record_type(&error, &line) => {
                accumulator.note_undecoded_record(rollout_path);
            }
            Err(error) => return Err(error),

        }
    }
    decoder.finish(rollout_path)?;
    Ok(RolloutMetadataScan {
        accumulator,
        parse_errors: decoder.parse_errors(),
        payload_error,
    })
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
        .is_some_and(|record_type| crate::recorder::RolloutRecordDecoder::is_unknown_record_type(error, record_type))
}
