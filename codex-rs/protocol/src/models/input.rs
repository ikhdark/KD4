//! Response input, local image preparation and bounded local path context.

mod image_url;
mod local_image;
mod local_path_context;

use std::path::Path;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::mcp::CallToolResult;
use crate::user_input::UserInput;

use super::FunctionCallOutputBody;
use super::FunctionCallOutputPayload;
use super::MessagePhase;
use super::ResponseItem;
pub use image_url::ImageUrlKind;
pub use image_url::classify_image_url;
pub use image_url::image_url_error;
pub use local_image::LocalImagePreparation;
pub use local_image::is_image_close_tag_text;
pub use local_image::is_image_open_tag_text;
pub use local_image::is_local_image_close_tag_text;
pub use local_image::is_local_image_open_tag_text;
pub use local_image::local_image_content_items_from_acquired_bytes;
pub use local_image::local_image_content_items_with_label_number;
pub use local_image::local_image_label_text;
pub use local_image::local_image_open_tag_text_with_path;
pub use local_path_context::attachment_locator;
pub use local_path_context::attachment_locator_estimate;
pub use local_path_context::attachment_locators_fit;
pub use local_path_context::LOCAL_PATH_CONTEXT_EXCEEDED;
pub use local_path_context::local_path_context_fits;
use local_path_context::LOCAL_PATH_CONTEXT_METADATA_OMISSION;
use local_path_context::LocalPathDemand;
use local_path_context::local_path_budgets;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseInputItem {
    Message {
        role: String,
        content: Vec<ContentItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        phase: Option<MessagePhase>,
    },
    FunctionCallOutput {
        call_id: String,
        #[ts(as = "FunctionCallOutputBody")]
        #[schemars(with = "FunctionCallOutputBody")]
        output: FunctionCallOutputPayload,
    },
    McpToolCallOutput {
        call_id: String,
        output: CallToolResult,
    },
    CustomToolCallOutput {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
        #[ts(as = "FunctionCallOutputBody")]
        #[schemars(with = "FunctionCallOutputBody")]
        output: FunctionCallOutputPayload,
    },
    ToolSearchOutput {
        call_id: String,
        status: String,
        execution: String,
        tools: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        omitted_result_count: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentItem {
    InputText {
        text: String,
    },
    InputImage {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<ImageDetail>,
        /// Live admission requires this attachment; restored history is optional.
        #[serde(skip)]
        #[schemars(skip)]
        #[ts(skip)]
        required: bool,
    },
    OutputText {
        text: String,
    },
    /// Provider refusal content, retained as a distinct type in history and replay.
    Refusal {
        refusal: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessageInputContent {
    InputText { text: String },
    EncryptedContent { encrypted_content: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum ImageDetail {
    Auto,
    Low,
    High,
    Original,
}

pub const DEFAULT_IMAGE_DETAIL: ImageDetail = ImageDetail::High;

pub const VIEW_IMAGE_TOOL_NAME: &str = "view_image";

impl From<ResponseInputItem> for ResponseItem {
    fn from(item: ResponseInputItem) -> Self {
        match item {
            ResponseInputItem::Message {
                role,
                content,
                phase,
            } => Self::Message {
                role,
                content,
                id: None,
                phase,
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseInputItem::FunctionCallOutput { call_id, output } => Self::FunctionCallOutput {
                id: None,
                call_id,
                output,
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseInputItem::McpToolCallOutput { call_id, output } => {
                let output = output.into_function_call_output_payload();
                Self::FunctionCallOutput {
                    id: None,
                    call_id,
                    output,
                    internal_chat_message_metadata_passthrough: None,
                }
            }
            ResponseInputItem::CustomToolCallOutput {
                call_id,
                name,
                output,
            } => Self::CustomToolCallOutput {
                id: None,
                call_id,
                name,
                output,
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseInputItem::ToolSearchOutput {
                call_id,
                status,
                execution,
                tools,
                omitted_result_count,
            } => Self::ToolSearchOutput {
                call_id: Some(call_id),
                status,
                execution,
                tools,
                omitted_result_count,
                id: None,
                internal_chat_message_metadata_passthrough: None,
            },
        }
    }
}

impl From<Vec<UserInput>> for ResponseInputItem {
    fn from(items: Vec<UserInput>) -> Self {
        Self::from_user_input(items, LocalImagePreparation::Process)
    }
}

impl ResponseInputItem {
    pub fn from_user_input(
        items: Vec<UserInput>,
        local_image_preparation: LocalImagePreparation,
    ) -> Self {
        Self::from_user_input_with_local_images(
            items,
            local_image_preparation,
            codex_utils_image::read_image_source,
        )
    }

    pub fn from_user_input_with_local_images(
        items: Vec<UserInput>,
        local_image_preparation: LocalImagePreparation,
        mut read_image: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
    ) -> Self {
        Self::from_user_input_with_local_image_content(items, |path, index, detail| {
            local_image_content_items_from_acquired_bytes(
                path,
                read_image(path),
                index,
                detail,
                local_image_preparation,
            )
        })
    }

    /// Conversion after acquisition lets async owners supply bounded snapshots
    /// without reading local files synchronously on the session worker.
    pub fn from_user_input_with_local_image_content(
        items: Vec<UserInput>,
        mut local_image: impl FnMut(&Path, usize, ImageDetail) -> Vec<ContentItem>,
    ) -> Self {
        let mut image_index = 0;
        let path_demands: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                UserInput::LocalPath { path, content } => Some(LocalPathDemand::new(path, content)),
                _ => None,
            })
            .collect();
        let path_budgets = local_path_budgets(&path_demands);
        let mut paths = path_demands.into_iter().zip(path_budgets);
        let mut path_group_omission_emitted = false;
        Self::Message {
            role: "user".to_string(),
            content: items
                .into_iter()
                .flat_map(|c| match c {
                    UserInput::Text { text, .. } => vec![ContentItem::InputText { text }],
                    UserInput::Image {
                        image_url, detail, ..
                    } => {
                        image_index += 1;
                        let detail = detail.unwrap_or(DEFAULT_IMAGE_DETAIL);
                        vec![ContentItem::InputImage {
                            image_url,
                            detail: Some(detail),
                            required: false,
                        }]
                    }
                    UserInput::LocalImage { path, detail, .. } => {
                        image_index += 1;
                        let detail = detail.unwrap_or(DEFAULT_IMAGE_DETAIL);
                        local_image(&path, image_index, detail)
                    }
                    UserInput::LocalPath { content, .. } => {
                        let Some((demand, budget)) = paths.next() else {
                            unreachable!("one demand per local path");
                        };
                        let text = match budget {
                            Some(budget) => demand.render(&content, budget),
                            None if path_group_omission_emitted => return Vec::new(),
                            None => {
                                path_group_omission_emitted = true;
                                LOCAL_PATH_CONTEXT_METADATA_OMISSION.to_string()
                            }
                        };
                        vec![ContentItem::InputText { text }]
                    }
                    UserInput::Mention { .. } => Vec::new(), // Tool bodies are injected later in core
                })
                .collect::<Vec<ContentItem>>(),
            phase: None,
        }
    }
}
