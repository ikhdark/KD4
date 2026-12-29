mod escape;
mod json;
mod truncate;

use sha1::Digest;
use sha1::Sha1;

pub use escape::json_pointer_segment;
pub use escape::xml_attribute;
pub use escape::xml_text;
pub use escape::xml_text_len;
pub use json::json_escape_extra_bytes;
pub use json::to_ascii_json_string;
pub use truncate::TokenCountEstimate;
pub use truncate::approx_bytes_for_tokens;
pub use truncate::approx_token_count;
pub use truncate::approx_token_count_exceeds;
pub use truncate::approx_tokens_from_byte_count;
pub use truncate::truncate_middle_chars;
pub use truncate::truncate_middle_with_token_budget;

/// Normalize CRLF and bare CR, retaining the input allocation when unchanged.
pub fn normalize_newlines<'a>(
    text: impl Into<std::borrow::Cow<'a, str>>,
) -> std::borrow::Cow<'a, str> {
    let text = text.into();
    let Some(first) = text.find('\r') else {
        return text;
    };
    let mut normalized = String::with_capacity(text.len());
    normalized.push_str(&text[..first]);
    let mut chars = text[first..].chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            normalized.push('\n');
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            normalized.push(ch);
        }
    }
    std::borrow::Cow::Owned(normalized)
}

/// The ASCII character that a typographic dash, quote or space stands for; any other stays itself.
pub fn plain_punctuation(ch: char) -> char {
    match ch {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201B}' => '\'',
        '\u{201C}'..='\u{201F}' => '"',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

/// Whether `value` has the shape of a SHA-256 digest: 64 hexadecimal digits of
/// either case. Every producer here writes lowercase.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Return the lowercase SHA-1 digest for `bytes`.
pub fn sha1_hex(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha1::digest(bytes.as_ref()))
}

/// Sanitize a tag value to comply with metric tag validation rules:
/// only ASCII alphanumeric, '.', '_', '-', and '/' are allowed.
pub fn sanitize_metric_tag_value(value: &str) -> String {
    const MAX_LEN: usize = 256;
    let mut sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/') {
                ch
            } else {
                '_'
            }
        })
        .skip_while(|&ch| ch == '_')
        .take(MAX_LEN)
        .collect();
    if !sanitized.bytes().any(|byte| byte.is_ascii_alphanumeric()) {
        return "unspecified".to_string();
    }
    sanitized.truncate(sanitized.trim_end_matches('_').len());
    sanitized
}



