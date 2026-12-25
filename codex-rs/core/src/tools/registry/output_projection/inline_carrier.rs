//! Owns the packet that carries a cell's fitted display with its pending continuations.

use serde_json::Value;

use crate::tools::registry::output_projection::cell_paging::CellGap;
use crate::tools::registry::output_projection::envelope_draft::EnvelopeDraft;
use crate::tools::registry::output_projection::rendering::BoundedModelProjection;
use crate::tools::registry::output_projection::rendering::render_projection_with_exact_metrics;

pub(super) enum InlineCarrier {
    Fits(BoundedModelProjection),
    /// Ordinary admission delivers the output instead.
    Displaced,
}

/// `None` when the packet cannot be rendered at all.
pub(super) fn fit_inline_carrier(
    draft: &EnvelopeDraft<'_>,
    essential_inline: &Value,
    projected_text: &str,
    artifact_id: Option<String>,
    gap: &CellGap<'_>,
    applied_token_limit: usize,
    cell_token_limit: Option<usize>,
) -> Option<InlineCarrier> {
    let mut essential_inline = essential_inline.clone();
    // The canonical body includes archival-only nested diagnostics.
    // Use the cell's fitted display, including its live command controls.
            // Recovery belongs to the envelope, never to a substring of tool output.
    if let Some(id) = artifact_id.as_deref() {
        essential_inline["cell_output_recovery"] = gap.cell_recovery(id);
    } else if gap.visible_output_truncated {
        essential_inline["cell_output_recovery"] = serde_json::json!({"status":"saved_output_unavailable"});
    }
    let mut envelope = draft.new_envelope(&essential_inline, projected_text, artifact_id);
    let rendered = render_projection_with_exact_metrics(&mut envelope)?;
    // If the header alone displaces producer output, use ordinary
    // admission below, including its compact recovery notice. Recutting
    // this packet would invalidate the producer's exact gap selectors.
    let fits = envelope.model_approximate_tokens <= applied_token_limit as u64
        && cell_token_limit.is_none_or(|cap|
            codex_utils_output_truncation::model_token_count_capped(&rendered, cap) <= cap);
    if !fits {
        return Some(InlineCarrier::Displaced);
    }
    Some(InlineCarrier::Fits(BoundedModelProjection::Envelope {
        envelope: Box::new(envelope),
        rendered,
    }))
}
