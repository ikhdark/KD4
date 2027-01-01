//! Owns showing an image as soon as a tool has opened or generated it.

use codex_code_mode_protocol::DEFAULT_IMAGE_DETAIL;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_protocol::ToolName;
use codex_protocol::models::VIEW_IMAGE_TOOL_NAME;
use serde::Deserialize;
use serde_json::Value;

use super::RuntimeState;

const IMAGE_GENERATION: (&str, &str) = ("image_gen", "imagegen");

fn gives_an_image(tool: &ToolName) -> bool {
    match &tool.namespace {
        None => tool.name == VIEW_IMAGE_TOOL_NAME,
        Some(namespace) => (namespace.as_str(), tool.name.as_str()) == IMAGE_GENERATION,
    }
}

/// Images that are in the output already, so that a script which shows them as well adds nothing.
#[derive(Default)]
pub(super) struct OpenedImages(Vec<FunctionCallOutputContentItem>);

impl OpenedImages {
    pub(super) fn is_shown(&self, image: &FunctionCallOutputContentItem) -> bool {
        self.0.contains(image)
    }
}

pub(super) fn show(state: &mut RuntimeState, tool: &ToolName, result: &Value) {
    if !gives_an_image(tool) {
        return;
    }
    let Some(image_url) = result["image_url"].as_str() else { return };
    let image = FunctionCallOutputContentItem::InputImage {
        image_url: image_url.to_owned(),
        detail: Deserialize::deserialize(&result["detail"]).ok().or(Some(DEFAULT_IMAGE_DETAIL)),
    };
    state.emit_output(image.clone());
    state.opened_images.0.push(image);
    if let Some(hint) = result["output_hint"].as_str() {
        state.emit_output(FunctionCallOutputContentItem::InputText { text: hint.to_owned() });
    }
}