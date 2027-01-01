//! Large-file and explicit binary pages share live revision-bound range reads.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use codex_file_system::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::structure::FileSelector;
use crate::{ToolOutputSelector, ToolOutputSelectorStatus};
use codex_tools::FunctionCallError;
use tokio_util::sync::CancellationToken;
use coverage::live_file_complete;
use coverage::set_recovery;
use coverage::update_range_coverage;

mod citations;
pub use citations::{LineScan, LiveLineRead, ReadGap, SnapshotRead};
mod coverage;
mod earlier_pages;
mod live;
mod live_rows;
mod scan;

pub const READ_FILE_CANCELLED: &str = "read_file cancelled";

pub fn supports_live_text(selector: &FileSelector) -> bool {
    matches!(selector, FileSelector::Exact(
        ToolOutputSelector::Lines { .. } | ToolOutputSelector::Tail { .. }
        | ToolOutputSelector::Search { enclosing: false, .. } | ToolOutputSelector::Structured { .. }
    ))
}

const MAX_SERIALIZED_RANGE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ByteEncoding {
    Hex,
    Base64,
}

impl ByteEncoding {
    pub const ALL: [Self; 2] = [Self::Hex, Self::Base64];
}

pub fn binary_recovery(
    path: &PathUri,
    start: u64,
    end: u64,
    revision: Option<&str>,
) -> serde_json::Value {
    json!(ByteEncoding::ALL.map(|encoding| {
        let mut arguments = json!({
            "path":path.inferred_native_path_string(),
            "encoding":encoding,
            "selectors":[{"kind":"bytes", "start":start, "end":end.min(start.saturating_add(256))}],
        });
        if let Some(revision) = revision {
            arguments["if_file_revision"] = json!(revision);
        }
        json!({"tool":"read_file", "arguments":arguments})
    }))
}

pub struct RangeReadOptions<'a> {
    pub selectors: Option<&'a [FileSelector]>,
    pub if_source_hash: Option<&'a str>,
    pub if_file_revision: Option<&'a str>,
    pub encoding: Option<ByteEncoding>,
    pub max_bytes: usize,
    /// Private report-only evidence, never part of a live page or an edit hash.
    pub line_scan: Option<&'a mut LineScan>,
    /// Additional exact delivery check for direct model responses.
    pub delivery_fits: Option<&'a (dyn Fn(&Value) -> bool + Sync)>,
}

impl RangeReadOptions<'_> {
    fn fits(&self, output: &Value) -> bool {
        codex_protocol::artifact::script_pages::serialized_len(output)
            .is_ok_and(|bytes| bytes <= MAX_SERIALIZED_RANGE_BYTES)
            && self.delivery_fits.is_none_or(|fits| fits(output))
    }
}

const LIVE_RANGES_NOTE: &str =
    "Live ranges, not a snapshot. A later read of this path says when the file has changed since.";

fn live_output(path: &PathUri, revision: &str, size: u64) -> Value {
    json!({
        "path":path.inferred_native_path_string(), "canonical_uri":path.to_string(),
        "environment_id":codex_protocol::items::LOCAL_ENVIRONMENT_ID, "read_mode":super::ReadMode::ByteRanges,
        "selector_coordinate_space":super::encoding::SelectorCoordinateSpace::SourceBytes,
        "file_revision":revision, "file_bytes":size,
        "retained_bytes":0, "retained_artifact_complete":false,
        "delivery_note":LIVE_RANGES_NOTE,
    })
}

const GREW_WHILE_READ_NOTE: &str =
    "The file grew while it was read: another process is appending to it. Results, line numbers and EOF describe its first file_bytes bytes, which read the same again at the end. Its last line may be unfinished. Later bytes, up to grown_to_bytes, were not read.";

const GREW_BETWEEN_PAGES_NOTE: &str =
    "The file has grown since this file_revision, and the earlier pages read the same again. Results, line numbers and EOF describe its first file_bytes bytes. Read without if_file_revision for the later ones.";

/// Bind a settled page to the revision its bytes were last seen in, and say what it leaves out.
fn bind_settled(output: &mut Value, reader: &scan::Reader<'_>) {
    let note = if let Some(grown_to) = reader.grown_to() {
        output["grown_to_bytes"] = json!(grown_to);
        GREW_WHILE_READ_NOTE
    } else if reader.continued {
        GREW_BETWEEN_PAGES_NOTE
    } else {
        return;
    };
    output["file_revision"] = json!(reader.revision);
    output["delivery_note"] = json!(format!("{note} {LIVE_RANGES_NOTE}"));
    let rows = output["results"].as_array_mut().into_iter().flatten();
    for recipe in rows.filter_map(|row| row.get_mut("binary_recovery")?.as_array_mut()).flatten() {
        recipe["arguments"]["if_file_revision"] = json!(reader.revision);
    }
}

/// Reuse the already acquired oversize diagnostic. Never display a binary
/// prefix, split a scalar or claim that the rest of the file is text.
pub fn text_preview(
    path: &PathUri,
    prefix: &codex_file_system::FileRangeRead,
) -> Option<Value> {
    let size = prefix.file_bytes;
    let requested = (0, size);
    let row = range_row(0, requested, &prefix.bytes, size, None, path, Some(&prefix.revision));
    if row["complete"] != false || row["text"].as_str()?.is_empty() {
        return None;
    }
    let mut output = live_output(path, &prefix.revision, size);
    output["results"] = Value::Array(vec![row]);
    update_range_coverage(&mut output, &[requested], size, None)?;
    Some(output)
}

const ENCODING_NEEDS_BYTES: &str = "encoding requires bytes selectors";
const BYTE_RANGE_FORM: &str = "byte ranges require end > start";
const BYTE_RANGE_OVER_BUDGET: &str =
    "Exact byte range and its recovery metadata cannot fit the delivery budget. No complete-range claim was delivered. Partition the original ranges and verify a common file revision and full coverage.";

const LARGE_FILE_NEEDS_BYTES: &str =
    "Files over 8 MiB require bounded bytes selectors; no whole-file snapshot is acquired.";
const SOURCE_HASH_NEEDS_SNAPSHOT: &str =
    "if_source_hash requires a whole-file snapshot (at most 8 MiB); use if_file_revision for large-file byte pages.";

/// Attempts at one thing in a file that is being written. Writers append in bursts
/// with quiet time between them, so the next attempt follows a short wait.
pub const SOURCE_READ_ATTEMPTS: usize = 3;
const SOURCE_SETTLE_WAIT: std::time::Duration = std::time::Duration::from_millis(50);
/// A restart scans the file again. After this long another one would mostly
/// multiply the wait.
const SOURCE_RESTART_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits before the next attempt. False when the caller was cancelled.
pub async fn source_settled(cancellation_token: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => false,
        _ = tokio::time::sleep(SOURCE_SETTLE_WAIT) => true,
    }
}

fn source_kept_changing(cause: &str, waits: usize) -> String {
    format!("{cause}. Its writer left no quiet moment, also after {waits} waits. Nothing was delivered.")
}
fn source_kept_being_rewritten(cause: &str, attempts: usize) -> String {
    format!("{cause}. It was rewritten again in each of {attempts} attempts. Nothing was delivered.")
}
const READ_A_GROWING_FILE: &str =
    "Repeat the read when the writer is quiet, or use tail or bytes selectors: they do not scan the whole file. Byte offsets and line numbers of an append-only file stay valid.";
const READ_WITHOUT_REVISION: &str =
    "The file is not the one of your earlier pages any more, and did not only grow. Discard them and start over without if_file_revision.";
const READ_THE_NEW_VERSION: &str =
    "Discard earlier pages of this file, then repeat the read for its new content.";

/// A read without a caller revision accepts a file that only grows under it: the
/// reader keeps to the size it started with. After any other change the read starts
/// over on the new version, a limited number of times. Nothing of an abandoned attempt
/// remains, so no page or read evidence mixes two versions. A caller revision names the
/// version of earlier pages: if more than growth came after it, the page is refused.
pub async fn read_ranges(
    mut args: RangeReadOptions<'_>,
    cancellation_token: &CancellationToken,
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
) -> Result<serde_json::Value, FunctionCallError> {
    let started = std::time::Instant::now();
    let mut attempt = 1;
    loop {
        let mut reader = scan::Reader::new(fs, path, cancellation_token, args.if_file_revision);
        let result = select_ranges(&mut args, &mut reader).await;
        let Some(change) = reader.change else { return result };
        let Err(FunctionCallError::Structured(mut failure)) = result else { return result };
        let next_action = if args.if_file_revision.is_some() {
            // A script that prints only rows would mix two versions without seeing it.
            READ_WITHOUT_REVISION
        } else if change == scan::Change::Busy {
            failure.message = source_kept_changing(&failure.message, reader.waits);
            READ_A_GROWING_FILE
        } else if attempt < SOURCE_READ_ATTEMPTS && started.elapsed() < SOURCE_RESTART_BUDGET {
            if source_settled(cancellation_token).await {
                attempt += 1;
                if let Some(scan) = args.line_scan.as_deref_mut() {
                    *scan = LineScan::default();
                }
                continue;
            }
            failure.message = READ_FILE_CANCELLED.into();
            return Err(FunctionCallError::Structured(failure));
        } else {
            failure.message = source_kept_being_rewritten(&failure.message, attempt);
            READ_THE_NEW_VERSION
        };
        failure.safe_next_actions = vec![next_action.into()];
        return Err(FunctionCallError::Structured(failure));
    }
}

async fn select_ranges(
    args: &mut RangeReadOptions<'_>,
    reader: &mut scan::Reader<'_>,
) -> Result<serde_json::Value, FunctionCallError> {
    let scan::Reader { path, cancellation_token, .. } = *reader;
    // This owner only observes source bytes, including on cancellation or a
    // revision refusal. Settled failures cannot leave uncertain mutations.
    let error = |message: String| FunctionCallError::structured(
        codex_protocol::tool_failure::ToolFailure::no_effects(
            codex_protocol::tool_failure::ToolFailureCode::Failed, message,
        ).with_completed_execution(),
    );
    let cancelled = || error(READ_FILE_CANCELLED.into());
    let missing_size = || error("missing byte-range file size".into());
    let missing_rows = || error("missing byte-range rows".into());
    let selectors = args.selectors.filter(|selectors| !selectors.is_empty())
        .ok_or_else(|| error(LARGE_FILE_NEEDS_BYTES.into()))?;
    if args.if_source_hash.is_some() {
        return Err(error(SOURCE_HASH_NEEDS_SNAPSHOT.into()));
    }
    let Some(requested) = selectors.iter().map(|selector| match selector {
        FileSelector::Exact(ToolOutputSelector::Bytes { start, end }) => Some((*start, *end)),
        _ => None,
    }).collect::<Option<Vec<_>>>() else {
        if args.encoding.is_some() {
            return Err(error(ENCODING_NEEDS_BYTES.into()));
        }
        return live::select(reader, selectors, args).await.map_err(error);
    };
    if requested.iter().any(|(start, end)| end <= start) {
        return Err(error(BYTE_RANGE_FORM.into()));
    }
    let mut remaining = args.max_bytes;
    let mut readback_sha256 = None;
    let mut results = Vec::new();
    let mut cursor = 0;
    while cursor < requested.len() && remaining > 0 {
        // Fit whole selectors together; the first oversized selector gets its
        // original bounded prefix. EOF savings remain usable by the next group.
        // Duplicate delivery still counts against the existing payload budget.
        let mut group = Vec::new();
        let mut planned = 0usize;
        while let Some(&(start, end)) = requested.get(cursor) {
            let len = (end - start).min(remaining as u64) as usize;
            if !group.is_empty() && len > remaining - planned { break; }
            group.push((cursor, start, end, start + len as u64));
            planned += len;
            cursor += 1;
            if planned == remaining { break; }
        }
        let merged = crate::normalize_byte_ranges_with_fit(
            group.iter().map(|&(_, start, _, end)| (start, end)).collect(),
            |_, _| true,
        );
        let mut acquired = Vec::with_capacity(merged.len());
        for (start, end) in merged {
            let bytes = reader.read(start, (end - start) as usize).await.map_err(error)?;
            acquired.push((start, end, bytes));
        }
        let file_bytes = reader.size;
        let revision = &reader.revision;
        for (selector_index, start, end, planned_end) in group {
            // This union is ascending and nonoverlapping (all merges fit).
            // Look up the sole possible owner without rescanning the list.
            let owner = acquired.partition_point(|(base, _, _)| *base <= start);
            let (base, limit, bytes) = &acquired[owner - 1];
            debug_assert!(*limit >= planned_end);
            let offset = (start - base).min(bytes.len() as u64) as usize;
            let len = (planned_end - start).min(bytes.len().saturating_sub(offset) as u64) as usize;
            let bytes = &bytes[offset..offset + len];
            let size = file_bytes.ok_or_else(missing_size)?;
            // A merged read can begin before EOF even when one of its
            // original selectors starts beyond it. Preserve the standalone
            // range refusal; only the end may clamp to EOF.
            if start > size {
                return Err(error("unable to read byte range: byte range starts past end of file".into()));
            }
            let selected_end = end.min(size);
            let row = range_row(
                selector_index, (start, end), bytes, selected_end, args.encoding,
                path, revision.as_deref(),
            );
            let delivered = row["exact_bytes"].as_u64()
                .ok_or_else(|| error("missing delivered range length".into()))? as usize;
            remaining -= delivered;
            // Hash one delivered original-byte body, not a union of live reads.
            if args.encoding.is_some() && requested.len() == 1 && start == 0
                && row["complete"] == true && file_bytes == Some(delivered as u64)
            {
                readback_sha256 = Some(hex::encode(Sha256::digest(bytes)));
            }
            results.push(row);
        }
    }
    if cancellation_token.is_cancelled() {
        return Err(cancelled());
    }
    reader.settle().await.map_err(error)?;
    let size = reader.size.ok_or_else(missing_size)?;
    let revision = reader.revision.as_deref().ok_or_else(|| error("missing byte-range revision".into()))?;
    let mut output = live_output(path, revision, size);
    output["results"] = Value::Array(results);
    bind_settled(&mut output, reader);
    if let Some(hash) = readback_sha256 && reader.grown_to().is_none() {
        output["readback_sha256"] = json!(hash);
    }
    if let Some(encoding) = args.encoding {
        output["encoding"] = json!(encoding);
    }
    let update = |output: &mut Value| {
        update_range_coverage(output, &requested, size, args.encoding)
            .ok_or_else(|| error("invalid byte range coverage metadata".into()))
    };
    update(&mut output)?;
    if args.fits(&output) {
        return Ok(output);
    }

    // Tight delivery budgets are independent of the raw I/O cap. Refit from
    // acquired data (no reread), keeping the exact remainder in the original
    // request order and unchanged revision. Each candidate includes metadata,
    // encoding/escaping, and the complete recovery selector list.
    output.as_object_mut()
        .ok_or_else(|| error("invalid byte-range output".into()))?
        .remove("readback_sha256");
    let mut keep = output["results"].as_array()
        .ok_or_else(missing_rows)?.len();
    while keep > 1 {
        if cancellation_token.is_cancelled() {
            return Err(cancelled());
        }
        keep = keep.div_ceil(2).min(keep - 1);
        output["results"].as_array_mut()
            .ok_or_else(missing_rows)?
            .truncate(keep);
        update(&mut output)?;
        if args.fits(&output) {
            return Ok(output);
        }
    }

    if let Some(first) = output["results"].get(0) {
        let selected_end = requested[0].1.min(size);
        let bytes = if let Some(body) = first["text"].as_str() {
            body.as_bytes().to_vec()
        } else if let Some(body) = first["data_hex"].as_str() {
            hex::decode(body).map_err(|_| error("invalid hex range body".into()))?
        } else {
            let body = first["data_base64"].as_str()
                .ok_or_else(|| error("missing base64 range body".into()))?;
            STANDARD.decode(body).map_err(|_| error("invalid base64 range body".into()))?
        };
        let mut len = bytes.len();
        while len > 1 {
            if cancellation_token.is_cancelled() {
                return Err(cancelled());
            }
            len = len.div_ceil(2).min(len - 1);
            output["results"][0] = range_row(
                0, requested[0], &bytes[..len], selected_end, args.encoding,
                path, Some(revision),
            );
            update(&mut output)?;
            if args.fits(&output) {
                return Ok(output);
            }
        }
    }
    Err(error(BYTE_RANGE_OVER_BUDGET.into()))
}

fn range_row(
    selector_index: usize,
    (start, end): (u64, u64),
    bytes: &[u8],
    selected_end: u64,
    encoding: Option<ByteEncoding>,
    path: &PathUri,
    revision: Option<&str>,
) -> Value {
    let mut row = json!({
        "selector":{"kind":"bytes", "start":start, "end":end},
        "selector_index":selector_index,
        "status":ToolOutputSelectorStatus::Ok,
    });
    let mut len = bytes.len();
    match encoding {
        Some(ByteEncoding::Hex) => row["data_hex"] = json!(hex::encode(bytes)),
        Some(ByteEncoding::Base64) => row["data_base64"] = json!(STANDARD.encode(bytes)),
        None => {
            use super::encoding::{DisplayPage, display_page};
            match display_page(bytes, start == 0, start + (len as u64) < selected_end) {
                DisplayPage::Text(text) => {
                    len = text.len();
                    row["text"] = json!(text);
                }
                DisplayPage::Unsupported(classification) => {
                    row["classification"] = json!(classification);
                    row["binary_recovery"] = binary_recovery(
                        path, start, start + len as u64, revision,
                    );
                    row["data_base64"] = json!(STANDARD.encode(bytes));
                }
            }
        }
    }
    let delivered_end = start + len as u64;
    let complete = delivered_end == selected_end;
    row["canonical_range"] = json!({"start":start, "end":delivered_end});
    row["exact_bytes"] = json!(len);
    row["complete"] = json!(complete);
    if !complete {
        row["continuation"] = json!({"kind":"bytes", "start":delivered_end, "end":end});
    }
    row
}
