use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageDetail {
    Auto,
    Low,
    High,
    Original,
}

pub const DEFAULT_IMAGE_DETAIL: ImageDetail = ImageDetail::High;

/// Producer-supplied attribution for the exact UTF-8 text of an output item.
/// All ranges are half-open byte offsets into that text.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OutputAttribution {
    pub source_frames: Vec<SourceFrame>,
    pub search_records: Vec<SearchRecord>,
    /// Set only by the private checked-answer emitter, never by text or console.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked_answer: bool,
}

/// The source label covers `label_start..body_start`, including its ending
/// newline. The source body covers `body_start..body_end`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceFrame {
    pub label_start: usize,
    pub body_start: usize,
    pub body_end: usize,
}

/// An exact byte range `start..end` of producer-declared search output and
/// the number of hits for its path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SearchRecord {
    pub start: usize,
    pub end: usize,
    pub path: String,
    pub hits: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FunctionCallOutputContentItem {
    InputText {
        text: String,
    },
    AttributedText {
        text: String,
        attribution: OutputAttribution,
    },
    InputImage {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ImageDetail>,
    },
}
