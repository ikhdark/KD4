//! Owns the user input content model on the wire.

use std::path::PathBuf;

use codex_protocol::models::ImageDetail;
use codex_protocol::user_input::ByteRange as CoreByteRange;
use codex_protocol::user_input::TextElement as CoreTextElement;
use codex_protocol::user_input::UserInput as CoreUserInput;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

// User input types
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ByteRange {
    pub start: usize,
    pub end: usize,
}

impl From<CoreByteRange> for ByteRange {
    fn from(value: CoreByteRange) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

impl From<ByteRange> for CoreByteRange {
    fn from(value: ByteRange) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TextElement {
    /// Byte range in the parent `text` buffer that this element occupies.
    pub byte_range: ByteRange,
    /// Optional human-readable placeholder for the element, displayed in the UI.
    placeholder: Option<String>,
}

impl TextElement {
    pub fn new(byte_range: ByteRange, placeholder: Option<String>) -> Self {
        Self {
            byte_range,
            placeholder,
        }
    }

    pub fn set_placeholder(&mut self, placeholder: Option<String>) {
        self.placeholder = placeholder;
    }

    pub fn placeholder(&self) -> Option<&str> {
        self.placeholder.as_deref()
    }
}

impl From<CoreTextElement> for TextElement {
    fn from(value: CoreTextElement) -> Self {
        let (byte_range, placeholder) = value._into_parts_for_conversion_only();
        Self::new(byte_range.into(), placeholder)
    }
}

impl From<TextElement> for CoreTextElement {
    fn from(value: TextElement) -> Self {
        Self::new(value.byte_range.into(), value.placeholder)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum UserInput {
    Text {
        text: String,
        /// UI-defined spans within `text` used to render or persist special elements.
        #[serde(default)]
        text_elements: Vec<TextElement>,
    },
    Image {
        #[serde(default)]
        #[ts(optional = nullable)]
        detail: Option<ImageDetail>,
        url: String,
    },
    LocalImage {
        #[serde(default)]
        #[ts(optional = nullable)]
        detail: Option<ImageDetail>,
        path: PathBuf,
    },
    LocalPath {
        path: PathBuf,
        content: String,
    },
    Mention {
        name: String,
        path: String,
    },
}

// Requests accept omitted spans and placeholders. Keep the fully materialized
// UserInput and TextElement types for returned messages and queue snapshots.
#[derive(TS)]
#[ts(export_to = "v2/", tag = "type", rename_all = "camelCase")]
#[allow(dead_code)]
pub(in crate::protocol::v2) enum SubmittedUserInput {
    Text {
        text: String,
        #[ts(optional)]
        text_elements: Option<Vec<SubmittedTextElement>>,
    },
    #[ts(untagged)]
    Canonical(UserInput),
}

#[derive(TS)]
#[ts(export_to = "v2/", rename_all = "camelCase")]
#[allow(dead_code)]
pub(in crate::protocol::v2) struct SubmittedTextElement {
    byte_range: ByteRange,
    #[ts(optional = nullable)]
    placeholder: Option<String>,
}

impl UserInput {
    /// Project captured local paths to a text variant understood by upstream history clients.
    /// Request conversion remains lossless so model-side attachment budgets still apply.
    pub(crate) fn from_core_for_history(value: CoreUserInput) -> Self {
        match value {
            CoreUserInput::LocalPath { path, content } => Self::Text {
                text: format!("{}\n\n{content}", path.display()),
                text_elements: Vec::new(),
            },
            value => Self::from(value),
        }
    }

    pub fn into_core(self) -> CoreUserInput {
        match self {
            UserInput::Text {
                text,
                text_elements,
            } => CoreUserInput::Text {
                text,
                text_elements: text_elements.into_iter().map(Into::into).collect(),
            },
            UserInput::Image { url, detail } => CoreUserInput::Image {
                image_url: url,
                detail,
            },
            UserInput::LocalImage { path, detail } => CoreUserInput::LocalImage { path, detail },
            UserInput::LocalPath { path, content } => CoreUserInput::LocalPath { path, content },
            UserInput::Mention { name, path } => CoreUserInput::Mention { name, path },
        }
    }
}

impl From<CoreUserInput> for UserInput {
    fn from(value: CoreUserInput) -> Self {
        match value {
            CoreUserInput::Text {
                text,
                text_elements,
            } => UserInput::Text {
                text,
                text_elements: text_elements.into_iter().map(Into::into).collect(),
            },
            CoreUserInput::Image { image_url, detail } => UserInput::Image {
                url: image_url,
                detail,
            },
            CoreUserInput::LocalImage { path, detail } => UserInput::LocalImage { path, detail },
            CoreUserInput::LocalPath { path, content } => UserInput::LocalPath { path, content },
            CoreUserInput::Mention { name, path } => UserInput::Mention { name, path },
            _ => unreachable!("unsupported user input variant"),
        }
    }
}

impl UserInput {
    pub fn text_char_count(&self) -> usize {
        match self {
            UserInput::Text { text, .. } => text.chars().count(),
            UserInput::LocalPath { content, .. } => content.chars().count(),
            UserInput::Image { .. }
            | UserInput::LocalImage { .. }
            | UserInput::Mention { .. } => 0,
        }
    }
}
