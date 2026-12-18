use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use serde::Serialize;

const TELEMETRY_PREVIEW_MAX_BYTES: usize = 2 * 1024;
const TELEMETRY_PREVIEW_MAX_LINES: usize = 64;
const TELEMETRY_PREVIEW_TRUNCATION_NOTICE: &str = "[... telemetry preview truncated ...]";

/// Render only the prefix telemetry can retain, without flattening the body.
pub fn telemetry_preview_body(body: &FunctionCallOutputBody) -> Option<String> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(telemetry_preview(text)),
        FunctionCallOutputBody::ContentItems(items) => telemetry_preview_text_parts(
            items.iter().filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            }),
        ),
    }
}

pub fn telemetry_preview_text_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let limit = TELEMETRY_PREVIEW_MAX_BYTES + 4;
    let mut prefix = String::with_capacity(limit);
    let mut remaining = limit;
    for part in parts {
        let inspected = part.floor_char_boundary(part.len().min(remaining.saturating_sub(1)));
        let Some((index, first)) = part[..inspected]
            .char_indices()
            .find(|(_, character)| !character.is_whitespace())
        else {
            if inspected < part.len() || remaining == 0 {
                // The rest might be nonblank. Do not claim it was examined.
                return Some(format_telemetry_preview(&prefix, /*source_incomplete*/ true));
            }
            remaining -= inspected + 1;
            continue;
        };
        remaining -= index + first.len_utf8() + 1;
        if !prefix.is_empty() {
            prefix.push('\n');
        }
        let available = limit - prefix.len();
        let kept = part.floor_char_boundary(part.len().min(available));
        prefix.push_str(&part[..kept]);
        if kept < part.len() || prefix.len() > TELEMETRY_PREVIEW_MAX_BYTES {
            return Some(format_telemetry_preview(&prefix, /*source_incomplete*/ true));
        }
    }
    (!prefix.is_empty()).then(|| telemetry_preview(&prefix))
}

pub(super) fn telemetry_preview_joined_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    // Four extra bytes admit any UTF-8 character straddling the preview limit
    // and let the existing formatter distinguish a truncated prefix exactly.
    let limit = TELEMETRY_PREVIEW_MAX_BYTES + 4;
    let mut prefix = String::with_capacity(limit);
    let mut found = false;
    for part in parts {
        if found {
            prefix.push('\n');
        }
        found = true;
        let available = limit.saturating_sub(prefix.len());
        prefix.push_str(&part[..part.floor_char_boundary(available.min(part.len()))]);
        if prefix.len() > TELEMETRY_PREVIEW_MAX_BYTES {
            break;
        }
    }
    found.then(|| telemetry_preview(&prefix))
}

/// Stop JSON serialization once enough bytes exist to reproduce the preview.
pub fn telemetry_preview_json(value: &impl Serialize) -> Result<String, serde_json::Error> {
    struct PrefixWriter {
        bytes: Vec<u8>,
        overflowed: bool,
    }
    impl std::io::Write for PrefixWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let available = (TELEMETRY_PREVIEW_MAX_BYTES + 4).saturating_sub(self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..bytes.len().min(available)]);
            if bytes.len() > available {
                self.overflowed = true;
                return Err(std::io::Error::other("telemetry prefix complete"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = PrefixWriter {
        bytes: Vec::with_capacity(TELEMETRY_PREVIEW_MAX_BYTES + 4),
        overflowed: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if !writer.overflowed {
        result?;
    }
    // A partial final code point is beyond the retained preview boundary.
    let prefix = String::from_utf8_lossy(&writer.bytes);
    Ok(telemetry_preview(&prefix))
}

pub fn telemetry_preview(content: &str) -> String {
    format_telemetry_preview(content, /*source_incomplete*/ false)
}

fn format_telemetry_preview(content: &str, source_incomplete: bool) -> String {
    let truncated_slice = &content[..content.floor_char_boundary(TELEMETRY_PREVIEW_MAX_BYTES)];
    let truncated_by_bytes = source_incomplete || truncated_slice.len() < content.len();
    if !truncated_by_bytes
        && content
            .lines()
            .take(TELEMETRY_PREVIEW_MAX_LINES + 1)
            .count()
            <= TELEMETRY_PREVIEW_MAX_LINES
    {
        return content.to_string();
    }

    let mut preview = String::new();
    let mut lines_iter = truncated_slice.lines();
    for idx in 0..TELEMETRY_PREVIEW_MAX_LINES {
        match lines_iter.next() {
            Some(line) => {
                if idx > 0 {
                    preview.push('\n');
                }
                preview.push_str(line);
            }
            None => break,
        }
    }
    if preview.len() < truncated_slice.len()
        && truncated_slice
            .as_bytes()
            .get(preview.len())
            .is_some_and(|byte| *byte == b'\n')
    {
        preview.push('\n');
    }

    if !preview.is_empty() && !preview.ends_with('\n') {
        preview.push('\n');
    }
    preview.push_str(TELEMETRY_PREVIEW_TRUNCATION_NOTICE);

    preview
}
