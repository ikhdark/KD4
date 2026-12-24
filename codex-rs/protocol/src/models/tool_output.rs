//! Function output wire format and MCP content conversion.

use std::borrow::Cow;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde::ser::Serializer;
use ts_rs::TS;

use crate::mcp::CallToolResult;

use super::DEFAULT_IMAGE_DETAIL;
use super::ImageDetail;

/// Responses API compatible content items that can be returned by a tool call.
/// `input_text` and `input_image` are also accepted as `ContentItem` variants.
/// `encrypted_content` is specific to function-call output, so this is not a
/// subset of `ContentItem`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FunctionCallOutputContentItem {
    // Do not rename, these are serialized and used directly in the responses API.
    InputText {
        text: String,
    },
    // Do not rename, these are serialized and used directly in the responses API.
    InputImage {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<ImageDetail>,
    },
    EncryptedContent {
        encrypted_content: String,
    },
}

impl FunctionCallOutputContentItem {
    pub fn input_text(&self) -> Option<&str> {
        match self {
            Self::InputText { text } => Some(text),
            Self::InputImage { .. } | Self::EncryptedContent { .. } => None,
        }
    }

    /// Join verbatim parts in model order. An empty text part is not an absent part.
    pub fn joined_text<'a>(
        items: impl IntoIterator<Item = &'a Self>,
    ) -> Option<Cow<'a, str>> {
        let mut parts = items.into_iter().filter_map(Self::input_text);
        let first = parts.next()?;
        let Some(second) = parts.next() else {
            return Some(Cow::Borrowed(first));
        };
        let mut joined = String::with_capacity(first.len() + second.len() + 1);
        joined.push_str(first);
        joined.push('\n');
        joined.push_str(second);
        for text in parts {
            joined.push('\n');
            joined.push_str(text);
        }
        Some(Cow::Owned(joined))
    }
}

/// Converts structured function-call output content into plain text for
/// human-readable surfaces.
///
/// This conversion is intentionally lossy:
/// - only `input_text` items are included
/// - image items are ignored
///
/// We use this helper where callers still need a string representation (for
/// example telemetry previews or legacy string-only output paths) while keeping
/// the original multimodal `content_items` as the authoritative payload sent to
/// the model.
pub fn function_call_output_content_items_to_text(
    content_items: &[FunctionCallOutputContentItem],
) -> Option<String> {
    let text_segments = content_items
        .iter()
        .filter_map(FunctionCallOutputContentItem::input_text)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();

    if text_segments.is_empty() {
        None
    } else {
        Some(text_segments.join("\n"))
    }
}

impl From<crate::dynamic_tools::DynamicToolCallOutputContentItem>
    for FunctionCallOutputContentItem
{
    fn from(item: crate::dynamic_tools::DynamicToolCallOutputContentItem) -> Self {
        match item {
            crate::dynamic_tools::DynamicToolCallOutputContentItem::InputText { text } => {
                Self::InputText { text }
            }
            crate::dynamic_tools::DynamicToolCallOutputContentItem::InputImage { image_url } => {
                Self::InputImage {
                    image_url,
                    detail: Some(DEFAULT_IMAGE_DETAIL),
                }
            }
        }
    }
}

/// The payload we send back to OpenAI when reporting a tool call result.
///
/// `body` serializes directly as the wire value for `function_call_output.output`.
/// `success` remains internal metadata for downstream handling.
#[derive(Debug, Default, Clone, PartialEq, JsonSchema, TS)]
pub struct FunctionCallOutputPayload {
    pub body: FunctionCallOutputBody,
    pub success: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
pub enum FunctionCallOutputBody {
    Text(String),
    ContentItems(Vec<FunctionCallOutputContentItem>),
}

impl FunctionCallOutputBody {
    /// Return a borrowed view only when there is exactly one text part.
    pub fn single_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::ContentItems(items) => {
                let mut parts = items.iter().filter_map(FunctionCallOutputContentItem::input_text);
                let first = parts.next()?;
                parts.next().is_none().then_some(first)
            }
        }
    }

    pub fn joined_text(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Text(text) => Some(Cow::Borrowed(text)),
            Self::ContentItems(items) => FunctionCallOutputContentItem::joined_text(items),
        }
    }

    /// Best-effort conversion of a function-call output body to plain text for
    /// human-readable surfaces.
    ///
    /// This conversion is intentionally lossy when the body contains content
    /// items: image entries are dropped and text entries are joined with
    /// newlines.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Self::Text(content) => Some(content.clone()),
            Self::ContentItems(items) => function_call_output_content_items_to_text(items),
        }
    }
}

impl Default for FunctionCallOutputBody {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl FunctionCallOutputPayload {
    pub fn from_text(content: String) -> Self {
        Self {
            body: FunctionCallOutputBody::Text(content),
            success: None,
        }
    }

    pub fn from_content_items(content_items: Vec<FunctionCallOutputContentItem>) -> Self {
        Self {
            body: FunctionCallOutputBody::ContentItems(content_items),
            success: None,
        }
    }

    pub fn text_content(&self) -> Option<&str> {
        match &self.body {
            FunctionCallOutputBody::Text(content) => Some(content),
            FunctionCallOutputBody::ContentItems(_) => None,
        }
    }


    pub fn content_items(&self) -> Option<&[FunctionCallOutputContentItem]> {
        match &self.body {
            FunctionCallOutputBody::Text(_) => None,
            FunctionCallOutputBody::ContentItems(items) => Some(items),
        }
    }

    pub fn content_items_mut(&mut self) -> Option<&mut Vec<FunctionCallOutputContentItem>> {
        match &mut self.body {
            FunctionCallOutputBody::Text(_) => None,
            FunctionCallOutputBody::ContentItems(items) => Some(items),
        }
    }
}

// `function_call_output.output` is encoded as either:
//   - an array of structured content items
//   - a plain string
impl Serialize for FunctionCallOutputPayload {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.body.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FunctionCallOutputPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let body = FunctionCallOutputBody::deserialize(deserializer)?;
        Ok(FunctionCallOutputPayload {
            body,
            success: None,
        })
    }
}

impl CallToolResult {
    pub const ERROR_NOTICE: &str = "MCP tool reported an error.";

    pub fn from_result(result: Result<Self, String>) -> Self {
        match result {
            Ok(result) => result,
            Err(error) => Self::from_error_text(error),
        }
    }

    pub fn from_error_text(text: String) -> Self {
        Self {
            content: vec![serde_json::json!({
                "type": "text",
                "text": text,
            })],
            structured_content: None,
            is_error: Some(true),
            meta: None,
        }
    }

    pub fn success(&self) -> bool {
        self.is_error != Some(true)
    }

    /// Whether provider projection leaves original binary content in the raw result.
    pub fn has_omitted_binary_content(&self) -> bool {
        self.content.iter().any(|item| omitted_mcp_binary(item).is_some())
    }

    pub fn as_function_call_output_payload(&self) -> FunctionCallOutputPayload {
        mcp_items_to_function_call_output_payload(
            convert_mcp_content_to_items(&self.content),
            self.structured_content.as_ref(),
            self.success(),
        )
    }

    pub fn into_function_call_output_payload(self) -> FunctionCallOutputPayload {
        let success = self.success();
        let items = self
            .content
            .into_iter()
            .map(|mut content| {
                let parsed = take_mcp_content(&mut content);
                convert_mcp_content_item(parsed, &content)
            })
            .collect();
        mcp_items_to_function_call_output_payload(items, self.structured_content.as_ref(), success)
    }
}

fn mcp_items_to_function_call_output_payload(
    mut items: Vec<FunctionCallOutputContentItem>,
    structured_content: Option<&serde_json::Value>,
    success: bool,
) -> FunctionCallOutputPayload {
    if let Some(structured) = structured_content {
        // A text mirror may be part of an ordered sequence (e.g. with
        // captions or images). Keep every original item in place and append
        // structured content only when it isn't already represented.
        let has_mirror = items.iter().any(|item| {
            matches!(item, FunctionCallOutputContentItem::InputText { text }
                if crate::mcp::is_structured_content_mirror(text, structured))
        });
        if !has_mirror {
            items.push(FunctionCallOutputContentItem::InputText {
                text: structured.to_string(),
            });
        }
    }
    if !success {
        items.insert(
            0,
            FunctionCallOutputContentItem::InputText {
                text: CallToolResult::ERROR_NOTICE.to_string(),
            },
        );
    }
    let text_bytes = items
        .iter()
        .try_fold(items.len().saturating_sub(1), |bytes, item| match item {
            FunctionCallOutputContentItem::InputText { text } => {
                Some(bytes.saturating_add(text.len()))
            }
            _ => None,
        });
    let body = if let Some(text_bytes) = text_bytes {
        let mut texts = items.into_iter().filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text),
            _ => None,
        });
        let mut text = texts.next().unwrap_or_default();
        text.reserve(text_bytes.saturating_sub(text.len()));
        for next in texts {
            text.push('\n');
            text.push_str(&next);
        }
        FunctionCallOutputBody::Text(text)
    } else {
        FunctionCallOutputBody::ContentItems(items)
    };

    FunctionCallOutputPayload {
        body,
        success: Some(success),
    }
}

enum McpContent<'a> {
    Text {
        text: Cow<'a, str>,
        meta: Option<Cow<'a, serde_json::Value>>,
    },
    Image {
        data: Cow<'a, str>,
        mime_type: Option<Cow<'a, str>>,
        meta: Option<Cow<'a, serde_json::Value>>,
    },
}

// Keep this check shared between the diagnostic projection and raw-result
// retention. Do not treat arbitrary JSON (e.g. resource links) as binary.
fn omitted_mcp_binary(content: &serde_json::Value) -> Option<&'static str> {
    let object = content.as_object()?;
    match object.get("type")?.as_str()? {
        "audio" => Some("MCP audio omitted: the model interface does not accept audio tool output."),
        "resource" if object.get("resource").is_some_and(|resource| {
            resource.get("blob").is_some_and(|blob| !blob.is_null())
        }) => Some("MCP binary resource omitted: the model interface does not accept resource bytes."),
        "image" if !has_mcp_image_fields(object) => {
            Some("Malformed MCP image omitted: expected string image data and a string mimeType when present.")
        }
        _ => None,
    }
}

fn has_mcp_image_fields(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    object.get("data").is_some_and(serde_json::Value::is_string)
        && object
            .get("mimeType")
            .is_none_or(|value| value.is_null() || value.is_string())
}

fn borrow_mcp_content(object: &serde_json::Map<String, serde_json::Value>) -> Option<McpContent<'_>> {
    let meta = object.get("_meta").map(Cow::Borrowed);
    match object.get("type")?.as_str()? {
        "text" => Some(McpContent::Text {
            text: Cow::Borrowed(object.get("text")?.as_str()?),
            meta,
        }),
        "image" if has_mcp_image_fields(object) => Some(McpContent::Image {
            data: Cow::Borrowed(object.get("data")?.as_str()?),
            mime_type: object
                .get("mimeType")
                .and_then(serde_json::Value::as_str)
                .map(Cow::Borrowed),
            meta,
        }),
        _ => None,
    }
}

/// Validate before moving fields so malformed items remain intact for the
/// same public-JSON fallback used by the borrowed conversion.
fn take_mcp_content(content: &mut serde_json::Value) -> Option<McpContent<'static>> {
    fn take_string(value: serde_json::Value) -> Option<Cow<'static, str>> {
        match value {
            serde_json::Value::String(value) => Some(Cow::Owned(value)),
            _ => None,
        }
    }

    let object = content.as_object_mut()?;
    match borrow_mcp_content(object)? {
        McpContent::Text { .. } => Some(McpContent::Text {
            text: take_string(object.remove("text")?)?,
            meta: object.remove("_meta").map(Cow::Owned),
        }),
        McpContent::Image { .. } => Some(McpContent::Image {
            data: take_string(object.remove("data")?)?,
            mime_type: object.remove("mimeType").and_then(take_string),
            meta: object.remove("_meta").map(Cow::Owned),
        }),
    }
}

fn convert_mcp_content_to_items(
    contents: &[serde_json::Value],
) -> Vec<FunctionCallOutputContentItem> {
    contents
        .iter()
        .map(|content| {
            convert_mcp_content_item(content.as_object().and_then(borrow_mcp_content), content)
        })
        .collect()
}

fn convert_mcp_content_item(
    parsed: Option<McpContent<'_>>,
    content: &serde_json::Value,
) -> FunctionCallOutputContentItem {
    const CODEX_ENCRYPTED_CONTENT_META_KEY: &str = "codex/encryptedContent";
    const CODEX_IMAGE_DETAIL_META_KEY: &str = "codex/imageDetail";

    match parsed {
        Some(McpContent::Text { text, meta }) => {
            let text = text.into_owned();
            if meta
                .as_deref()
                .and_then(|meta| meta.get(CODEX_ENCRYPTED_CONTENT_META_KEY))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                FunctionCallOutputContentItem::EncryptedContent {
                    encrypted_content: text,
                }
            } else {
                FunctionCallOutputContentItem::InputText { text }
            }
        }
        Some(McpContent::Image { data, mime_type, meta }) => {
            let image_url = if data.starts_with("data:") {
                data.into_owned()
            } else {
                let mime_type = mime_type.as_deref().unwrap_or("application/octet-stream");
                format!("data:{mime_type};base64,{data}")
            };
            FunctionCallOutputContentItem::InputImage {
                image_url,
                detail: meta
                    .as_deref()
                    .and_then(serde_json::Value::as_object)
                    .and_then(|meta| meta.get(CODEX_IMAGE_DETAIL_META_KEY))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|detail| match detail {
                        "auto" => Some(ImageDetail::Auto),
                        "low" => Some(ImageDetail::Low),
                        "high" => Some(ImageDetail::High),
                        "original" => Some(ImageDetail::Original),
                        _ => None,
                    })
                    .or(Some(DEFAULT_IMAGE_DETAIL)),
            }
        }
        None => {
            if let Some(notice) = omitted_mcp_binary(content) {
                let resource_text = content
                    .get("resource")
                    .and_then(|resource| resource.get("text"))
                    .and_then(serde_json::Value::as_str);
                let text = match resource_text {
                    Some(text) => format!("{text}\n{notice}"),
                    None => notice.to_string(),
                };
                return FunctionCallOutputContentItem::InputText { text };
            }
            let text = match content.as_object() {
                Some(object) if object.contains_key("_meta") => {
                    serde_json::to_string(&McpPublicContent(object))
                        .unwrap_or_else(|error| panic!("JSON value can be serialized: {error:?}"))
                }
                _ => content.to_string(),
            };
            FunctionCallOutputContentItem::InputText { text }
        }
    }
}

struct McpPublicContent<'a>(&'a serde_json::Map<String, serde_json::Value>);

impl Serialize for McpPublicContent<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        // Preserve the previous JSON text order: this workspace enables
        // serde_json's preserve_order, where removing a key swaps in the tail.
        let mut entries = self.0.iter();
        let mut tail = entries.next_back().filter(|(key, _)| *key != "_meta");
        for (key, value) in entries {
            if key == "_meta" {
                if let Some((tail_key, tail_value)) = tail.take() {
                    map.serialize_entry(tail_key, tail_value)?;
                }
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if let Some((key, value)) = tail {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

// Implement Display so callers can treat the payload like a plain string for logging or
// substring checks. For `ContentItems`, Display emits a JSON representation.

impl std::fmt::Display for FunctionCallOutputPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.body {
            FunctionCallOutputBody::Text(content) => f.write_str(content),
            FunctionCallOutputBody::ContentItems(items) => {
                let content = serde_json::to_string(items).unwrap_or_default();
                f.write_str(content.as_str())
            }
        }
    }
}
