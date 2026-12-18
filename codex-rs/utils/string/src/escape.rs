//! Streaming escape rules. XML byte counts and rendered text use the same substitutions.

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
