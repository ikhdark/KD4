//! Owns the recovery notice that fits the remaining room.

use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::OUTPUT_TRUNCATED_START;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;

use super::ProjectionRecoveryScope;
use super::fragments::bounded_fragment_text;
use super::rendering::BoundedModelProjection;
use crate::tools::registry::output_projection::cell_paging::CellGap;
use crate::tools::registry::unavailable_delivery::cell_recovery_receipt;

/// Below this a fitted text says nothing that the recovery notice does not say.
const MIN_REFIT_TOKENS: usize = 32;

fn output_lost() -> String {
    format!("{OUTPUT_TRUNCATED_START}; saved output unavailable]")
}

fn output_truncated() -> String {
    format!("{OUTPUT_TRUNCATED_START}]")
}

/// The packet a producer already bounded, with the room left beside it.
pub(super) struct ProducerPacket<'a> {
    original_output_text: &'a str,
    cell_token_limit: Option<usize>,
    fit_limit: Option<usize>,
}

impl<'a> ProducerPacket<'a> {
    pub(super) fn new(
        original_output_text: &'a str,
        essential_inline: &Value,
        cell_token_limit: Option<usize>,
    ) -> Self {
        // Admission preserves the producer's packet rather than applying the
        // hypothetical generic projection. Count its actual truncation, including
        // when artifact storage fails, without projecting nested results twice.
        let producer_limit = essential_inline
            .get("cell_output_packet_token_limit")
            .and_then(Value::as_u64)
            .and_then(|limit| usize::try_from(limit).ok());
        let fit_limit = producer_limit.into_iter().chain(cell_token_limit).min();
        Self { original_output_text, cell_token_limit, fit_limit }
    }

    fn fits(&self, text: &str) -> bool {
        self.fit_limit.is_none_or(|limit| {
            codex_utils_output_truncation::model_token_count(text) <= limit
        })
    }

    // A tiny soft request can leave only mandatory controls. Never recut
    // those or widen the discretionary text budget to deliver the recovery
    // ID. Check the entire joined control against the actual cell ceiling.
    fn append_control(&self, notice: &str) -> Option<String> {
        let original_output_text = self.original_output_text;
        let text = if original_output_text.is_empty() {
            notice.to_owned()
        } else {
            format!("{original_output_text}\n{notice}")
        };
        self.cell_token_limit.or(self.fit_limit).is_none_or(|limit| {
            codex_utils_output_truncation::model_token_count_capped(&text, limit) <= limit
        }).then_some(text)
    }

    /// The truncated packet when nothing was retained to recover it from.
    pub(super) fn without_artifact(&self) -> String {
        self.append_control(&output_lost())
            .or_else(|| self.append_control(&output_truncated()))
            .unwrap_or_else(|| self.original_output_text.to_owned())
    }

    /// The truncated packet with its recovery, and the host receipt that carries
    /// the exact selectors when they do not fit inline.
    pub(super) fn with_artifact(
        &self,
        artifact_id: &str,
        gap: &CellGap<'_>,
        nested_result_directory: Option<&Value>,
        origin_call_id: &str,
        live_code_mode_output: bool,
    ) -> Option<(String, Option<ResponseItem>)> {
        let mut deferred_cell_recovery = None;
        let qualified = self.original_output_text;
        let scope = if gap.missing_selector.is_some() {
            ProjectionRecoveryScope::OmittedOutput
        } else {
            ProjectionRecoveryScope::PrefixDiscovery
        };
        let mut compact = serde_json::json!({
            "output_truncated": true,
            "artifact_id": artifact_id,
            "recovery_tool": "read_tool_output",
            "recovery_scope": scope,
            "recovery": gap.cell_recovery(artifact_id),
        });
        if let Some(directory) = nested_result_directory {
            compact["nested_result_directory"] = directory.clone();
        }
        let fits = |text: &str| self.fits(text);
        let mut compact_text = || {
            let full = format!("{qualified}\n{compact}");
            if fits(&full) {
                return full;
            }
            // The ordered host receipt carries exact selectors when only
            // the ID (or less) fits alongside the original output. A soft
            // display cap is not evidence of physical context starvation.
            let mut defer = |text| {
                deferred_cell_recovery = Some(cell_recovery_receipt(
                    origin_call_id, compact.clone(),
                ));
                text
            };
            let minimal = serde_json::json!({"output_truncated": true, "artifact_id": artifact_id}).to_string();
            let Some(joined) = self.append_control(&minimal) else {
                let id = serde_json::json!({"artifact_id":artifact_id}).to_string();
                if let Some(text) = self.append_control(&id)
                    .or_else(|| self.append_control(&format!("artifact_id:{artifact_id}")))
                {
                    return defer(text);
                }
                return defer(self.append_control(&output_truncated()).unwrap_or_else(|| qualified.to_owned()));
            };
            if live_code_mode_output || !fits(&joined) {
                return defer(joined);
            }
            // A second cut can remove lines outside the producer's gaps.
            // In that case offer the entire canonical output, not a stale
            // omission directory. A tiny budget may fit only the ID.
            let mut recovery = compact.clone();
            recovery["recovery_scope"] = serde_json::json!(ProjectionRecoveryScope::FullOutput);
            recovery["recovery"]["arguments"]["selectors"] = serde_json::json!([
                {"kind":"bytes", "start":0, "end":gap.canonical_bytes}
            ]);
            let tail = recovery.to_string();
            if !fits(&tail) {
                return defer(joined);
            }
            let mut budget = self.fit_limit.unwrap_or(usize::MAX).saturating_sub(
                codex_utils_output_truncation::model_token_count(&tail),
            );
            while budget > 0 {
                let preview = bounded_fragment_text(qualified, budget);
                let joined = format!("{preview}\n{tail}");
                if fits(&joined) {
                    return joined;
                }
                budget /= 2;
            }
            tail
        };
        let text = if let Some(pages) = &gap.pages {
            let continuation = pages.continuation();
            let mut notice = compact.clone();
            notice["recovery"]["arguments"]["selectors"] = serde_json::json!(pages.selectors);
            notice["recovery"]["arguments"]["max_bytes"] = pages.max_bytes.into();
            notice["recovery"]["arguments"]["cell_recovery"] = true.into();
            if let Some(continuation) = continuation {
                notice["continuation"] = continuation;
            }
            let text = format!("{qualified}\n{notice}");
            if fits(&text) {
                text
            } else {
                // Fall back to the durable directory of the same arguments.
                compact_text()
            }
        } else {
            compact_text()
        };
        Some((text, deferred_cell_recovery))
    }
}

/// The text was fitted to tokens and is mostly only a little too long in bytes.
fn fit_bytes(
    max_bytes: usize,
    refit: impl Fn(usize) -> Option<BoundedModelProjection>,
) -> Option<BoundedModelProjection> {
    let mut token_limit = max_bytes / 4;
    while token_limit >= MIN_REFIT_TOKENS {
        let fitted = refit(token_limit)?;
        if fitted.rendered().len() <= max_bytes {
            return Some(fitted);
        }
        token_limit /= 2;
    }
    None
}

pub(super) fn overflow_notice(
    direct_history_bytes: usize,
    projection_truncated: bool,
    artifact_id: &String,
    bounded: BoundedModelProjection,
    drained_content: Vec<Value>,
    deterministic_continuation_receipt: Option<
        codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt,
    >,
    refit: impl Fn(usize) -> Option<BoundedModelProjection>,
) -> Option<(
    bool,
    BoundedModelProjection,
    Vec<Value>,
    Option<codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt>,
)> {
    let history_overflow = bounded.rendered().len() > direct_history_bytes;
    let projection_truncated = projection_truncated || history_overflow;
    let (bounded, drained_content, deterministic_continuation_receipt) =
        if let Some(smaller) = history_overflow
            .then(|| fit_bytes(direct_history_bytes, refit))
            .flatten()
        {
            (smaller, Vec::new(), None)
        } else if history_overflow {
            let mut compact = bounded.envelope()?.clone();
            compact.result = serde_json::json!({"selected_text":""});
            compact.omitted_sections = compact.sections.iter().map(|section| section.id.clone()).collect();
            let notice = serde_json::json!({"complete":false,"output_truncated":true,
                "artifact_id":*artifact_id,"recovery_tool":"read_tool_output"});
            let rendered = [
                notice.to_string(),
                serde_json::json!({"artifact_id":*artifact_id,"complete":false}).to_string(),
                serde_json::json!({"artifact_id":*artifact_id}).to_string(),
                r#"{"complete":false}"#.to_owned(), "{}".to_owned(),
            ].into_iter().find(|s| s.len() <= direct_history_bytes).unwrap_or_default();
            compact.model_bytes = rendered.len() as u64;
            compact.model_approximate_tokens = approx_token_count(&rendered) as u64;
            (BoundedModelProjection::Envelope { envelope: Box::new(compact), rendered }, Vec::new(), None)
        } else {
            (bounded, drained_content, deterministic_continuation_receipt)
        };
    Some((projection_truncated, bounded, drained_content, deterministic_continuation_receipt))
}
