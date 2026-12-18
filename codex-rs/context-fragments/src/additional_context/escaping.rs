use super::MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES;
use super::MAX_ADDITIONAL_CONTEXT_VALUE_BYTES;

const SOURCE_LABEL_TRUNCATION_MARKER: &str = "…source truncated…";

pub(super) fn escape_attr_value_with_byte_budget(value: &str) -> String {
    let mut escaped_bytes = 0;
    for ch in value.chars() {
        escaped_bytes += escaped_attr_char_len(ch);
        if escaped_bytes > MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES {
            break;
        }
    }
    if escaped_bytes <= MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES {
        let mut escaped = String::with_capacity(escaped_bytes);
        push_escaped_attr_value(&mut escaped, value);
        return escaped;
    }

    let content_budget = MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES
        .saturating_sub(SOURCE_LABEL_TRUNCATION_MARKER.len());
    let (prefix_end, suffix_start, kept_escaped_bytes) =
        escaped_bounds(value, content_budget, escaped_attr_char_len);
    let mut escaped = String::with_capacity(
        kept_escaped_bytes
            .saturating_add(SOURCE_LABEL_TRUNCATION_MARKER.len())
            .min(MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES),
    );
    push_escaped_attr_value(&mut escaped, &value[..prefix_end]);
    escaped.push_str(SOURCE_LABEL_TRUNCATION_MARKER);
    push_escaped_attr_value(&mut escaped, &value[suffix_start..]);
    debug_assert!(escaped.len() <= MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES);
    escaped
}

pub(super) fn escape_text_with_byte_budget(value: &str) -> String {
    const MARKER: &str = "…context truncated…";
    let max_bytes = MAX_ADDITIONAL_CONTEXT_VALUE_BYTES;
    // UTF-8 bytes are already counted by len(); only ASCII escapes expand.
    // A raw value over the cap cannot fit, even before escaping.
    let escaped_bytes = max_bytes.checked_sub(value.len()).and_then(|remaining| {
        value.bytes().try_fold(remaining, |remaining, byte| {
            remaining.checked_sub(escaped_text_extra_bytes(byte))
        })
    });
    if let Some(remaining) = escaped_bytes {
        let mut escaped = String::with_capacity(max_bytes - remaining);
        push_escaped_text(&mut escaped, value);
        return escaped;
    }

    let (prefix_end, suffix_start, kept_escaped_bytes) =
        escaped_bounds(value, max_bytes - MARKER.len(), escaped_text_char_len);
    let mut escaped = String::with_capacity(kept_escaped_bytes + MARKER.len());
    push_escaped_text(&mut escaped, &value[..prefix_end]);
    escaped.push_str(MARKER);
    push_escaped_text(&mut escaped, &value[suffix_start..]);
    debug_assert!(escaped.len() <= max_bytes);
    escaped
}

fn escaped_bounds(
    value: &str,
    content_budget: usize,
    escaped_char_len: fn(char) -> usize,
) -> (usize, usize, usize) {
    let prefix_budget = content_budget / 2;
    let suffix_budget = content_budget - prefix_budget;
    let mut prefix_end = 0;
    let mut prefix_bytes = 0usize;
    for (idx, ch) in value.char_indices() {
        let char_len = escaped_char_len(ch);
        if prefix_bytes.saturating_add(char_len) > prefix_budget {
            break;
        }
        prefix_bytes += char_len;
        prefix_end = idx + ch.len_utf8();
    }

    let mut suffix_start = value.len();
    let mut suffix_bytes = 0usize;
    for (idx, ch) in value.char_indices().rev() {
        if idx < prefix_end {
            break;
        }
        let char_len = escaped_char_len(ch);
        if suffix_bytes.saturating_add(char_len) > suffix_budget {
            break;
        }
        suffix_bytes += char_len;
        suffix_start = idx;
    }

    (
        prefix_end,
        suffix_start,
        prefix_bytes.saturating_add(suffix_bytes),
    )
}

pub(super) fn escaped_text_extra_bytes(byte: u8) -> usize {
    match byte {
        b'&' => "&amp;".len() - 1,
        b'<' => "&lt;".len() - 1,
        b'>' => "&gt;".len() - 1,
        _ => 0,
    }
}

pub(super) fn escaped_text_char_len(ch: char) -> usize {
    if ch.is_ascii() {
        1 + escaped_text_extra_bytes(ch as u8)
    } else {
        ch.len_utf8()
    }
}

fn escaped_attr_char_len(ch: char) -> usize {
    match ch {
        '&' => "&amp;".len(),
        '<' => "&lt;".len(),
        '>' => "&gt;".len(),
        '"' => "&quot;".len(),
        '\'' => "&#39;".len(),
        _ => ch.len_utf8(),
    }
}

pub(super) fn push_escaped_text(escaped: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
}

fn push_escaped_attr_value(escaped: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
}
