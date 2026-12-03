//! Text encoding detection and conversion utilities for shell output.
//!
//! Windows users frequently run into code pages such as CP1251 or CP866 when invoking commands
//! through VS Code. Those bytes show up as invalid UTF-8 and used to be replaced with the standard
//! Unicode replacement character. We now lean on `chardetng` and `encoding_rs` so we can
//! automatically detect and decode the vast majority of legacy encodings, with localized
//! replacement when the selected encoding cannot decode a byte sequence.

use chardetng::EncodingDetector;
use chardetng::Iso2022JpDetection;
use chardetng::Utf8Detection;
use encoding_rs::Encoding;
use encoding_rs::IBM866;
use encoding_rs::ISO_2022_JP;
use encoding_rs::UTF_8;
use encoding_rs::WINDOWS_1252;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct StreamOutput<T: Clone> {
    pub text: T,
    pub truncated_after_lines: Option<u32>,
    /// True when the producer observed bytes that could not be retained.
    pub truncated: bool,
}

impl StreamOutput<String> {
    pub fn new(text: String) -> Self {
        Self {
            text,
            truncated_after_lines: None,
            truncated: false,
        }
    }
}

impl StreamOutput<Vec<u8>> {
    pub fn from_utf8_lossy(&self) -> StreamOutput<String> {
        StreamOutput {
            text: bytes_to_string_smart_with_truncation(&self.text, self.truncated),
            truncated_after_lines: self.truncated_after_lines,
            truncated: self.truncated,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExecToolCallOutput {
    pub exit_code: i32,
    pub stdout: StreamOutput<String>,
    pub stderr: StreamOutput<String>,
    pub aggregated_output: StreamOutput<String>,
    pub duration: Duration,
    pub timed_out: bool,
}

impl Default for ExecToolCallOutput {
    fn default() -> Self {
        Self {
            exit_code: 0,
            stdout: StreamOutput::new(String::new()),
            stderr: StreamOutput::new(String::new()),
            aggregated_output: StreamOutput::new(String::new()),
            duration: Duration::ZERO,
            timed_out: false,
        }
    }
}

/// Attempts to convert arbitrary bytes to UTF-8 with best-effort encoding detection.
pub fn bytes_to_string_smart(bytes: &[u8]) -> String {
    bytes_to_string_smart_with_truncation(bytes, false)
}

/// Decodes retained output, using a producer-known truncation to avoid treating an incomplete
/// final code point as evidence against the encoding of the retained prefix.
pub fn bytes_to_string_smart_with_truncation(bytes: &[u8], truncated: bool) -> String {
    let utf8_error = match std::str::from_utf8(bytes) {
        Ok(utf8) => {
            // ISO-2022-JP designates Japanese character sets using only ASCII
            // bytes. Ordinary ANSI controls and an ASCII reset alone do not
            // justify treating otherwise valid UTF-8 as a legacy encoding.
            if bytes.contains(&0x1B)
                && bytes.is_ascii()
                && bytes.windows(3).any(|escape| {
                    matches!(escape, b"\x1B$@" | b"\x1B$B" | b"\x1B(J" | b"\x1B(I")
                })
                && detect_encoding(bytes, truncated) == ISO_2022_JP
            {
                return decode_bytes(bytes, ISO_2022_JP);
            }
            return utf8.to_owned();
        }
        Err(error) => error,
    };

    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        // Explicit stream metadata takes precedence over statistical detection.
        // Preserve a UTF-8 BOM as before, but consume the UTF-16 byte order marker.
        let bytes = if encoding == UTF_8 {
            bytes
        } else {
            &bytes[bom_len..]
        };
        return decode_bytes(bytes, encoding);
    }

    // A final non-ASCII byte after ASCII alone could be a complete legacy character.
    // Without any preceding multibyte evidence, keep the ordinary detection policy.
    let ambiguous_utf8_tail =
        utf8_error.error_len().is_none() && bytes[..utf8_error.valid_up_to()].is_ascii();
    let encoding = detect_encoding(bytes, truncated && !ambiguous_utf8_tail);
    decode_bytes(bytes, encoding)
}

fn detect_encoding(bytes: &[u8], truncated: bool) -> &'static Encoding {
    // A retained prefix need not end at a character boundary. Do not let EOF
    // penalize otherwise plausible multibyte encodings when capture stopped early.
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Allow);
    detector.feed(bytes, !truncated);
    let encoding = detector.guess(None, Utf8Detection::Allow);

    if encoding == IBM866 && looks_like_windows_1252_punctuation(bytes) {
        WINDOWS_1252
    } else {
        encoding
    }
}

fn decode_bytes(bytes: &[u8], encoding: &'static Encoding) -> String {
    // The selected decoder already replaces malformed sequences locally. Falling
    // back to UTF-8 would damage the rest of a correctly detected legacy stream.
    let (decoded, _) = encoding.decode_without_bom_handling(bytes);
    decoded.into_owned()
}

/// CP866 maps these Windows-1252 punctuation bytes to Cyrillic letters. Override
/// only when each ambiguous byte has a punctuation role in otherwise ASCII text.
fn looks_like_windows_1252_punctuation(bytes: &[u8]) -> bool {
    let mut single_quote_open = false;
    let mut double_quote_open = false;
    let mut at_line_start = true;
    let mut saw_ascii_letter = false;
    let mut saw_punctuation = false;

    for (index, &byte) in bytes.iter().enumerate() {
        if byte.is_ascii() {
            saw_ascii_letter |= byte.is_ascii_alphabetic();
            at_line_start = matches!(byte, b'\r' | b'\n')
                || (at_line_start && matches!(byte, b' ' | b'\t'));
            continue;
        }

        let previous = index.checked_sub(1).map(|i| bytes[i]);
        let next = bytes.get(index + 1).copied();
        let word_boundary = |byte: u8| byte.is_ascii() && !byte.is_ascii_alphanumeric();
        let starts_quote = previous.is_none_or(word_boundary)
            && next.is_some_and(|byte| byte.is_ascii_alphanumeric());
        let ends_quote = previous.is_some_and(|byte| byte.is_ascii_graphic())
            && next.is_none_or(word_boundary);
        let space = |byte: u8| matches!(byte, b' ' | b'\t');

        match byte {
            0x91 if starts_quote && !single_quote_open => single_quote_open = true,
            0x92 if previous.is_some_and(|byte| byte.is_ascii_alphabetic())
                && next.is_some_and(|byte| byte.is_ascii_alphabetic()) => {} // apostrophe
            0x92 if ends_quote && single_quote_open => single_quote_open = false,
            0x93 if starts_quote && !double_quote_open => double_quote_open = true,
            0x94 if ends_quote && double_quote_open => double_quote_open = false,
            0x95 if at_line_start && next.is_some_and(space) => {} // bullet
            0x96 | 0x97 if previous.is_some_and(space) && next.is_some_and(space) => {} // dash
            0x99 if previous.is_some_and(|byte| byte.is_ascii_alphanumeric())
                && next.is_none_or(word_boundary) => {} // trademark
            _ => return false,
        }
        at_line_start = false;
        saw_punctuation = true;
    }

    saw_punctuation && saw_ascii_letter && !single_quote_open && !double_quote_open
}

