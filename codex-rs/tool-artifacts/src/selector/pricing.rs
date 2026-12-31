//! Incremental selector response pricing and maximum fitting byte prefixes.
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_tools::CanonicalByteRange;
use codex_utils_string::TokenCountEstimate;
use codex_protocol::artifact::script_pages::serialized_len;
use serde::Serialize;

use crate::{
    LogicalArtifactMetadata, RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN, ReadToolOutputResult,
    ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus,
};

pub(crate) fn response_fits_recovery_token_ceiling(value: &impl Serialize, token_ceiling: usize) -> bool {
    serialized_len(value)
        .is_ok_and(|bytes| TokenCountEstimate::from_byte_count(bytes).tokens() <= token_ceiling)
}

pub(crate) fn response_fits_recovery_retry_avoidance_ceiling(
    value: &impl Serialize,
    token_ceiling: usize,
) -> bool {
    response_fits_recovery_token_ceiling(
        value,
        token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN),
    )
}

// Like recovery continuation accounting, combine serialized, independently
// delimited fragments before rounding. This state belongs only to one selection.
pub(crate) struct SelectorResponseCost {
    envelopes: [TokenCountEstimate; 2],
    results: TokenCountEstimate,
    parts: Vec<SelectorPartCost>,
}

#[derive(Clone, Copy)]
pub(crate) struct SelectorPartCost {
    pub(crate) serialized: TokenCountEstimate,
    pub(crate) successful: bool,
    pub(crate) complete: bool,
}

#[expect(
    clippy::expect_used,
    reason = "typed selector values have infallible JSON serialization"
)]
pub(crate) fn selector_serialized_cost(value: &ToolOutputSelectorResult) -> SelectorPartCost {
    // These typed JSON values contain no fallible map keys or custom payloads.
    SelectorPartCost {
        serialized: TokenCountEstimate::from_byte_count(
            serialized_len(value).expect("selector value serializes"),
        ),
        successful: value.status == ToolOutputSelectorStatus::Ok,
        complete: value.complete,
    }
}

/// Empty result envelopes say "failed". The quotes remain in place when
/// replacing that ASCII label in both selection and recovery estimates.
pub(crate) fn selector_envelope_cost(
    envelopes: &[TokenCountEstimate; 2],
    complete: bool,
    any_success: bool,
    all_complete: bool,
) -> TokenCountEstimate {
    let status = super::selection_status_from_outcomes(complete, any_success, all_complete);
    envelopes[usize::from(complete)]
        .subtract_delimited(TokenCountEstimate::new(crate::SelectionStatus::Failed.as_str()))
        .add_delimited(TokenCountEstimate::new(status.as_str()))
}

impl SelectorResponseCost {
    #[expect(
        clippy::expect_used,
        reason = "empty-result envelopes serialize only strings, integer ranges, booleans and a fixed status enum; fallback costs could admit oversized output"
    )]
    pub(crate) fn new(metadata: &LogicalArtifactMetadata) -> Self {
        let mut envelope = ReadToolOutputResult {
            artifact_id: metadata.artifact_id.clone(),
            canonical_sha256: metadata.canonical_sha256.clone(),
            canonical_bytes: metadata.canonical_bytes,
            retained_bytes: metadata.retained_bytes,
            capture_complete: metadata.capture_complete,
            complete: false,
            unavailable_ranges: metadata.unavailable_ranges.clone(),
            results: Vec::new(),
        };
        let incomplete = TokenCountEstimate::from_byte_count(
            serialized_len(&envelope).expect("envelope serializes"),
        );
        envelope.complete = true;
        Self {
            envelopes: [
                incomplete,
                TokenCountEstimate::from_byte_count(
                    serialized_len(&envelope).expect("envelope serializes"),
                ),
            ],
            results: TokenCountEstimate::default(),
            parts: Vec::new(),
        }
    }

    pub(crate) fn size(&self, complete: bool) -> TokenCountEstimate {
        self.envelope(complete, None).add_delimited(self.results)
    }

    fn envelope(&self, complete: bool, next: Option<SelectorPartCost>) -> TokenCountEstimate {
        let mut parts = self.parts.iter().copied().chain(next);
        let any_success = parts.clone().any(|part| part.successful);
        let all_complete = parts.all(|part| part.successful && part.complete);
        selector_envelope_cost(&self.envelopes, complete, any_success, all_complete)
    }

    pub(crate) fn with_next(&self, next: SelectorPartCost, complete: bool) -> TokenCountEstimate {
        self.envelope(complete, Some(next))
            .add_delimited(self.results)
            .add_delimited(next.serialized)
            .add_delimited(TokenCountEstimate::new(if self.parts.is_empty() {
                ""
            } else {
                ","
            }))
    }

    pub(crate) fn push(&mut self, next: SelectorPartCost) {
        if !self.parts.is_empty() {
            self.results = self.results.add_delimited(TokenCountEstimate::new(","));
        }
        self.results = self.results.add_delimited(next.serialized);
        self.parts.push(next);
    }

    pub(crate) fn replace(&mut self, index: usize, next: SelectorPartCost) {
        self.results = self
            .results
            .subtract_delimited(self.parts[index].serialized)
            .add_delimited(next.serialized);
        self.parts[index] = next;
    }
}

pub(crate) fn successful_byte_selector_result(
    range: CanonicalByteRange,
    bytes: &[u8],
) -> ToolOutputSelectorResult {
    let (text, data_base64) = match std::str::from_utf8(bytes) {
        Ok(text) => (Some(text.to_string()), None),
        Err(_) => (None, Some(BASE64_STANDARD.encode(bytes))),
    };
    ToolOutputSelectorResult {
        selector: ToolOutputSelector::Bytes {
            start: range.start,
            end: range.end,
        },
        status: ToolOutputSelectorStatus::Ok,
        complete: true,
        exact_bytes: Some(range.len()),
        canonical_range: Some(range),
        text,
        value: None,
        data_base64,
        subdivision_plan: None,
        child_selectors: Vec::new(),
        continuation: None,
        message: None,
    }
}

/// Largest prefix of `range` whose own response fits, measured on the bytes
/// that would actually be returned.
///
/// Sizing against a synthetic buffer cannot work: NUL renders as `\u0000`, so a
/// zero-filled probe overstates the cost about sixfold and advertises chunks a
/// fraction of the size that fits, while representative letters would
/// understate escape-heavy content and advertise chunks that do not. Only the
/// real prefix answers the question being asked.
///
/// The returned length is char-boundary aligned so the advertised continuation
/// is a readable fragment rather than a split code point.
pub(crate) fn largest_fitting_byte_prefix(
    artifact_id: &str,
    canonical_bytes: u64,
    range: CanonicalByteRange,
    snapshot: &[u8],
    token_ceiling: usize,
) -> u64 {
    if range.is_empty() {
        return 0;
    }
    // Binary snapshots may consist entirely of UTF-8 continuation-byte values.
    // Validate once, not once per sizing probe, before imposing text boundaries.
    let text = snapshot
        .get(range.start as usize..range.end as usize)
        .and_then(|bytes| std::str::from_utf8(bytes).ok());
    largest_fitting_byte_prefix_with_text(artifact_id, canonical_bytes, range, snapshot, token_ceiling, text)
}

pub(crate) fn largest_fitting_byte_prefix_with_text(
    artifact_id: &str,
    canonical_bytes: u64,
    range: CanonicalByteRange,
    snapshot: &[u8],
    token_ceiling: usize,
    text: Option<&str>,
) -> u64 {
    let mut result = ReadToolOutputResult {
        artifact_id: artifact_id.to_string(),
        canonical_sha256: "0".repeat(64),
        canonical_bytes,
        retained_bytes: canonical_bytes,
        capture_complete: true,
        complete: true,
        unavailable_ranges: Vec::new(),
        results: vec![successful_byte_selector_result(range, &[])],
    };
    if let Some(text) = text {
        let budget = codex_utils_string::approx_bytes_for_tokens(token_ceiling);
        return largest_fitting_text_prefix(text, range.start, budget, |frame| {
            result.results[0] = frame;
            serialized_len(&result)
        }).unwrap_or_default() as u64;
    }
    // A binary range may have both readable and base64 prefixes. Keep the
    // original probe order and choose the encoding independently per probe.
    let prefix_bytes = |candidate_bytes: u64| -> &[u8] {
        let start = range.start as usize;
        let end = start
            .saturating_add(candidate_bytes as usize)
            .min(snapshot.len());
        snapshot.get(start..end).unwrap_or_default()
    };
    let mut fits = |candidate_bytes: u64| {
        let candidate_range = CanonicalByteRange::new(range.start, range.start + candidate_bytes);
        result.results[0] = successful_byte_selector_result(candidate_range, prefix_bytes(candidate_bytes));
        response_fits_recovery_token_ceiling(&result, token_ceiling)
    };
    let mut best = 1;
    if best > range.len() || !fits(best) {
        return 0;
    }
    let mut first_failure = range.len();
    while best < range.len() {
        let candidate = best.saturating_mul(2).min(range.len());
        if fits(candidate) {
            best = candidate;
            if candidate == range.len() {
                return candidate;
            }
        } else {
            first_failure = candidate;
            break;
        }
    }
    let mut low = best.saturating_add(1);
    let mut high = first_failure.saturating_sub(1);
    while low <= high {
        let middle = low + (high - low) / 2;
        if fits(middle) {
            best = middle;
            low = middle.saturating_add(1);
        } else {
            high = middle.saturating_sub(1);
        }
    }
    best
}

/// A byte selector's empty text field already includes its quotes. Price
/// the real frame (including changing decimal widths) and add only escapes
/// and bytes since the last accepted prefix. UTF-8 continuation bytes never
/// escape, so we can round down once after finding the last affordable byte.
pub(crate) fn largest_fitting_text_prefix(
    text: &str,
    start: u64,
    budget: usize,
    mut frame_bytes: impl FnMut(ToolOutputSelectorResult) -> serde_json::Result<usize>,
) -> serde_json::Result<usize> {
    let mut low = 0;
    let mut high = text.len().min(budget);
    let mut extra = 0;
    while low < high {
        let end = low + (high - low).div_ceil(2);
        let range = CanonicalByteRange::new(start, start + end as u64);
        let frame = frame_bytes(successful_byte_selector_result(range, &[]))?;
        let escapes = text.as_bytes()[low..end].iter()
            .map(|&byte| codex_utils_string::json_escape_extra_bytes(byte))
            .sum::<usize>();
        if frame.saturating_add(end).saturating_add(extra).saturating_add(escapes) <= budget {
            low = end;
            extra += escapes;
        } else {
            high = end - 1;
        }
    }
    Ok(text.floor_char_boundary(low))
}
