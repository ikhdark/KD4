//! Owns the text notice that replaces an optional restored image.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

const RESTORED_IMAGE_UNAVAILABLE: &str =
    "[This restored image is not available to the current text-only model. Switch to an image-capable model if the image is needed.]";

pub(super) fn project_restored_user_images(items: &mut [ResponseItem]) -> bool {
    let mut omitted = false;
    for item in items {
        if let Some(projected) = restored_user_image_projection(item) {
            *item = projected;
            omitted = true;
        }
    }
    omitted
}

// Live user images are marked required before history admission. Only the
// optional user-message form restored from history may be replaced; tool and
// generated images have no such omission contract.
pub fn restored_user_image_projection(item: &ResponseItem) -> Option<ResponseItem> {
    let ResponseItem::Message {
        id,
        role,
        content,
        phase,
        internal_chat_message_metadata_passthrough,
    } = item else {
        return None;
    };
    let optional_image = |part: &ContentItem| {
        matches!(part, ContentItem::InputImage { required: false, .. })
    };
    if role != "user" || !content.iter().any(optional_image) {
        return None;
    }
    Some(ResponseItem::Message {
        id: id.clone(),
        role: role.clone(),
        content: content.iter().map(|part| {
            if optional_image(part) {
                ContentItem::InputText {
                    text: RESTORED_IMAGE_UNAVAILABLE.to_string(),
                }
            } else {
                part.clone()
            }
        }).collect(),
        phase: phase.clone(),
        internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough.clone(),
    })
}
