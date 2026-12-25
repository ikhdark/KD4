//! Owns the turn_context_contribution tag format.

use crate::stable_context::classification::StablePayload;

pub(super) const OPEN_MARKER: &str = "<turn_context_contribution";
const INDEXED_OPEN: &str = "<turn_context_contribution index=\"";
const REMOVED_SUFFIX: &str = " state=\"removed\" />";
const PREAMBLE: &str = "Current contribution for this source; replaces earlier values with the same index.";
const CLOSE: &str = "\n</turn_context_contribution>";

pub fn turn_contribution_text(index: usize, text: &str) -> String {
    format!("{}\n{PREAMBLE}\n{text}{CLOSE}", turn_contribution_open_tag(index))
}

pub fn turn_contribution_removal(index: usize) -> String {
    format!("{INDEXED_OPEN}{index}\"{REMOVED_SUFFIX}")
}

/// The start of every text that `turn_contribution_text` writes for this index.
pub fn turn_contribution_open_tag(index: usize) -> String {
    format!("{INDEXED_OPEN}{index}\">")
}

/// Reads any well-formed contribution or removal, whatever its body says.
pub(super) fn parse_turn_contribution(text: &str) -> Option<(usize, StablePayload)> {
    let (index, suffix) = text.strip_prefix(INDEXED_OPEN)?.split_once('"')?;
    let index = index.parse::<usize>().ok()?;
    if suffix == REMOVED_SUFFIX {
        Some((index, StablePayload::Removed))
    } else if suffix.starts_with(">\n") && suffix.ends_with(CLOSE) {
        Some((index, StablePayload::Inline))
    } else {
        None
    }
}
