use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::openai_models::ModelInfo;

pub fn can_request_original_image_detail(model_info: &ModelInfo) -> bool {
    model_info.supports_image_detail_original
}

/// Reject unsupported Original image output without shifting item positions.
pub fn sanitize_original_image_detail(
    can_request_original_image_detail: bool,
    items: &mut [FunctionCallOutputContentItem],
) {
    if can_request_original_image_detail {
        return;
    }

    for item in items {
        if matches!(
            item,
            FunctionCallOutputContentItem::InputImage {
                detail: Some(ImageDetail::Original),
                ..
            }
        ) {
            *item = FunctionCallOutputContentItem::InputText {
                text: "Image not shown: `original` detail is unavailable for the current model. Use `low`, `high`, or omit the detail for the default.".to_string(),
            };
        }
    }
}
