//! Owns access to the model-visible text of a tool output item.

use std::borrow::Cow;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;

pub fn canonical_textual_output_identity(
    item: &ResponseItem,
) -> Option<(&str, Cow<'_, str>)> {
    let (call_id, body) = textual_output_body(item)?;
    canonical_model_visible_output_text(body).map(|text| (call_id, text))
}

fn textual_output(item: &ResponseItem) -> Option<(&str, &FunctionCallOutputPayload)> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => Some((call_id, output)),
        _ => None,
    }
}

pub(super) fn textual_output_body(item: &ResponseItem) -> Option<(&str, &FunctionCallOutputBody)> {
    let (call_id, output) = textual_output(item)?;
    Some((call_id, &output.body))
}

pub(super) fn response_item_output_success(item: &ResponseItem) -> Option<bool> {
    textual_output(item)?.1.success
}

pub(super) fn textual_output_body_mut(item: &mut ResponseItem) -> Option<(&str, &mut FunctionCallOutputBody)> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => Some((call_id.as_str(), &mut output.body)),
        _ => None,
    }
}

pub(super) fn has_non_text_output(item: &ResponseItem) -> bool {
    let Some((_, FunctionCallOutputBody::ContentItems(items))) = textual_output_body(item) else {
        return false;
    };
    items.iter().any(|item| !matches!(item, FunctionCallOutputContentItem::InputText { .. }))
}

pub(super) fn canonical_model_visible_output_text(body: &FunctionCallOutputBody) -> Option<Cow<'_, str>> {
    body.joined_text()
}

/// Replace only text, preserving images and opaque parts in their original order.
pub fn replace_model_visible_output_text(body: &mut FunctionCallOutputBody, replacement: String) {
    match body {
        FunctionCallOutputBody::Text(text) => *text = replacement,
        FunctionCallOutputBody::ContentItems(items) => {
            let mut replacement = Some(replacement);
            items.retain_mut(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => {
                    let Some(replacement) = replacement.take() else {
                        return false;
                    };
                    *text = replacement;
                    true
                }
                FunctionCallOutputContentItem::InputImage { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => true,
            });
        }
    }
}

pub(super) fn textual_output_identity(item: &ResponseItem) -> Option<(&str, &str)> {
    let (call_id, body) = textual_output_body(item)?;
    model_visible_output_text(body).map(|text| (call_id, text))
}

fn model_visible_output_text(body: &FunctionCallOutputBody) -> Option<&str> {
    body.single_text()
}
