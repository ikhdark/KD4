use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::models::ImageDetail;

pub const USER_INPUT_ITEM_ID_BASE: &str = "msg_user";

// The state store retains arbitrary historical kind values. Only these
// two identities are issued by live client admission.
#[derive(Clone, Copy)]
pub enum InputReceiptKind {
    Start,
    Steer,
}

impl InputReceiptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Steer => "steer",
        }
    }
}

/// Admission, cold recovery and historical projection must derive the same
/// item ID without retaining the request payload. The tuple contains only
/// strings, so no JSON object-key canonicalization is needed.
pub fn input_receipt_suffix(
    thread_id: crate::ThreadId,
    kind: &str,
    scope: &str,
    client_id: &str,
) -> std::io::Result<String> {
    use sha2::Digest;

    let tuple = (thread_id.to_string(), kind, scope, client_id);
    let bytes = serde_json::to_vec(&tuple).map_err(std::io::Error::other)?;
    Ok(hex::encode(sha2::Sha256::digest(bytes)))
}

/// Conservative cap so one user message cannot monopolize a large context window.
pub const MAX_USER_INPUT_TEXT_CHARS: usize = 1 << 20;

/// Aggregate UTF-8 attachment custody, independent of the inline instruction cap.
/// Transport, queue and artifact retention limits still apply.
pub const MAX_USER_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;

/// Compatibility for stored selections only. Never accept these as new wire input.
pub fn discard_retired_selections(input: Option<&mut serde_json::Value>) -> bool {
    let Some(items) = input.and_then(serde_json::Value::as_array_mut) else {
        return false;
    };
    let count = items.len();
    items.retain(|item| {
        !(item.get("type").and_then(serde_json::Value::as_str) == Some("skill")
            && item.get("name").is_some_and(serde_json::Value::is_string)
            && item.get("path").is_some_and(serde_json::Value::is_string))
    });
    items.len() != count
}

/// Decode ordinary payloads directly, without a second JSON tree.
/// Only a failed decode of a persisted record can enter compatibility handling.
pub fn decode_stored_input<T: serde::de::DeserializeOwned>(
    payload: &str,
    migrate: impl FnOnce(&mut serde_json::Value) -> bool,
) -> serde_json::Result<T> {
    serde_json::from_str(payload).or_else(|original| {
        let mut value = serde_json::from_str(payload)?;
        if crate::json_members::has_unique_keys(payload, &value) && migrate(&mut value) {
            serde_json::from_value(value)
        } else {
            Err(original)
        }
    })
}

/// User input
#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, TS, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserInput {
    Text {
        text: String,
        /// UI-defined spans within `text` that should be treated as special elements.
        /// These are byte ranges into the UTF-8 `text` buffer and are used to render
        /// or persist rich input markers (e.g., image placeholders) across history
        /// and resume without mutating the literal text.
        #[serde(default)]
        text_elements: Vec<TextElement>,
    },
    /// Pre‑encoded data: URI image.
    Image {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<ImageDetail>,
    },

    /// Local image path provided by the user.  This will be converted to an
    /// `Image` variant (base64 data URL) during request serialization.
    LocalImage {
        path: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<ImageDetail>,
    },

    /// A local file or directory whose bounded contents were captured by the client.
    LocalPath {
        path: std::path::PathBuf,
        content: String,
    },

    /// Explicit structured mention selected by the user.
    ///
    /// `path` identifies the exact mention target, for example
    /// `app://<connector-id>` or `plugin://<plugin-name>@<marketplace-name>`.
    Mention { name: String, path: String },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, TS, JsonSchema)]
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

    /// Transfers the range and stored placeholder without falling back to the text buffer.
    ///
    /// This must only be used inside `From<TextElement>` implementations on equivalent
    /// protocol types where the source text is unavailable. Prefer `placeholder(text)`
    /// everywhere else.
    #[doc(hidden)]
    pub fn _into_parts_for_conversion_only(self) -> (ByteRange, Option<String>) {
        (self.byte_range, self.placeholder)
    }

    pub fn placeholder<'a>(&'a self, text: &'a str) -> Option<&'a str> {
        self.placeholder
            .as_deref()
            .or_else(|| text.get(self.byte_range.start..self.byte_range.end))
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, TS, JsonSchema)]
pub struct ByteRange {
    /// Start byte offset (inclusive) within the UTF-8 text buffer.
    pub start: usize,
    /// End byte offset (exclusive) within the UTF-8 text buffer.
    pub end: usize,
}

impl From<std::ops::Range<usize>> for ByteRange {
    fn from(range: std::ops::Range<usize>) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}
