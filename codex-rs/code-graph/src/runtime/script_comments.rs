//! Finds the comments of a JavaScript or TypeScript source without parsing it.

use std::ops::Range;

/// Words after which a `/` starts a regular expression rather than a division.
const BEFORE_EXPRESSION: [&str; 14] = [
    "await",
    "case",
    "delete",
    "do",
    "else",
    "in",
    "instanceof",
    "new",
    "of",
    "return",
    "throw",
    "typeof",
    "void",
    "yield",
];

/// Byte ranges of the comments, in order. A `/` whose meaning is unclear is read so that a
/// mistake ends on its own line.
pub(super) fn spans(source: &str) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let line_end = |from: usize| {
        memchr::memchr(b'\n', &bytes[from..]).map_or(bytes.len(), |length| from + length)
    };
    let mut comments = Vec::new();
    let mut at = 0;
    if source.trim_start_matches('\u{feff}').starts_with("#!") {
        at = line_end(0);
        comments.push(0..at);
    }
    // Brace depth, and the depths at which a `}` returns to the text of a template.
    let mut depth = 0_usize;
    let mut templates: Vec<usize> = Vec::new();
    let mut after_operand = false;
    while let Some(byte) = bytes.get(at).copied() {
        let next = bytes.get(at + 1).copied();
        match byte {
            b'/' if next == Some(b'/') => {
                let end = line_end(at);
                comments.push(at..end);
                at = end;
            }
            b'/' if next == Some(b'*') => {
                let body = at + 2;
                let end = memchr::memmem::find(&bytes[body..], b"*/")
                    .map_or(bytes.len(), |length| body + length + 2);
                comments.push(at..end);
                at = end;
            }
            b'/' if !after_operand => {
                let end = regex_end(bytes, at + 1);
                after_operand = end.is_some();
                at = end.unwrap_or(at + 1);
            }
            b'"' | b'\'' => {
                at = string_end(bytes, at + 1, byte);
                after_operand = true;
            }
            b'`' => (at, after_operand) = template_text(bytes, at + 1, depth, &mut templates),
            b'}' if templates.last() == Some(&depth) => {
                templates.pop();
                (at, after_operand) = template_text(bytes, at + 1, depth, &mut templates);
            }
            b'{' | b'}' => {
                depth = if byte == b'{' {
                    depth + 1
                } else {
                    depth.saturating_sub(1)
                };
                after_operand = false;
                at += 1;
            }
            _ if is_word(byte) => {
                let length = bytes[at..]
                    .iter()
                    .take_while(|byte| is_word(**byte))
                    .count();
                let word = &bytes[at..at + length];
                after_operand = !BEFORE_EXPRESSION
                    .iter()
                    .any(|keyword| keyword.as_bytes() == word);
                at += length;
            }
            _ => {
                if !byte.is_ascii_whitespace() {
                    after_operand = matches!(byte, b')' | b']');
                }
                at += 1;
            }
        }
    }
    comments
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

/// Past the closing quote, or at the end of the line when the string is not closed.
fn string_end(bytes: &[u8], mut at: usize, quote: u8) -> usize {
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'\\' => at += 2,
            b'\n' => return at,
            _ if *byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// `None` when the line ends first, so the `/` was a division.
fn regex_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    let mut in_class = false;
    loop {
        match bytes.get(at)? {
            b'\n' => return None,
            b'\\' => at += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => return Some(at + 1),
            _ => {}
        }
        at += 1;
    }
}

/// Reads template text up to its end or to a `${`. Returns where code goes on, and whether an
/// operand precedes it.
fn template_text(
    bytes: &[u8],
    mut at: usize,
    depth: usize,
    templates: &mut Vec<usize>,
) -> (usize, bool) {
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'\\' => at += 2,
            b'`' => return (at + 1, true),
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                templates.push(depth);
                return (at + 2, false);
            }
            _ => at += 1,
        }
    }
    (bytes.len(), true)
}
