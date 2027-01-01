use codex_code_mode_protocol::DEFAULT_IMAGE_DETAIL;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::ImageDetail;
use codex_protocol::models::CODEX_IMAGE_DETAIL_META_KEY;

use super::bounded_string;
use super::copy_string;
use super::throw_type_error;
use crate::runtime::RuntimeState;

const HELPER_KEYS_ALLOCATION_FAILED: &str = "failed to allocate image helper keys";
const HELPER_KEY_ALLOCATION_FAILED: &str = "failed to allocate image helper key";

const IMAGE_HELPER_EXPECTS_MESSAGE: &str = "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block";
const REMOTE_IMAGE_URL_ERROR: &str = "Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead";
const INVALID_IMAGE_URL_ERROR: &str =
    "Tool call failed: invalid image output. Pass a base64 data URI instead";

enum ImageOutputError {
    Discarded,
    Invalid(String),
}
impl From<String> for ImageOutputError {
    fn from(error: String) -> Self {
        Self::Invalid(error)
    }
}

// Data URIs have no JSON escapes. Include the largest detail spelling and the
// content-array separator, independently of the unrelated 8 MiB text limit.
const IMAGE_ENCODING_OVERHEAD: usize =
    br#"{"type":"input_image","image_url":"","detail":"original"},"#.len();

fn copy_image_url(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::String>,
    extra_bytes: usize,
) -> Result<String, ImageOutputError> {
    let bytes = value.utf8_length(scope).saturating_add(extra_bytes);
    if let Some(state) = scope.get_slot::<RuntimeState>()
        && let Some(event) = state
            .output_admission
            .reject_before_conversion_with_overhead(bytes, IMAGE_ENCODING_OVERHEAD)
    {
        if let Some(event) = event {
            let _ = state.event_tx.send(event);
        }
        return Err(ImageOutputError::Discarded);
    }
    Ok(copy_string(scope, value))
}

/// Most pictures that one printed resource read shows.
const MAX_RESOURCE_IMAGES: usize = 16;

/// The pictures among the rows of a printed `read_mcp_resource` result. A row that is no
/// usable picture stays what its preview says about it.
pub(in crate::runtime) fn resource_images(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Vec<FunctionCallOutputContentItem> {
    let Some(rows) = resource_rows(scope, value) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for index in 0..rows.length() {
        if images.len() == MAX_RESOURCE_IMAGES {
            break;
        }
        let Some(row) = rows.get_index(scope, index).filter(|row| says_image(scope, *row)) else {
            continue;
        };
        match output_image(scope, row, None) {
            Ok(image) => images.push(image),
            Err(ImageOutputError::Discarded) => break,
            Err(ImageOutputError::Invalid(_)) => {}
        }
    }
    images
}

fn says_image(scope: &mut v8::PinScope<'_, '_>, row: v8::Local<'_, v8::Value>) -> bool {
    v8::Local::<v8::Object>::try_from(row).is_ok_and(|row| {
        image_property(scope, row, "mimeType")
            .ok()
            .and_then(|mime| v8::Local::<v8::String>::try_from(mime).ok())
            .and_then(|mime| bounded_string(scope, mime, 128).ok())
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
    })
}

fn resource_rows<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::Array>> {
    if !value.is_object() || value.is_array() || value.is_proxy() {
        return None;
    }
    let object = v8::Local::<v8::Object>::try_from(value).ok()?;
    let preview = image_property(scope, object, "mcp_resource_preview").ok()?;
    let rows = image_property(scope, object, "contents").ok()?;
    preview.is_object().then(|| v8::Local::<v8::Array>::try_from(rows).ok()).flatten()
}

pub(in crate::runtime) fn normalize_output_image(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    detail_override: Option<String>,
) -> Result<FunctionCallOutputContentItem, ()> {
    match output_image(scope, value, detail_override) {
        Ok(item) => Ok(item),
        Err(ImageOutputError::Discarded) => Err(()),
        Err(ImageOutputError::Invalid(error_text)) => {
            throw_type_error(scope, &error_text);
            Err(())
        }
    }
}

fn output_image(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    detail_override: Option<String>,
) -> Result<FunctionCallOutputContentItem, ImageOutputError> {
    let (image_url, detail) = if let Ok(image_url) = v8::Local::<v8::String>::try_from(value) {
        (copy_image_url(scope, image_url, 0)?, None)
    } else if value.is_object() && !value.is_array() {
        let object = v8::Local::<v8::Object>::try_from(value)
            .map_err(|_| IMAGE_HELPER_EXPECTS_MESSAGE.to_string())?;
        if let Some(image) = parse_non_mcp_output_image(scope, object)? {
            image
        } else {
            parse_mcp_output_image(scope, value)?
        }
    } else {
        return Err(IMAGE_HELPER_EXPECTS_MESSAGE.to_string().into());
    };

    if image_url.is_empty() {
        return Err(IMAGE_HELPER_EXPECTS_MESSAGE.to_string().into());
    }
    let Some((scheme, _)) = image_url.split_once(':') else {
        return Err(INVALID_IMAGE_URL_ERROR.to_string().into());
    };
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return Err(REMOTE_IMAGE_URL_ERROR.to_string().into());
    }
    if !scheme.eq_ignore_ascii_case("data") || !valid_image_data_uri(&image_url) {
        return Err(INVALID_IMAGE_URL_ERROR.to_string().into());
    }

    let detail = detail_override.or(detail);
    let detail = match detail {
        Some(detail) => {
            let normalized = detail.to_ascii_lowercase();
            Some(match normalized.as_str() {
                "auto" => ImageDetail::Auto,
                "low" => ImageDetail::Low,
                "high" => ImageDetail::High,
                "original" => ImageDetail::Original,
                _ => {
                    return Err("image detail must be one of: auto, low, high, original"
                        .to_string()
                        .into());
                }
            })
        }
        None => Some(DEFAULT_IMAGE_DETAIL),
    };

    Ok(FunctionCallOutputContentItem::InputImage { image_url, detail })
}

fn parse_non_mcp_output_image(
    scope: &mut v8::PinScope<'_, '_>,
    object: v8::Local<'_, v8::Object>,
) -> Result<Option<(String, Option<String>)>, ImageOutputError> {
    let image_url_key = v8::String::new(scope, "image_url")
        .ok_or_else(|| HELPER_KEYS_ALLOCATION_FAILED.to_string())?;
    let Some(image_url) = object.get(scope, image_url_key.into()) else {
        return Ok(None);
    };
    if image_url.is_undefined() {
        return Ok(None);
    }
    let image_url = v8::Local::<v8::String>::try_from(image_url)
        .map_err(|_| IMAGE_HELPER_EXPECTS_MESSAGE.to_string())?;
    let image_url = copy_image_url(scope, image_url, 0)?;
    let detail_key = v8::String::new(scope, "detail")
        .ok_or_else(|| HELPER_KEYS_ALLOCATION_FAILED.to_string())?;
    let detail = parse_image_detail_value(scope, object.get(scope, detail_key.into()))?;
    Ok(Some((image_url, detail)))
}

fn image_property<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'_, v8::Object>,
    key: &str,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let key = v8::String::new(scope, key)
        .ok_or_else(|| HELPER_KEY_ALLOCATION_FAILED.to_string())?;
    object
        .get(scope, key.into())
        .ok_or_else(|| "failed to read image helper property".to_string())
}

fn parse_mcp_output_image(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<(String, Option<String>), ImageOutputError> {
    let object = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| IMAGE_HELPER_EXPECTS_MESSAGE.to_string())?;
    // A row of a resource read has `blob` and no `type`.
    let blob = image_property(scope, object, "blob")?;
    let data = if blob.is_string() {
        blob
    } else {
        let kind = image_property(scope, object, "type")?;
        let kind = v8::Local::<v8::String>::try_from(kind)
            .map_err(|_| IMAGE_HELPER_EXPECTS_MESSAGE.to_string())?;
        let kind = bounded_string(scope, kind, 32)?;
        if kind != "image" {
            return Err(format!("image only accepts MCP image blocks, got \"{kind}\"").into());
        }
        image_property(scope, object, "data")?
    };
    const EXPECTED_DATA: &str = "image expected MCP image data";
    let data = v8::Local::<v8::String>::try_from(data)
        .map_err(|_| EXPECTED_DATA.to_string())?;
    // Reject before Rust conversion even when the raw MCP payload is huge.
    let data = copy_image_url(scope, data, 160)?;
    if data.is_empty() {
        return Err(EXPECTED_DATA.to_string().into());
    }
    let mime = image_property(scope, object, "mimeType")?;
    let mime = if mime.is_undefined() {
        image_property(scope, object, "mime_type")?
    } else {
        mime
    };
    let mime = if let Ok(mime) = v8::Local::<v8::String>::try_from(mime) {
        bounded_string(scope, mime, 128)?
    } else {
        String::new()
    };
    let mime = if mime.is_empty() {
        "application/octet-stream"
    } else {
        &mime
    };
    let image_url = if data
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        data
    } else {
        format!("data:{mime};base64,{data}")
    };
    let meta = image_property(scope, object, "_meta")?;
    let detail = if let Ok(meta) = v8::Local::<v8::Object>::try_from(meta) {
        let key = v8::String::new(scope, CODEX_IMAGE_DETAIL_META_KEY)
            .ok_or_else(|| HELPER_KEY_ALLOCATION_FAILED.to_string())?;
        let detail = meta.get(scope, key.into());
        match detail.and_then(|d| v8::Local::<v8::String>::try_from(d).ok()) {
            Some(detail) => bounded_string(scope, detail, 8)
                .ok()
                .filter(|d| matches!(d.as_str(), "auto" | "low" | "high" | "original")),
            None => None,
        }
    } else {
        None
    };
    Ok((image_url, detail))
}

pub(in crate::runtime) fn parse_image_detail_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: Option<v8::Local<'s, v8::Value>>,
) -> Result<Option<String>, String> {
    match value {
        Some(value) if value.is_null() || value.is_undefined() => Ok(None),
        Some(value) => match v8::Local::<v8::String>::try_from(value) {
            Ok(value) => bounded_string(scope, value, 8).map(Some),
            Err(_) => Err("image detail must be a string when provided".to_string()),
        },
        None => Ok(None),
    }
}

fn valid_image_data_uri(uri: &str) -> bool {
    let Some((header, payload)) = uri.split_once(',') else {
        return false;
    };
    let Some((mime, encoding)) = header.get(5..).and_then(|header| header.split_once(';')) else {
        return false;
    };
    // view_image and MCP blocks without a MIME type return opaque source bytes.
    // The history insertion path decodes and validates those bytes as an image.
    if ![
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "application/octet-stream",
    ]
    .iter()
    .any(|supported| mime.eq_ignore_ascii_case(supported))
        || !encoding.eq_ignore_ascii_case("base64")
        || payload.is_empty()
        || payload.len() % 4 != 0
    {
        return false;
    }
    // Validate canonical base64 in place; decoding would allocate another image.
    let unpadded = payload.trim_end_matches('=');
    let padding = payload.len() - unpadded.len();
    if padding > 2
        || !unpadded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    {
        return false;
    }
    let last = match unpadded.as_bytes().last().copied() {
        Some(b'A'..=b'Z') => unpadded.as_bytes()[unpadded.len() - 1] - b'A',
        Some(b'a'..=b'z') => unpadded.as_bytes()[unpadded.len() - 1] - b'a' + 26,
        Some(b'0'..=b'9') => unpadded.as_bytes()[unpadded.len() - 1] - b'0' + 52,
        Some(b'+') => 62,
        Some(b'/') => 63,
        _ => return false,
    };
    match padding {
        1 => last & 3 == 0,
        2 => last & 15 == 0,
        _ => true,
    }
}
