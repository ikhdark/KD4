//! Owns the window of independently readable byte pages.

use codex_tools::CanonicalByteRange;

use crate::ToolOutputSelector;
use crate::selector::pricing::largest_fitting_byte_prefix_with_text;

/// Advertise a bounded window of independently readable pages. The original
/// continuation still describes the entire remaining extent.
pub fn bounded_page_selectors(
    artifact_id: &str,
    bytes: &[u8],
    mut start: u64,
    end: u64,
    token_ceiling: usize,
) -> Vec<ToolOutputSelector> {
    let mut pages = Vec::new();
    let end = end.min(bytes.len() as u64);
    // A validated UTF-8 tail can be sliced at later page boundaries without
    // rescanning the overlapping suffix. Invalid/binary tails keep the exact
    // per-range validation path, including readable suffixes after bad bytes.
    let text = bytes.get(start as usize..end as usize)
        .and_then(|tail| std::str::from_utf8(tail).ok());
    let text_start = start;
    while start < end && pages.len() < 8 {
        let range_text = text.and_then(|text| text.get((start - text_start) as usize..))
            .or_else(|| bytes.get(start as usize..end as usize)
                .and_then(|tail| std::str::from_utf8(tail).ok()));
        let length = largest_fitting_byte_prefix_with_text(
            artifact_id,
            bytes.len() as u64,
            CanonicalByteRange::new(start, end),
            bytes,
            token_ceiling,
            range_text,
        );
        if length == 0 {
            break;
        }
        pages.push(ToolOutputSelector::Bytes {
            start,
            end: start + length,
        });
        start += length;
    }
    pages
}
