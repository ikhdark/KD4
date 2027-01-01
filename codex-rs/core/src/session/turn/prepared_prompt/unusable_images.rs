//! Owns leaving out images that a request cannot carry. History keeps every original.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::is_local_image_open_tag_text;
use codex_protocol::openai_models::InputModality;
use sha2::Digest;

use crate::client_common::Prompt;
use crate::context_manager::is_user_turn_boundary;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const REFUSED_IMAGE: &str =
    "[An image was left out here: the provider refused a request with it as invalid. You have not seen it.]";
const IMAGE_FOR_ANOTHER_MODEL: &str =
    "[An image was left out here: the current model only reads text. You have not seen it.]";
const UNNAMED_IMAGE: &str = "an image without a file name";

type ImageHash = [u8; 32];

/// Images of requests that the provider refused for an invalid image. It does not say which.
#[derive(Default)]
struct RefusedImages(Mutex<HashSet<ImageHash>>);

impl RefusedImages {
    fn of(sess: &Session) -> Arc<Self> {
        sess.services.session_extension_data.get_or_init(Self::default)
    }

    fn hashes(&self) -> std::sync::MutexGuard<'_, HashSet<ImageHash>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn hash(image_url: &str) -> ImageHash {
    sha2::Sha256::digest(image_url.as_bytes()).into()
}

/// The images of one item, each with the text in front of it, which names the file.
fn images(item: &ResponseItem) -> Vec<(&str, Option<&str>)> {
    let mut found = Vec::new();
    let mut before = None;
    match item {
        ResponseItem::Message { content, .. } => for part in content {
            match part {
                ContentItem::InputText { text } => before = Some(text.as_str()),
                ContentItem::InputImage { image_url, .. } => found.push((image_url.as_str(), before.take())),
                _ => before = None,
            }
        },
        ResponseItem::FunctionCallOutput { output, .. } | ResponseItem::CustomToolCallOutput { output, .. } => {
            for part in output.content_items().into_iter().flatten() {
                match part {
                    FunctionCallOutputContentItem::InputText { text } => before = Some(text.as_str()),
                    FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                        found.push((image_url.as_str(), before.take()));
                    }
                    _ => before = None,
                }
            }
        }
        _ => {}
    }
    found
}

fn name(before: Option<&str>) -> String {
    before
        .filter(|text| is_local_image_open_tag_text(text))
        .and_then(|text| text.split_once("path=\"")?.1.split_once('"'))
        .map_or_else(|| UNNAMED_IMAGE.to_owned(), |(path, _)| path.to_owned())
}

/// Remembers the images that the refusal can mean and names them. Only those that came after the
/// last thing the model wrote can be new to the provider. If there are none, or leaving them out
/// did not help, it can be any. Empty if every image is left out already.
pub(in crate::session::turn) async fn refuse_images(sess: &Session) -> Vec<String> {
    let history = sess.clone_history().await;
    let items = history.raw_items();
    let newest = items.iter().rposition(|item| match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. } => true,
        _ => false,
    }).map_or(0, |index| index + 1);
    let refused = RefusedImages::of(sess);
    let mut refused = refused.hashes();
    for candidates in [&items[newest..], items] {
        let names = candidates.iter().flat_map(images)
            .filter(|(image_url, _)| refused.insert(hash(image_url)))
            .map(|(_, before)| name(before))
            .collect::<Vec<_>>();
        if !names.is_empty() {
            return names;
        }
    }
    Vec::new()
}

/// Which images of earlier messages a request needs to carry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageUse {
    /// The newest message has to reach the model with its images, or the turn stops.
    Answer,
    /// A summary is better off without an image than not written.
    Summary,
}

pub(crate) struct ImagesLeftOut {
    pub(crate) prompt: Prompt,
    /// Some of them only because this model reads no images.
    pub(crate) for_text_model: bool,
}

/// `None` if the prompt can go as it is.
pub(crate) fn leave_out_images(
    sess: &Session, turn: &TurnContext, prompt: &Prompt, image_use: ImageUse,
) -> Option<ImagesLeftOut> {
    let text_only = !turn.model_info.input_modalities.contains(&InputModality::Image);
    let refused = RefusedImages::of(sess);
    let refused = refused.hashes();
    if !text_only && refused.is_empty() {
        return None;
    }
    let required_from = match image_use {
        ImageUse::Answer => prompt.input.iter().rposition(is_user_turn_boundary).unwrap_or(0),
        ImageUse::Summary => prompt.input.len(),
    };
    let mut changed = None::<Vec<ResponseItem>>;
    let mut for_text_model = false;
    for (index, item) in prompt.input.iter().enumerate() {
        let optional = text_only && index < required_from;
        let note = |image_url: &str| {
            if !refused.is_empty() && refused.contains(&hash(image_url)) {
                Some(REFUSED_IMAGE)
            } else {
                optional.then_some(IMAGE_FOR_ANOTHER_MODEL)
            }
        };
        let generated = optional
            && matches!(item, ResponseItem::ImageGenerationCall { result: Some(image), .. } if !image.is_empty());
        if !generated && !images(item).iter().any(|(image_url, _)| note(image_url).is_some()) {
            continue;
        }
        for_text_model |= optional;
        match &mut changed.get_or_insert_with(|| prompt.input.to_vec())[index] {
            ResponseItem::Message { content, .. } => for part in content {
                if let ContentItem::InputImage { image_url, .. } = part && let Some(text) = note(image_url) {
                    *part = ContentItem::InputText { text: text.to_owned() };
                }
            },
            ResponseItem::FunctionCallOutput { output, .. } | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let FunctionCallOutputBody::ContentItems(parts) = &mut output.body {
                    for part in parts {
                        if let FunctionCallOutputContentItem::InputImage { image_url, .. } = part
                            && let Some(text) = note(image_url)
                        {
                            *part = FunctionCallOutputContentItem::InputText { text: text.to_owned() };
                        }
                    }
                }
            }
            ResponseItem::ImageGenerationCall { result, .. } => *result = None,
            _ => {}
        }
    }
    let input = changed?;
    let mut prompt = prompt.clone();
    prompt.input = input.into();
    Some(ImagesLeftOut { prompt, for_text_model })
}
