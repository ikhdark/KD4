mod json;
mod truncate;

use sha1::Digest;
use sha1::Sha1;

pub use json::to_ascii_json_string;
pub use truncate::TokenCountEstimate;
pub use truncate::approx_bytes_for_tokens;
pub use truncate::approx_token_count;
pub use truncate::approx_token_count_exceeds;
pub use truncate::approx_tokens_from_byte_count;
pub use truncate::truncate_middle_chars;
pub use truncate::truncate_middle_chars_from_parts;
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

/// Format XML 1.0 text without an escaped copy. Preserve CR using a character
/// reference and replace XML-illegal characters with U+FFFD.
pub fn xml_text(text: &str) -> impl std::fmt::Display + '_ {
    EscapedText {
        text,
        kind: EscapeKind::XmlText,
    }
}

/// Count the UTF-8 bytes written by `xml_text` without allocating the escaped string.
pub fn xml_text_len(text: &str) -> usize {
    text.chars().fold(text.len(), |len, ch| {
        len.saturating_add(xml_text_replacement(ch).map_or(0, |replacement| {
            replacement.len() - ch.len_utf8()
        }))
    })
}

fn xml_text_replacement(ch: char) -> Option<&'static str> {
    match ch {
        '&' => Some("&amp;"),
        '<' => Some("&lt;"),
        '>' => Some("&gt;"),
        '\r' => Some("&#13;"),
        '\u{0}'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
            Some("\u{fffd}")
        }
        _ => None,
    }
}

/// Format a double-quoted XML 1.0 attribute, including whitespace character references.
/// Replace XML-illegal characters with U+FFFD, as for [`xml_text`].
pub fn xml_attribute(text: &str) -> impl std::fmt::Display + '_ {
    EscapedText {
        text,
        kind: EscapeKind::XmlAttribute,
    }
}

/// Format one RFC 6901 JSON pointer segment without an intermediate string.
pub fn json_pointer_segment(text: &str) -> impl std::fmt::Display + '_ {
    EscapedText {
        text,
        kind: EscapeKind::JsonPointer,
    }
}

enum EscapeKind {
    XmlText,
    XmlAttribute,
    JsonPointer,
}
struct EscapedText<'a> {
    text: &'a str,
    kind: EscapeKind,
}

impl std::fmt::Display for EscapedText<'_> {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut start = 0;
        for (index, ch) in self.text.char_indices() {
            let replacement = match (&self.kind, ch) {
                (EscapeKind::XmlAttribute, '"') => Some("&quot;"),
                (EscapeKind::XmlAttribute, '\n') => Some("&#10;"),
                (EscapeKind::XmlAttribute, '\t') => Some("&#9;"),
                (EscapeKind::XmlText | EscapeKind::XmlAttribute, ch) => xml_text_replacement(ch),
                (EscapeKind::JsonPointer, '~') => Some("~0"),
                (EscapeKind::JsonPointer, '/') => Some("~1"),
                _ => None,
            };
            if let Some(replacement) = replacement {
                output.write_str(&self.text[start..index])?;
                output.write_str(replacement)?;
                start = index + ch.len_utf8();
            }
        }
        output.write_str(&self.text[start..])
    }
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



