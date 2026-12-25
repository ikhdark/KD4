//! Large-file and explicit binary pages share live revision-bound range reads.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::structure::FileSelector;
use crate::{ToolOutputSelector, ToolOutputSelectorStatus};
use codex_tools::FunctionCallError;
use tokio_util::sync::CancellationToken;

mod live;
mod scan;

pub fn supports_live_text(selector: &FileSelector) -> bool {
    matches!(selector, FileSelector::Exact(
        ToolOutputSelector::Lines { .. } | ToolOutputSelector::Tail { .. }
        | ToolOutputSelector::Search { regex: false, enclosing: false, .. }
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

fn live_output(path: &PathUri, environment_id: &str, revision: &str, size: u64) -> Value {
    json!({
        "path":path.inferred_native_path_string(), "canonical_uri":path.to_string(),
        "environment_id":environment_id, "read_mode":super::ReadMode::ByteRanges,
        "selector_coordinate_space":super::encoding::SelectorCoordinateSpace::SourceBytes,
        "file_revision":revision, "file_bytes":size,
        "retained_bytes":0, "retained_artifact_complete":false,
        "delivery_note":"Live ranges, not a snapshot. Pass file_revision as if_file_revision to read_file for continuations or missing_context; it is not a content hash.",
    })
}

/// Reuse the already acquired oversize diagnostic. Never display a binary
/// prefix, split a scalar or claim that the rest of the file is text.
pub fn text_preview(
    path: &PathUri,
    environment_id: &str,
    prefix: &codex_file_system::FileRangeRead,
) -> Option<Value> {
    let size = prefix.file_bytes;
    let requested = (0, size);
    let row = range_row(0, requested, &prefix.bytes, size, None, path, Some(&prefix.revision));
    if row["complete"] != false || row["text"].as_str()?.is_empty() {
        return None;
    }
    let mut output = live_output(path, environment_id, &prefix.revision, size);
    output["results"] = Value::Array(vec![row]);
    update_range_coverage(&mut output, &[requested], size, None)?;
    Some(output)
}

pub async fn read_ranges(
    args: RangeReadOptions<'_>,
    cancellation_token: &CancellationToken,
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: &FileSystemSandboxContext,
    environment_id: &str,
) -> Result<serde_json::Value, FunctionCallError> {
    // This owner only observes source bytes, including on cancellation or a
    // revision refusal. Settled failures cannot leave uncertain mutations.
    let error = |message: String| FunctionCallError::structured(
        codex_protocol::tool_failure::ToolFailure::no_effects(
            codex_protocol::tool_failure::ToolFailureCode::Failed, message,
        ).with_completed_execution(),
    );
    let cancelled = || error("read_file cancelled".into());
    let missing_size = || error("missing byte-range file size".into());
    let missing_rows = || error("missing byte-range rows".into());
    let selectors = args.selectors.filter(|selectors| !selectors.is_empty())
        .ok_or_else(|| error("Files over 8 MiB require bounded bytes selectors; no whole-file snapshot is acquired.".into()))?;
    if args.if_source_hash.is_some() {
        return Err(error("if_source_hash requires a whole-file snapshot (at most 8 MiB); use if_file_revision for large-file byte pages.".into()));
    }
    let mut reader = scan::Reader {
        fs, path, sandbox, cancellation_token,
        revision: args.if_file_revision.map(str::to_owned), size: None,
    };
    if selectors.iter().any(|s| !matches!(s, FileSelector::Exact(ToolOutputSelector::Bytes { .. }))) {
        if args.encoding.is_some() {
            return Err(error("encoding requires bytes selectors".into()));
        }
        return live::select(&mut reader, selectors, &args, environment_id).await.map_err(error);
    }
    let mut requested = Vec::new();
    for selector in selectors {
        let FileSelector::Exact(ToolOutputSelector::Bytes { start, end }) = selector else {
            unreachable!("non-byte selections routed to live selection");
        };
        if end <= start {
            return Err(error("byte ranges require end > start".into()));
        }
        requested.push((*start, *end));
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
    let size = reader.size.ok_or_else(missing_size)?;
    let revision = reader.revision.as_deref().ok_or_else(|| error("missing byte-range revision".into()))?;
    let mut output = live_output(path, environment_id, revision, size);
    output["results"] = Value::Array(results);
    if let Some(hash) = readback_sha256 {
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
    Err(error("Exact byte range and its recovery metadata cannot fit the delivery budget. Request fewer or narrower selectors; no complete-range claim was delivered.".into()))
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

// Live text and raw pages share the same exact-coverage rule. Coordinates
// on omitted rows and search matches without a delivered body do not count.
fn live_file_complete(rows: &[Value], size: u64) -> bool {
    let mut delivered = Vec::new();
    let mut include = |row: &Value| {
        if (row["text"].is_string() || row["data_base64"].is_string() || row["data_hex"].is_string())
            && let Some(start) = row["canonical_range"]["start"].as_u64()
            && let Some(end) = row["canonical_range"]["end"].as_u64()
            && start <= end && end <= size
        {
            delivered.push((start, end));
        }
    };
    for row in rows {
        if crate::ToolOutputSelectorResult::row_status(row) != Some(ToolOutputSelectorStatus::Ok) {
            continue;
        }
        include(row);
        if row["selector"]["kind"] == "search"
            && let Some(ranges) = row["value"]["hydrated_ranges"].as_array()
        {
            for range in ranges {
                include(range);
            }
        }
    }
    delivered.sort_unstable();
    super::snapshot::covers_file(delivered, size)
}

fn update_range_coverage(
    output: &mut Value,
    requested: &[(u64, u64)],
    size: u64,
    encoding: Option<ByteEncoding>,
) -> Option<()> {
    let results = output["results"].as_array()?;
    let mut pending = results.iter().filter_map(|row| row.get("continuation").cloned())
        .collect::<Vec<_>>();
    pending.extend(requested[results.len()..].iter().map(|&(start, end)| {
        json!({"kind":"bytes", "start":start, "end":end})
    }));

    let file_complete = live_file_complete(results, size);
    let complete = pending.is_empty();
    output["complete"] = json!(complete);
    output["delivered_selection_complete"] = json!(complete);
    output["selection_status"] = json!(crate::selector::selection_status_from_outcomes(complete, true, complete));
    output["file_complete"] = json!(file_complete);
    set_recovery(output, pending, encoding);
    Some(())
}

// A live cursor always carries the exact revision of the opened source.
// Empty selector lists must never turn into default whole-file previews.
fn set_recovery(output: &mut Value, pending: Vec<Value>, encoding: Option<ByteEncoding>) {
    if !pending.is_empty() {
        let mut arguments = json!({
            "path":output["path"],
            "if_file_revision":output["file_revision"], "selectors":pending,
        });
        if let Some(encoding) = encoding {
            arguments["encoding"] = json!(encoding);
        }
        output["range_recovery"] = json!({"tool":"read_file", "arguments":arguments});
    } else if let Some(fields) = output.as_object_mut() {
        fields.remove("range_recovery");
    }
}
