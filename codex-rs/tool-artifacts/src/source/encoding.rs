//! Decode text without confusing the file identity with the selector snapshot.
use codex_tools::FunctionCallError;
use sha2::Digest;

const SMALL_BINARY_SNAPSHOT_BYTES: usize = 64 * 1024;

pub struct DecodedSource {
    pub encoding: &'static str,
    pub sha256: String,
    pub bytes: usize,
}

pub async fn decode(
    bytes: Vec<u8>,
    max_bytes: usize,
) -> Result<DecodedFile, FunctionCallError> {
    let mut decoded = decode_for_selection(bytes, max_bytes).await?;
    if let DecodedFile::Unsupported(_, snapshot) = &mut decoded
        && snapshot.as_ref().is_some_and(|bytes| bytes.len() > SMALL_BINARY_SNAPSHOT_BYTES)
    {
        *snapshot = None;
    }
    Ok(decoded)
}

/// Allow the selected-read handler to inspect the original UTF-8 buffer
/// after a display refusal, without copying or scanning accepted text again.
/// Unlike decode(), the returned bytes are not for artifact retention.
pub async fn decode_for_selection(
    bytes: Vec<u8>,
    max_bytes: usize,
) -> Result<DecodedFile, FunctionCallError> {
    let source_encoding = bom_encoding(&bytes);
    if !matches!(source_encoding, Some("utf-16le" | "utf-16be")) {
        return Ok(decode_source(bytes, source_encoding, max_bytes));
    }
    // Decode, hash and classify UTF-16 on its existing blocking worker.
    // Valid UTF-8 keeps its fast path without a new scheduling hop.
    tokio::task::spawn_blocking(move || decode_source(bytes, source_encoding, max_bytes))
        .await
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("UTF-16 decoding worker failed: {err}"))
        })
}

fn decode_source(
    bytes: Vec<u8>,
    source_encoding: Option<&'static str>,
    max_bytes: usize,
) -> DecodedFile {
    // Recognized encodings precede byte heuristics: UTF-16 zero bytes are
    // code units, not binary evidence.
    if matches!(source_encoding, Some("utf-32le" | "utf-32be")) {
        return DecodedFile::Unsupported(Classification::unsupported(
            decoding_error("read_file does not decode UTF-32", &bytes).to_string(),
            source_encoding,
        ), None);
    }
    let little_endian = match source_encoding {
        Some("utf-16le") => true,
        Some("utf-16be") => false,
        _ => {
            return match String::from_utf8(bytes) {
                Ok(text) => decoded_text(text, None, None),
                Err(error) => {
                    let mut classification =
                        control_classification(error.as_bytes()).unwrap_or_else(unknown_page_encoding);
                    classification.reason.push_str("; ");
                    classification.reason.push_str(
                        &decoding_error(
                            "invalid UTF-8 is not proof of binary content",
                            error.as_bytes(),
                        )
                        .to_string(),
                    );
                    let snapshot = (classification.kind == ClassificationKind::LikelyBinary
                        && error.as_bytes().len() <= SMALL_BINARY_SNAPSHOT_BYTES)
                        .then(|| error.into_bytes());
                    DecodedFile::Unsupported(classification, snapshot)
                }
            };
        }
    };
    match decode_utf16(&bytes, little_endian, max_bytes) {
        Ok((text, source)) => decoded_text(text, Some(source), Some(bytes)),
        Err(error) => DecodedFile::Unsupported(Classification::unsupported(
            error.to_string(),
            source_encoding,
        ), None),
    }
}
fn decode_utf16(
    bytes: &[u8],
    little_endian: bool,
    max_bytes: usize,
) -> Result<(String, DecodedSource), FunctionCallError> {
    let error = |message: &str| FunctionCallError::RespondToModel(message.into());
    let payload = &bytes[2..];
    let (units, remainder) = payload.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(decoding_error(
            "read_file found an incomplete UTF-16 code unit",
            bytes,
        ));
    }
    let units = units.iter().map(|&pair| {
        if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    });
    let mut text = String::with_capacity(payload.len().min(max_bytes));
    for character in char::decode_utf16(units) {
        let character = character
            .map_err(|_| decoding_error("read_file found an unpaired UTF-16 surrogate", bytes))?;
        if text.len().saturating_add(character.len_utf8()) > max_bytes {
            return Err(error(
                "decoded UTF-16 text exceeds the 8 MiB snapshot limit",
            ));
        }
        text.push(character);
    }
    Ok((
        text,
        DecodedSource {
            encoding: if little_endian {
                "utf-16le"
            } else {
                "utf-16be"
            },
            sha256: hex::encode(sha2::Sha256::digest(bytes)),
            bytes: bytes.len(),
        },
    ))
}

fn decoding_error(message: &str, bytes: &[u8]) -> FunctionCallError {
    let mut scanner = codex_file_system::TextDiagnosticsScanner::default();
    scanner.push(bytes);
    FunctionCallError::RespondToModel(format!(
        "{message}; text_diagnostics: {}",
        serde_json::json!(scanner.finish())
    ))
}

pub use codex_protocol::artifact::ClassificationKind;

crate::status::artifact_status!(SelectorCoordinateSpace {
    DecodedUtf8 => "decoded_utf8",
    SourceBytes => "source_bytes",
});

crate::status::artifact_status!(ClassificationConfidence {
    Low => "low",
    Medium => "medium",
    High => "high",
});

#[derive(serde::Serialize)]
pub struct Classification {
    kind: ClassificationKind,
    confidence: ClassificationConfidence,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
}

impl Classification {
    pub fn is_likely_binary_utf8(&self) -> bool {
        self.kind == ClassificationKind::LikelyBinary && self.encoding == Some("utf-8")
    }

    pub fn unsupported(reason: String, encoding: Option<&'static str>) -> Self {
        Self {
            kind: ClassificationKind::UnsupportedText,
            confidence: if encoding.is_some() {
                ClassificationConfidence::High
            } else {
                ClassificationConfidence::Low
            },
            reason,
            encoding,
        }
    }
}

pub enum DecodedFile {
    Text(String, Option<DecodedSource>),
    Unsupported(Classification, Option<Vec<u8>>),
}

fn bom_encoding(bytes: &[u8]) -> Option<&'static str> {
    [
        (&[0xff, 0xfe, 0x00, 0x00][..], "utf-32le"),
        (&[0x00, 0x00, 0xfe, 0xff][..], "utf-32be"),
        (&[0xff, 0xfe][..], "utf-16le"),
        (&[0xfe, 0xff][..], "utf-16be"),
    ]
    .into_iter()
    .find_map(|(bom, encoding)| bytes.starts_with(bom).then_some(encoding))
}

fn decoded_text(
    text: String,
    source: Option<DecodedSource>,
    original_bytes: Option<Vec<u8>>,
) -> DecodedFile {
    if let Some(mut classification) = text_classification(&text) {
        classification.encoding = Some(source.as_ref().map_or("utf-8", |source| source.encoding));
        let original_bytes = original_bytes.unwrap_or_else(|| text.into_bytes());
        let snapshot = (source.is_none() || original_bytes.len() <= SMALL_BINARY_SNAPSHOT_BYTES)
            .then_some(original_bytes);
        DecodedFile::Unsupported(classification, snapshot)
    } else {
        DecodedFile::Text(text, source)
    }
}

/// Decoded text can hold a few control characters: bundled JavaScript keeps
/// them in string and regex literals. As in Git, only a NUL or more than one
/// control byte per 128 bytes suggests binary content.
fn text_classification(text: &str) -> Option<Classification> {
    let controls = text.bytes().filter(|&byte| is_control(byte)).count();
    (controls > text.len() / 128 || text.contains('\0')).then(likely_binary)
}

/// Bytes that do not decode have no text to weigh a control byte against.
fn control_classification(bytes: &[u8]) -> Option<Classification> {
    bytes
        .iter()
        .any(|&byte| is_control(byte))
        .then(likely_binary)
}

fn is_control(byte: u8) -> bool {
    matches!(byte, 0..=8 | 11 | 14..=31 | 127)
}

fn likely_binary() -> Classification {
    Classification {
        kind: ClassificationKind::LikelyBinary,
        confidence: ClassificationConfidence::Medium,
        reason: "non-display control bytes; binary content is likely, not proven".into(),
        encoding: None,
    }
}

fn unknown_page_encoding() -> Classification {
    Classification::unsupported(
        "invalid or split UTF-8; unknown text encoding or binary content, not proven binary".into(),
        None,
    )
}

pub enum DisplayPage<'a> {
    Text(&'a str),
    Unsupported(Classification),
}

/// A local byte-range observation, not a whole-file verdict. Original-byte
/// ranges never decode recognized encodings. A budget-generated cutoff may
/// leave a split character to the next page rather than encoding the prefix.
pub fn display_page(bytes: &[u8], at_file_start: bool, budget_cutoff: bool) -> DisplayPage<'_> {
    if at_file_start && let Some(encoding) = bom_encoding(bytes) {
        return DisplayPage::Unsupported(Classification::unsupported(
            "recognized encoded text in an original-byte range; no implicit decoding".into(),
            Some(encoding),
        ));
    }

    let text = match std::str::from_utf8(bytes) {
        Err(error) if budget_cutoff && error.error_len().is_none() && error.valid_up_to() > 0 => {
            // Only the exceptional boundary case uses a second validation;
            // the ordinary text route borrows the first validation's result.
            std::str::from_utf8(&bytes[..error.valid_up_to()])
        }
        validated => validated,
    };
    let Ok(text) = text else {
        return DisplayPage::Unsupported(
            control_classification(bytes).unwrap_or_else(unknown_page_encoding),
        );
    };
    text_classification(text).map_or(DisplayPage::Text(text), DisplayPage::Unsupported)
}

pub fn classify_page(bytes: &[u8], at_file_start: bool) -> Option<Classification> {
    match display_page(bytes, at_file_start, false) {
        DisplayPage::Text(_) => None,
        DisplayPage::Unsupported(classification) => Some(classification),
    }
}

/// UTF-8 is the default: its canonical bytes are the source bytes, so only a
/// decoded snapshot carries encoding and coordinate-space fields.
pub fn annotate(output: &mut serde_json::Value, source: Option<&DecodedSource>) {
    let Some(source) = source else {
        return;
    };
    output["source_encoding"] = serde_json::json!(source.encoding);
    output["selector_encoding"] = serde_json::json!("utf-8");
    output["selector_coordinate_space"] = serde_json::json!(SelectorCoordinateSpace::DecodedUtf8);
    output["source_sha256"] = serde_json::json!(source.sha256);
    output["source_bytes"] = serde_json::json!(source.bytes);
}
