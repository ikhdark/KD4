//! Owns the byte ranges of a command log.

use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use base64::Engine as _;

use super::io_error;
use super::line_index::CommandLogReader;
use super::reader_unavailable;
use super::undelivered_rows::omitted;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorStatus;

pub(super) fn deliver_bytes(
    byte_ranges: Vec<(u64, u64)>,
    reader: &mut Option<BufReader<CommandLogReader<'_>>>,
    remaining: &mut usize,
    results: &mut Vec<serde_json::Value>,
) -> Result<(), crate::ReadToolOutputError> {
    let normalized_bytes = crate::normalize_byte_ranges_with_fit(byte_ranges, |_, _| true);
    for (start, end) in normalized_bytes {
        if *remaining == 0 && start < end {
            results.push(omitted(&ToolOutputSelector::Bytes { start, end })?);
            continue;
        }
        let count = (end - start).min(*remaining as u64) as usize;
        let mut bytes = vec![0; count];
        if count != 0 {
            let reader = reader.as_mut().ok_or_else(reader_unavailable)?;
            reader.seek(SeekFrom::Start(start)).map_err(io_error)?;
            reader.read_exact(&mut bytes).map_err(io_error)?;
        }
        *remaining -= count;
        let delivered_end = start + count as u64;
        let mut item = serde_json::json!({
            "selector":{"kind":"bytes","start":start,"end":end},
            "status":ToolOutputSelectorStatus::Ok, "complete":delivered_end == end,
            "canonical_range":{"start":start,"end":delivered_end},
            "exact_bytes":count,
        });
        match String::from_utf8(bytes) {
            Ok(text) => item["text"] = text.into(),
            Err(error) => item["data_base64"] =
                base64::engine::general_purpose::STANDARD.encode(error.into_bytes()).into(),
        }
        if delivered_end < end {
            item["continuation"] = serde_json::json!({"kind":"bytes","start":delivered_end,"end":end});
        }
        results.push(item);
    }
    Ok(())
}
