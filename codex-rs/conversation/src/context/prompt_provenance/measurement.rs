//! Checkpointed JSON measurement, including content slices and image budgets.

use codex_utils_output_truncation::approx_token_count;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;
use crate::context_manager::IMAGE_CHECKPOINT_CANNOT_FAIL;

/// byte_div_4_image_budget_v1: retain JSON envelopes and text, replace image
/// URLs with empty strings and add the history owner's detail-aware image
/// estimate. Transport byte counts and hashes always use the original bytes.
pub fn content_aware_serialized_tokens(serialized: &[u8]) -> u64 {
    let ordinary = || u64::try_from(approx_token_count(
        std::str::from_utf8(serialized).unwrap_or_default())).unwrap_or(u64::MAX);
    if !serialized.windows(b"\"input_image\"".len()).any(|part| part == b"\"input_image\"") {
        return ordinary();
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(serialized) else {
        return ordinary();
    };
    let images = strip_prompt_image_urls(&mut value);
    if images == 0 { return ordinary(); }
    (approx_token_count(&value.to_string()) as u64).saturating_add(images)
}

/// Replace image URLs only in recognized prompt envelopes and return the
/// detail-aware image token contribution. Used by both whole-prompt and
/// independently decoded, composable prompt fragments.
pub fn strip_prompt_image_urls(value: &mut serde_json::Value) -> u64 {
    strip_prompt_image_urls_with_checkpoint(value, &|| Ok(())).unwrap_or_else(|error| panic!("{IMAGE_CHECKPOINT_CANNOT_FAIL}: {error:?}"))
}

fn strip_prompt_image_urls_with_checkpoint(
    value: &mut serde_json::Value,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<u64> {
    checkpoint()?;
    match value {
        serde_json::Value::Array(items) => {
            let mut image_tokens = 0u64;
            for item in items {
                image_tokens = image_tokens.saturating_add(strip_prompt_image_urls_with_checkpoint(item, checkpoint)?);
            }
            Ok(image_tokens)
        }
        serde_json::Value::Object(object) => {
            if object.get("type").and_then(serde_json::Value::as_str) == Some("input_image") {
                let detail = object.get("detail").cloned()
                    .and_then(|detail| serde_json::from_value(detail).ok());
                if let Some(url) = object.get_mut("image_url")
                    && let Some(text) = url.as_str()
                {
                    let bytes = crate::context_manager::ContextManager::estimate_image_bytes_with_checkpoint(text, detail, checkpoint)?;
                    *url = serde_json::Value::String(String::new());
                    return Ok((bytes.max(0) as u64).div_ceil(4));
                }
                return Ok(0);
            }
            // Only actual request/content envelopes, never schema examples
            // or a tool's argument JSON, can confer modality semantics.
            let field = match object.get("type").and_then(serde_json::Value::as_str) {
                Some("message") => "content",
                Some("function_call_output" | "custom_tool_call_output") => "output",
                None => "input",
                _ => return Ok(0),
            };
            object.get_mut(field).map_or(Ok(0), |nested| strip_prompt_image_urls_with_checkpoint(nested, checkpoint))
        }
        _ => Ok(0),
    }
}

pub(super) fn content_aware_serialized_tokens_with_checkpoint(
    serialized: &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<u64> {
    const IMAGE_MARKER: &[u8] = b"\"input_image\"";
    let mut offset = 0;
    let mut has_image_marker = false;
    while offset < serialized.len() {
        checkpoint()?;
        let end = (offset + CHECKPOINT_BYTES + IMAGE_MARKER.len() - 1).min(serialized.len());
        if memchr::memmem::find(&serialized[offset..end], IMAGE_MARKER).is_some() {
            has_image_marker = true;
            break;
        }
        offset += CHECKPOINT_BYTES;
    }
    if has_image_marker {
        let parsed = if serialized.len() <= CHECKPOINT_BYTES {
            serde_json::from_slice::<serde_json::Value>(serialized)
        } else {
            let failure = std::cell::Cell::new(None);
            let parsed = serde_json::from_reader(CheckpointReader::new(serialized, checkpoint, &failure));
            if let Some(error) = failure.into_inner() {
                return Err(error);
            }
            parsed
        };
        match parsed {
            Ok(mut value) => {
                let images = strip_prompt_image_urls_with_checkpoint(&mut value, checkpoint)?;
                if images != 0 {
                    let mut writer = CheckpointWriter::new(ByteCounter::default(), checkpoint);
                    serde_json::to_writer(&mut writer, &value)?;
                    checkpoint()?;
                    return Ok(writer.inner.0.div_ceil(4).saturating_add(images));
                }
            }
            Err(error) if error.is_io() => return Err(error),
            Err(_) => {}
        }
    }
    // Validate UTF-8 in chunks to preserve the public estimator's fallback
    // for invalid bytes without an uninterruptible full-item scan.
    let mut tail = serialized;
    while !tail.is_empty() {
        checkpoint()?;
        let len = tail.len().min(CHECKPOINT_BYTES);
        match std::str::from_utf8(&tail[..len]) {
            Ok(_) => tail = &tail[len..],
            Err(error) if error.error_len().is_none() && len < tail.len() =>
                tail = &tail[error.valid_up_to()..],
            Err(_) => return Ok(0),
        }
    }
    Ok(u64::try_from(serialized.len().div_ceil(4)).unwrap_or(u64::MAX))
}

#[derive(Default)]
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const CHECKPOINT_BYTES: usize = 64 * 1024;

pub(super) struct CheckpointWriter<'a, W, F> {
    pub(super) inner: W,
    checkpoint: &'a F,
    remaining: usize,
}

impl<'a, W, F> CheckpointWriter<'a, W, F> {
    pub(super) fn new(inner: W, checkpoint: &'a F) -> Self {
        Self { inner, checkpoint, remaining: CHECKPOINT_BYTES }
    }
}

impl<W: std::io::Write, F: Fn() -> serde_json::Result<()>> std::io::Write
    for CheckpointWriter<'_, W, F>
{
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn write_all(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let (chunk, rest) = bytes.split_at(bytes.len().min(self.remaining));
            self.inner.write_all(chunk)?;
            self.remaining -= chunk.len();
            if self.remaining == 0 {
                (self.checkpoint)().map_err(checkpoint_write_error)?;
                self.remaining = CHECKPOINT_BYTES;
            }
            bytes = rest;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (self.checkpoint)().map_err(checkpoint_write_error)?;
        self.inner.flush()
    }
}

fn checkpoint_write_error(error: serde_json::Error) -> std::io::Error {
    // Preserve caller interruption so an encoded-input cancellation cannot
    // be misclassified as a reason to retry with logical input.
    let kind = if error.io_error_kind() == Some(std::io::ErrorKind::Interrupted) {
        std::io::ErrorKind::Interrupted
    } else {
        std::io::ErrorKind::Other
    };
    std::io::Error::new(kind, error)
}

struct CheckpointReader<'a, F> {
    bytes: &'a [u8],
    checkpoint: &'a F,
    failure: &'a std::cell::Cell<Option<serde_json::Error>>,
    remaining: usize,
}

impl<'a, F> CheckpointReader<'a, F> {
    fn new(
        bytes: &'a [u8],
        checkpoint: &'a F,
        failure: &'a std::cell::Cell<Option<serde_json::Error>>,
    ) -> Self {
        Self { bytes, checkpoint, failure, remaining: 0 }
    }
}

impl<F: Fn() -> serde_json::Result<()>> std::io::Read for CheckpointReader<'_, F> {
    fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // Read::bytes retries Interrupted. Retain the original error to
            // return it after the parser stops reading.
            if let Err(error) = (self.checkpoint)() {
                self.failure.set(Some(error));
                return Err(std::io::Error::other("prompt measurement checkpoint rejected"));
            }
            self.remaining = CHECKPOINT_BYTES;
        }
        let count = target.len().min(self.remaining).min(self.bytes.len());
        let (chunk, rest) = self.bytes.split_at(count);
        target[..count].copy_from_slice(chunk);
        self.bytes = rest;
        self.remaining -= count;
        Ok(count)
    }
}

pub(super) fn checkpointed_hash_update(
    hasher: &mut Sha256,
    bytes: &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    for chunk in bytes.chunks(CHECKPOINT_BYTES) {
        checkpoint()?;
        hasher.update(chunk);
    }
    Ok(())
}

pub(super) fn invalid_measured_message(message: &'static str) -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, message))
}

pub(super) fn message_content_slices<'a>(
    bytes: &'a [u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Vec<&'a [u8]>> {
    #[derive(Deserialize)]
    struct RawMessage<'a> {
        #[serde(borrow)]
        content: Vec<&'a RawValue>,
    }

    if bytes.len() <= CHECKPOINT_BYTES {
        let message: RawMessage<'_> = serde_json::from_slice(bytes)?;
        return Ok(message.content.into_iter().map(|part| part.get().as_bytes()).collect());
    }

    // RawValue borrows directly from a slice but cannot checkpoint its scan.
    // Use serde's streaming skip parser to get exact offsets for large items.
    let mut tail = bytes;
    let mut parts = None;
    expect_json_byte(&mut tail, b'{', checkpoint)?;
    loop {
        let key = take_json_value(&mut tail, checkpoint)?;
        expect_json_byte(&mut tail, b':', checkpoint)?;
        if key.first() != Some(&b'"') {
            return Err(invalid_measured_message("invalid serialized message key"));
        }
        if key == br#""content""# || (key.len() <= 2 + 6 * "content".len() && key.contains(&b'\\')
            && serde_json::from_slice::<String>(key).is_ok_and(|key| key == "content"))
        {
            if parts.is_some() {
                return Err(invalid_measured_message("duplicate serialized message content"));
            }
            expect_json_byte(&mut tail, b'[', checkpoint)?;
            let mut content = Vec::new();
            skip_json_whitespace(&mut tail, checkpoint)?;
            if tail.first() != Some(&b']') {
                loop {
                    content.push(take_json_value(&mut tail, checkpoint)?);
                    skip_json_whitespace(&mut tail, checkpoint)?;
                    if tail.first() == Some(&b']') {
                        break;
                    }
                    expect_json_byte(&mut tail, b',', checkpoint)?;
                }
            }
            expect_json_byte(&mut tail, b']', checkpoint)?;
            parts = Some(content);
        } else {
            take_json_value(&mut tail, checkpoint)?;
        }
        skip_json_whitespace(&mut tail, checkpoint)?;
        if tail.first() == Some(&b'}') {
            break;
        }
        expect_json_byte(&mut tail, b',', checkpoint)?;
    }
    expect_json_byte(&mut tail, b'}', checkpoint)?;
    skip_json_whitespace(&mut tail, checkpoint)?;
    if !tail.is_empty() {
        return Err(invalid_measured_message("trailing bytes after measured message"));
    }
    parts.ok_or_else(|| invalid_measured_message("serialized message has no content"))
}

fn skip_json_whitespace(
    tail: &mut &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    while !tail.is_empty() {
        checkpoint()?;
        let chunk = &tail[..tail.len().min(CHECKPOINT_BYTES)];
        if let Some(offset) = chunk.iter().position(|byte| !matches!(byte, b' ' | b'\n' | b'\r' | b'\t')) {
            *tail = &tail[offset..];
            break;
        }
        *tail = &tail[chunk.len()..];
    }
    Ok(())
}

fn expect_json_byte(
    tail: &mut &[u8],
    byte: u8,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    skip_json_whitespace(tail, checkpoint)?;
    *tail = tail.strip_prefix(&[byte]).ok_or_else(|| invalid_measured_message("invalid serialized message"))?;
    Ok(())
}

fn take_json_value<'a>(
    tail: &mut &'a [u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<&'a [u8]> {
    skip_json_whitespace(tail, checkpoint)?;
    let failure = std::cell::Cell::new(None);
    let mut stream = serde_json::Deserializer::from_reader(CheckpointReader::new(tail, checkpoint, &failure))
        .into_iter::<serde::de::IgnoredAny>();
    let parsed = stream.next();
    if let Some(error) = failure.take() {
        return Err(error);
    }
    parsed.ok_or_else(|| invalid_measured_message("missing serialized message value"))??;
    let (value, rest) = tail.split_at(stream.byte_offset());
    *tail = rest;
    Ok(value)
}

pub(super) fn sequence_envelope_bytes(item_count: usize) -> u64 {
    let separators = item_count.saturating_sub(1);
    u64::try_from(2_usize.saturating_add(separators)).unwrap_or(u64::MAX)
}
