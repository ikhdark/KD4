//! Owns fitting typed fragments together with the selections recovered for them.

use std::path::Path;

use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionRange;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionV1;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;

use crate::tools::registry::output_projection::recovery::append_projection_recovery;
use crate::tools::registry::output_projection::recovery::drain_predetermined_artifact_selectors;
use crate::tools::registry::output_projection::recovery::drained_content_survived;
use crate::tools::registry::output_projection::recovery::mark_delivered_recovery_sections;
use crate::tools::registry::output_projection::recovery::validated_omitted_predetermined_selectors;
use crate::tools::registry::output_projection::rendering::BoundedModelProjection;
use crate::tools::registry::output_projection::rendering::render_projection_with_exact_metrics;
use crate::tools::registry::output_projection::rendering::serialize_projection_fragments;

/// What the producer offers to show, and what it asked to recover if omitted.
pub(super) struct TypedSelection<'a> {
    pub(super) projected_text: &'a str,
    pub(super) fragments: &'a [ToolOutputProjectionFragment],
    pub(super) predetermined_ranges: &'a [ToolOutputProjectionRange],
    pub(super) predetermined_json_pointers: &'a [ToolOutputProjectionJsonPointer],
}

/// Where the durable canonical output can be read back.
pub(super) struct RetainedCanonical<'a> {
    pub(super) codex_home: &'a Path,
    pub(super) thread_id: &'a str,
    pub(super) artifact_id: &'a str,
    pub(super) canonical: &'a CanonicalToolResult,
}

pub(super) async fn fit_typed_projection(
    envelope: ToolProjectionV1,
    selection: TypedSelection<'_>,
    retained: RetainedCanonical<'_>,
    applied_token_limit: usize,
    preserved_content_start: usize,
) -> Option<(
    BoundedModelProjection,
    Vec<Value>,
    Option<TurnTimingDeterministicContinuationReceipt>,
)> {
    let TypedSelection { projected_text, fragments, predetermined_ranges, predetermined_json_pointers } = selection;
    let RetainedCanonical { codex_home, thread_id, artifact_id, canonical } = retained;
    let may_drain = !predetermined_ranges.is_empty() || !predetermined_json_pointers.is_empty();
    let original_envelope = may_drain.then(|| envelope.clone());
    let fitted =
        serialize_projection_fragments(envelope, projected_text, fragments, applied_token_limit, &[])?;
    let mut merged = None;
    if let Some(mut original_envelope) = original_envelope {
        let base = fitted.envelope()?;
        let (ranges, pointers) = validated_omitted_predetermined_selectors(
            predetermined_ranges,
            predetermined_json_pointers,
            &base.sections,
            &canonical.json_pointers,
        );
        if !ranges.is_empty() || !pointers.is_empty() {
            let mut carrier = original_envelope.clone();
            carrier.result["selected_text"] = Value::String(String::new());
            for section in &mut carrier.sections {
                section.inclusion = ToolProjectionInclusion::Omitted;
            }
            carrier.omitted_sections = carrier.sections.iter().map(|section| section.id.clone()).collect();
            let carrier_tokens =
                approx_token_count(&render_projection_with_exact_metrics(&mut carrier)?);
            let recovery_budget = applied_token_limit
                .saturating_sub(carrier_tokens.min(base.model_approximate_tokens as usize));
            let (content, receipt) = drain_predetermined_artifact_selectors(
                codex_home,
                thread_id,
                artifact_id,
                &canonical.sha256,
                &ranges,
                &pointers,
                &base.sections,
                &canonical.json_pointers,
                recovery_budget,
                Some(canonical),
            )
            .await;
            if let Some(receipt) = receipt {
                let mut with_content = base.clone();
                append_projection_recovery(&mut with_content, &content);
                mark_delivered_recovery_sections(&mut with_content, &content);
                let rendered = render_projection_with_exact_metrics(&mut with_content)?;
                let recovered = if with_content.model_approximate_tokens
                    <= applied_token_limit as u64
                {
                    Some(BoundedModelProjection::Envelope {
                        envelope: Box::new(with_content),
                        rendered,
                    })
                } else {
                    append_projection_recovery(&mut original_envelope, &content);
                    serialize_projection_fragments(
                        original_envelope,
                        projected_text,
                        fragments,
                        applied_token_limit,
                        &content,
                    )
                };
                if let Some(recovered) = recovered
                    && recovered.envelope().is_some_and(|envelope| {
                        drained_content_survived(envelope, preserved_content_start, &content)
                    })
                {
                    merged = Some((recovered, content, Some(receipt)));
                }
            }
        }
    }
    // This fit is already final if no authenticated content was added.
    Some(merged.unwrap_or((fitted, Vec::new(), None)))
}
