use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_tools::CanonicalByteRange;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionSection;
use codex_tools::ToolProjectionV1;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;

use super::ProjectionRecoveryScope;
use super::fragments::select_typed_projection_fragments;
use super::recovery::mark_delivered_recovery_sections;

#[derive(Clone, Debug)]
pub(super) enum BoundedModelProjection {
    Envelope {
        envelope: Box<ToolProjectionV1>,
        rendered: String,
    },
    Fallback {
        rendered: String,
    },
}

impl BoundedModelProjection {
    pub(super) fn envelope(&self) -> Option<&ToolProjectionV1> {
        match self {
            Self::Envelope { envelope, .. } => Some(envelope),
            Self::Fallback { .. } => None,
        }
    }


    pub(in crate::tools::registry) fn rendered(&self) -> &str {
        match self {
            Self::Envelope { rendered, .. } | Self::Fallback { rendered, .. } => rendered,
        }
    }

    pub(super) fn into_rendered(self) -> String {
        match self {
            Self::Envelope { rendered, .. } | Self::Fallback { rendered } => rendered,
        }
    }
}

pub(super) fn project_borrowed_response_item(
    original: &ResponseInputItem,
    rendered: String,
    preserve_non_text_content: bool,
) -> ResponseInputItem {
    let project_function = |output: &FunctionCallOutputPayload, rendered| {
        let body = match &output.body {
            FunctionCallOutputBody::ContentItems(items) if preserve_non_text_content => {
                FunctionCallOutputBody::ContentItems(
                    std::iter::once(FunctionCallOutputContentItem::InputText { text: rendered })
                        .chain(items.iter().filter(|item| {
                            !matches!(item, FunctionCallOutputContentItem::InputText { .. })
                        }).cloned())
                        .collect(),
                )
            }
            _ => FunctionCallOutputBody::Text(rendered),
        };
        FunctionCallOutputPayload { body, success: output.success }
    };
    match original {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            ResponseInputItem::FunctionCallOutput {
                call_id: call_id.clone(),
                output: project_function(output, rendered),
            }
        }
        ResponseInputItem::CustomToolCallOutput { call_id, name, output } => {
            ResponseInputItem::CustomToolCallOutput {
                call_id: call_id.clone(),
                name: name.clone(),
                output: project_function(output, rendered),
            }
        }
        ResponseInputItem::McpToolCallOutput { call_id, output } => {
            let mut content = vec![serde_json::json!({ "type": "text", "text": rendered })];
            if preserve_non_text_content {
                content.extend(output.content.iter().filter(|item| {
                    item.get("type").and_then(Value::as_str) != Some("text")
                }).cloned());
            }
            ResponseInputItem::McpToolCallOutput {
                call_id: call_id.clone(),
                output: CallToolResult {
                    content,
                    structured_content: None,
                    is_error: output.is_error,
                    meta: output.meta.clone(),
                },
            }
        }
        other => other.clone(),
    }
}

pub(super) fn projected_response_item(
    original: ResponseInputItem,
    rendered: String,
    preserve_non_text_content: bool,
) -> ResponseInputItem {
    match original {
        ResponseInputItem::FunctionCallOutput {
            call_id,
            mut output,
        } => {
            output.body =
                projected_function_output_body(output.body, rendered, preserve_non_text_content);
            ResponseInputItem::FunctionCallOutput { call_id, output }
        }
        ResponseInputItem::CustomToolCallOutput {
            call_id,
            name,
            mut output,
        } => {
            output.body =
                projected_function_output_body(output.body, rendered, preserve_non_text_content);
            ResponseInputItem::CustomToolCallOutput {
                call_id,
                name,
                output,
            }
        }
        ResponseInputItem::McpToolCallOutput {
            call_id,
            mut output,
        } => {
            if preserve_non_text_content {
                output
                    .content
                    .retain(|item| item.get("type").and_then(Value::as_str) != Some("text"));
            } else {
                output.content.clear();
            }
            output.content.insert(
                0,
                serde_json::json!({
                    "type": "text",
                    "text": rendered,
                }),
            );
            output.structured_content = None;
            ResponseInputItem::McpToolCallOutput { call_id, output }
        }
        original => original,
    }
}

fn projected_function_output_body(
    original: FunctionCallOutputBody,
    rendered: String,
    preserve_non_text_content: bool,
) -> FunctionCallOutputBody {
    if !preserve_non_text_content {
        return FunctionCallOutputBody::Text(rendered);
    }
    let FunctionCallOutputBody::ContentItems(items) = original else {
        return FunctionCallOutputBody::Text(rendered);
    };
    FunctionCallOutputBody::ContentItems(
        std::iter::once(FunctionCallOutputContentItem::InputText { text: rendered })
            .chain(
                items.into_iter().filter(|item| {
                    !matches!(item, FunctionCallOutputContentItem::InputText { .. })
                }),
            )
            .collect(),
    )
}

pub(super) fn serialize_projection_fragments(
    mut envelope: ToolProjectionV1,
    output: &str,
    fragments: &[ToolOutputProjectionFragment],
    token_limit: usize,
    delivered_recovery: &[Value],
) -> Option<BoundedModelProjection> {
    // Spillable text remains subject to the requested limit. Structured control
    // state is not spillable, so the smallest typed carrier containing
    // `essential` defines a safe floor when that carrier alone exceeds the
    // request.
    let effective_limit = token_limit.max(1);
    mark_delivered_recovery_sections(&mut envelope, delivered_recovery);
    // The caller supplied the full selection and its actual inclusion state.
    // A pessimistic recovery directory cannot displace a fitting full result.
    if !codex_utils_string::approx_token_count_exceeds(output, effective_limit) {
        envelope.result["selected_text"] = Value::String(output.to_owned());
        let rendered = render_projection_with_exact_metrics(&mut envelope)?;
        if envelope.model_approximate_tokens <= effective_limit as u64 {
            return Some(BoundedModelProjection::Envelope { envelope: Box::new(envelope), rendered });
        }
    }
    envelope.result["selected_text"] = Value::String(String::new());
    // The recovery directory can grow when fitting marks sections omitted.
    // Reserve it up front, so payload selection never truncates an earlier cut.
    let mut header = envelope.clone();
    header.omitted_sections = header
        .sections
        .iter()
        .map(|section| section.id.clone())
        .collect();
    mark_delivered_recovery_sections(&mut header, delivered_recovery);
    let header_tokens = approx_token_count(&render_projection_with_exact_metrics(&mut header)?);
    let mut output_limit = effective_limit.saturating_sub(header_tokens.saturating_add(1));
    loop {
        let retained = if fragments.is_empty() {
            codex_utils_output_truncation::truncate_text_with_line_markers(output, output_limit)
        } else {
            let (text, selection) = select_typed_projection_fragments(fragments, output_limit);
            for section in &mut envelope.sections {
                section.inclusion = if selection.selected_ids.contains(&section.id)
                    && !selection.partial_ids.contains(&section.id)
                {
                    ToolProjectionInclusion::Included
                } else {
                    ToolProjectionInclusion::Omitted
                };
            }
            if let Some(facts) = envelope.result.get_mut("selection") {
                facts["mode"] = serde_json::json!(selection.mode);
                facts["available_fragments"] = selection.available_fragments.into();
                facts["selected_fragments"] = selection.selected_fragments.into();
                facts["exact_duplicates_removed"] = selection.exact_duplicates_removed.into();
                facts["selected_ids"] = serde_json::json!(selection.selected_ids);
                facts["partial_ids"] = serde_json::json!(selection.partial_ids);
                facts["omitted_inline_ids"] = serde_json::json!(selection.omitted_inline_ids);
            }
            text
        };
        if retained != output {
            for section in &mut envelope.sections {
                if fragments.is_empty() && section.inclusion == ToolProjectionInclusion::Included {
                    section.inclusion = ToolProjectionInclusion::Omitted;
                }
            }
            if fragments.is_empty()
                && let Some(selection) = envelope.result.get_mut("selection")
            {
                let selected = selection["selected_ids"].clone();
                selection["partial_ids"] = selected.clone();
                if retained.is_empty() {
                    let mut omitted = selection["omitted_inline_ids"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    omitted.extend(selected.as_array().cloned().unwrap_or_default());
                    selection["omitted_inline_ids"] = omitted.into();
                    selection["selected_ids"] = serde_json::json!([]);
                    selection["partial_ids"] = serde_json::json!([]);
                    selection["selected_fragments"] = 0.into();
                }
            }
        }
        super::refresh_omitted_sections(&mut envelope);
        // Fitting changes spillable selection, not the authenticated
        // recovery rows in preserved_content. Keep both inclusion sources.
        mark_delivered_recovery_sections(&mut envelope, delivered_recovery);
        envelope.result["selected_text"] = Value::String(retained);
        let rendered = render_projection_with_exact_metrics(&mut envelope)?;
        let rendered_tokens = approx_token_count(&rendered);
        if rendered_tokens <= effective_limit {
            return Some(BoundedModelProjection::Envelope { envelope: Box::new(envelope), rendered });
        }
        if output_limit == 0 {
            break;
        }
        output_limit = output_limit
            .saturating_sub((rendered_tokens - effective_limit).max(1))
            // Token estimates need not be monotonic across truncation markers
            // or UTF-8 boundaries. Bound retries geometrically, checking every
            // rendered candidate instead of assuming binary-search ordering.
            .min(output_limit - output_limit.div_ceil(4));
    }

    let essential = envelope
        .result
        .get("essential")
        .cloned()
        .unwrap_or(Value::Null);
    envelope.sections.clear();
    envelope.omitted_sections.clear();
    envelope.result = serde_json::json!({
        "essential": essential,
        "selected_text": "",
    });
    let rendered = render_projection_with_exact_metrics(&mut envelope)?;
    Some(BoundedModelProjection::Envelope { envelope: Box::new(envelope), rendered })
}

/// Section identities are independent of byte coverage. Send each byte at
/// most once without erasing aliases or parent/child identities from the directory.
fn recovery_byte_selectors(sections: &[ToolProjectionSection], canonical_bytes: u64) -> Vec<Value> {
    let mut ranges = sections
        .iter()
        .filter(|section| section.inclusion == ToolProjectionInclusion::Omitted)
        .filter_map(|section| section.canonical_range)
        .filter(|range| range.start < range.end && range.end <= canonical_bytes)
        .collect::<Vec<_>>();
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut normalized: Vec<CanonicalByteRange> = Vec::new();
    for range in ranges {
        // Leave already sufficient selectors small. Trimming the overlapping
        // prefix rather than growing the previous selector also preserves
        // reads that fit each fragment but could not fit one large union.
        let start = normalized.last().map_or(range.start, |last| range.start.max(last.end));
        if start < range.end {
            normalized.push(CanonicalByteRange::new(start, range.end));
        }
    }
    normalized
        .into_iter()
        .map(|range| serde_json::json!({"kind":"bytes", "start":range.start, "end":range.end}))
        .collect()
}

pub(super) fn render_projection_with_exact_metrics(envelope: &mut ToolProjectionV1) -> Option<String> {
    let selected_text = envelope.result["selected_text"]
        .as_str()
        .unwrap_or_default();
    let mut fields = envelope.result["essential"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    // Remove transport bookkeeping, not typed outcome or completeness. Tiny
    // budgets can remove every diagnostic line, leaving this as the only carrier.
    for key in [
        "chunk_id",
        "wall_time_seconds",
        "original_token_count",
        "original_token_count_is_approximate",
        "success",
        "raw_output_artifact_bytes",
        "raw_output_artifact_id",
        "changes_count",
        "environment_id",
        "nested_commands",
    ] {
        fields.remove(key);
    }
    fields.retain(|_, value| !value.is_null());
    let outcome_visible = fields.get("outcome").and_then(Value::as_str)
        == Some(envelope.outcome.as_str())
        || (envelope.outcome == ToolOutputOutcome::Success.projection_label()
            && fields.get("exit_code").and_then(Value::as_i64) == Some(0))
        || (envelope.outcome == ToolOutputOutcome::Failure.projection_label()
            && fields
                .get("exit_code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0));
    if !outcome_visible {
        // A producer outcome can describe effects, not execution success:
        // a failed multi-file patch can still have a committed prefix.
        let key = if fields.contains_key("outcome") { "tool_outcome" } else { "outcome" };
        fields.insert(key.into(), envelope.outcome.clone().into());
    }
    if !envelope.canonical_complete {
        fields.insert("canonical_complete".into(), false.into());
    }
    if selected_text.len() < envelope.canonical_bytes as usize {
        fields.insert("output_reduced".into(), true.into());
    }
    if let Some(artifact_id) = envelope.artifact_id.as_ref()
        && (!envelope.omitted_sections.is_empty()
            || selected_text.is_empty()
            || envelope.canonical_bytes > selected_text.len() as u64)
    {
        fields.insert(
            "artifact_id".to_string(),
            Value::String(artifact_id.clone()),
        );
        if !fields.contains_key("recovery") && envelope.canonical_bytes > 0 {
            // Section ranges are authoritative canonical addresses. A partial
            // section may include already shown bytes; do not present its full
            // range as an exact gap or infer coordinates from rendered markers.
            let mut selectors = recovery_byte_selectors(&envelope.sections, envelope.canonical_bytes);
            let scope = if selectors.is_empty() || selectors.len() > 64 {
                selectors = vec![serde_json::json!({"kind":"bytes", "start":0, "end":envelope.canonical_bytes})];
                ProjectionRecoveryScope::CanonicalResult
            } else {
                ProjectionRecoveryScope::OmittedSections
            };
            fields.insert("recovery_scope".into(), serde_json::json!(scope));
            fields.insert("recovery".into(), serde_json::json!({
                "tool":"read_tool_output", "arguments": {
                    "artifact_id":artifact_id, "selectors":selectors
                }
            }));
        }
        if !envelope.omitted_sections.is_empty() {
            fields.insert(
                "omitted_sections".to_string(),
                serde_json::json!(envelope.omitted_sections),
            );
        }
    }
    let mut parts = Vec::new();
    if !fields.is_empty() {
        parts.push(serde_json::to_string(&fields).ok()?);
    }
    if !selected_text.is_empty() {
        parts.push(selected_text.to_string());
    }
    if let Some(preserved) = envelope.result["preserved_content"].as_array() {
        for value in preserved {
            parts.push(
                value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string()),
            );
        }
    }
    let rendered = parts.join("\n");
    envelope.model_bytes = rendered.len() as u64;
    envelope.model_approximate_tokens = approx_token_count(&rendered) as u64;
    Some(rendered)
}

pub(in crate::tools::registry) fn preserved_non_text_content(response: &ResponseInputItem) -> Vec<Value> {
    let output = match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => output,
        ResponseInputItem::McpToolCallOutput { output, .. } => {
            return output
                .content
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) != Some("text"))
                .cloned()
                .collect();
        }
        _ => return Vec::new(),
    };
    let FunctionCallOutputBody::ContentItems(items) = &output.body else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| !matches!(item, FunctionCallOutputContentItem::InputText { .. }))
        .filter_map(|item| serde_json::to_value(item).ok())
        .collect()
}

pub(super) fn non_text_projection_token_cost(content: &[Value]) -> usize {
    // Typed images are charged and validated by image_preparation, not by
    // serializing their base64 as text. MCP's native content remains separate.
    let text_budgeted = content
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) != Some("input_image"))
        .collect::<Vec<_>>();
    if text_budgeted.is_empty() {
        return 0;
    }
    serialized_json_byte_cost(&text_budgeted)
        .map(|bytes| codex_utils_string::TokenCountEstimate::from_byte_count(bytes).tokens())
        .unwrap_or(usize::MAX)
}

pub(super) fn non_text_projection_byte_cost(content: &[Value]) -> usize {
    if content.is_empty() {
        return 0;
    }
    serialized_json_byte_cost(content).unwrap_or(usize::MAX)
}

fn serialized_json_byte_cost(value: &(impl serde::Serialize + ?Sized)) -> Result<usize, serde_json::Error> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("serialized byte count overflowed"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}
