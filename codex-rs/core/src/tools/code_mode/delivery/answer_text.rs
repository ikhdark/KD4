//! Owns reading a deliverable answer out of a cell response.

use codex_code_mode::RuntimeResponse;

use super::DeliveryRefusal;

pub(in crate::tools::code_mode) struct ValidatedDelivery {
    pub(in crate::tools::code_mode) text: String,
    pub(in crate::tools::code_mode) text_tokens: usize,
    pub(super) review: Option<crate::session::candidate_review::DeliveryScope>,
}

fn direct_delivery_text(
    response: &codex_code_mode::RuntimeResponse,
    limit: usize,
) -> Result<ValidatedDelivery, serde_json::Value> {
    use codex_code_mode::FunctionCallOutputContentItem;
    let content_items = match response {
        RuntimeResponse::Result { error_text: Some(_), .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::RuntimeError}));
        }
        RuntimeResponse::Result { output_loss: Some(_), .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::OutputLoss}));
        }
        RuntimeResponse::Result { content_items, .. } => content_items,
        RuntimeResponse::Terminated { .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::Terminated}));
        }
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::CellRunning}));
        }
    };
    // The runtime's own note precedes every item the cell printed. It is for
    // the author of the cell, not part of the answer.
    let content_items = match content_items.split_first() {
        Some((FunctionCallOutputContentItem::InputText { text }, answer))
            if text.starts_with(codex_code_mode::REGEX_ESCAPES_CORRECTED_NOTICE) => answer,
        _ => content_items.as_slice(),
    };
    let mut parts = Vec::with_capacity(content_items.len());
    let mut text_parts = Vec::new();
    for item in content_items {
        match item {
            FunctionCallOutputContentItem::InputText { text }
            | FunctionCallOutputContentItem::AttributedText { text, .. } => {
                text_parts.push(text.as_str());
                parts.push(text.clone());
            }
            FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                // Use the already-produced media; never fetch or re-encode it.
                // Reject Markdown delimiters/control characters rather than
                // allowing a media URL to introduce additional response text.
                let supported = image_url.split_once(':').is_some_and(|(scheme, rest)| {
                    ((scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
                        && rest.starts_with("//"))
                        || (scheme.eq_ignore_ascii_case("data")
                            && rest
                                .get(..6)
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/")))
                }) || std::path::Path::new(image_url).is_absolute();
                if image_url
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '<' | '>'))
                    || !supported
                {
                    return Err(serde_json::json!({"category":DeliveryRefusal::UnsupportedMedia}));
                }
                parts.push(format!("![image](<{image_url}>)"));
            }
        }
    }
    let message = parts.join("\n");
    if message.trim().is_empty() {
        return Err(serde_json::json!({"category":DeliveryRefusal::EmptyOutput}));
    }
    // Native media already crossed runtime byte admission. Charge only its
    // accompanying text, never base64 image bytes as model text tokens.
    let text_tokens = codex_utils_output_truncation::model_token_count(&text_parts.join("\n"));
    if text_tokens > limit {
        return Err(serde_json::json!({"category":DeliveryRefusal::OutputBudget, "limit":limit}));
    }
    Ok(ValidatedDelivery {
        text: message,
        text_tokens,
        review: None,
    })
}

pub(super) fn schema_validated_delivery(
    response: &codex_code_mode::RuntimeResponse,
    limit: usize,
    schema: Option<&crate::session::turn_context::PreparedOutputSchema>,
) -> Result<ValidatedDelivery, serde_json::Value> {
    let delivery = direct_delivery_text(response, limit)?;
    if let Some(schema) = schema {
        schema.validate_text(Some(&delivery.text))?;
    }
    Ok(delivery)
}
