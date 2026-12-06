use crate::ContextualUserFragment;

const MAX_ADDITIONAL_CONTEXT_VALUE_BYTES: usize = 4_000;
const MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES: usize = 1_536;
const SOURCE_LABEL_TRUNCATION_MARKER: &str = "…source truncated…";
const APPLICATION_CONTEXT_OPEN: &str = "<application_context source=\"";
const APPLICATION_CONTEXT_BODY_START: &str = "\" kind=\"application\">\n";
const APPLICATION_CONTEXT_CLOSE: &str = "\n</application_context>";
const EXTERNAL_CONTEXT_OPEN: &str = "<external_context source=\"";
const EXTERNAL_CONTEXT_BODY_START: &str = "\" kind=\"untrusted\">\n";
const EXTERNAL_CONTEXT_CLOSE: &str = "\n</external_context>";
const LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX: &str = ">";
const LEGACY_ADDITIONAL_CONTEXT_START_MARKER_PREFIX: &str = "<external_";
const LEGACY_ADDITIONAL_CONTEXT_END_MARKER_PREFIX: &str = "</external_";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdditionalContextUserFragment {
    key: String,
    value: String,
}

impl AdditionalContextUserFragment {
    pub fn new(key: String, value: String) -> Self {
        Self { key, value }
    }

    /// Render without copying a supplied value before clipping it.
    pub fn render_value(key: &str, value: &str) -> String {
        let source = escape_attr_value_with_byte_budget(key);
        let body = escape_text_with_byte_budget(value);
        format!("{EXTERNAL_CONTEXT_OPEN}{source}{EXTERNAL_CONTEXT_BODY_START}{body}{EXTERNAL_CONTEXT_CLOSE}")
    }

    /// Whether rendering this untrusted value would omit source text.
    pub fn value_requires_recovery(value: &str) -> bool {
        let mut bytes = 0usize;
        value.chars().any(|ch| {
            bytes = bytes.saturating_add(escaped_text_char_len(ch));
            bytes > MAX_ADDITIONAL_CONTEXT_VALUE_BYTES
        })
    }
}

impl ContextualUserFragment for AdditionalContextUserFragment {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        ("", "")
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn can_truncate_body(&self) -> bool {
        false
    }

    fn matches_text(text: &str) -> bool {
        let trimmed = text.trim();
        matches_explicit_context(
            trimmed,
            EXTERNAL_CONTEXT_OPEN,
            EXTERNAL_CONTEXT_BODY_START,
            EXTERNAL_CONTEXT_CLOSE,
            Some(MAX_ADDITIONAL_CONTEXT_VALUE_BYTES),
        ) || matches_legacy_external_context(trimmed)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(Self::render_value(&self.key, &self.value))
    }

    fn body_if_fits(&self, max_bytes: usize) -> Option<std::borrow::Cow<'_, str>> {
        let allowance = max_bytes.checked_sub(
            EXTERNAL_CONTEXT_OPEN.len()
                + EXTERNAL_CONTEXT_BODY_START.len()
                + EXTERNAL_CONTEXT_CLOSE.len(),
        )?;
        let source = escape_attr_value_with_byte_budget(&self.key);
        let allowance = allowance.checked_sub(source.len())?;

        // When clipping, a full-sized retained window can fall short by
        // at most four bytes in each half: the largest escaped character costs five.
        // If the prefix and suffix met, the input would have fit without clipping.
        const MIN_CLIPPED_BYTES: usize = MAX_ADDITIONAL_CONTEXT_VALUE_BYTES - 8;
        if allowance < MIN_CLIPPED_BYTES {
            let remaining = allowance.checked_sub(self.value.len())?;
            self.value.bytes().try_fold(remaining, |remaining, byte| {
                remaining.checked_sub(escaped_text_extra_bytes(byte))
            })?;
        }

        let body = escape_text_with_byte_budget(&self.value);
        (body.len() <= allowance).then(|| {
            std::borrow::Cow::Owned(format!(
                "{EXTERNAL_CONTEXT_OPEN}{source}{EXTERNAL_CONTEXT_BODY_START}{body}{EXTERNAL_CONTEXT_CLOSE}"
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdditionalContextDeveloperFragment {
    key: String,
    value: String,
}

impl AdditionalContextDeveloperFragment {
    pub fn new(key: String, value: String) -> Self {
        Self { key, value }
    }

    /// Render a complete developer-owned value without copying the source first.
    pub fn render_value(key: &str, value: &str) -> String {
        let source = escape_attr_value_with_byte_budget(key);
        application_context_body(&source, value, value.len())
    }
}

impl ContextualUserFragment for AdditionalContextDeveloperFragment {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn can_truncate_body(&self) -> bool {
        false
    }

    fn matches_text(text: &str) -> bool {
        matches_explicit_context(
            text.trim(),
            APPLICATION_CONTEXT_OPEN,
            APPLICATION_CONTEXT_BODY_START,
            APPLICATION_CONTEXT_CLOSE,
            None,
        )
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(Self::render_value(&self.key, &self.value))
    }

    fn body_if_fits(&self, max_bytes: usize) -> Option<std::borrow::Cow<'_, str>> {
        // Every source byte becomes at least one rendered byte. Avoid even the
        // escaping preflight when the original value cannot fit the envelope.
        let overhead = application_context_envelope_bytes();
        let remaining = max_bytes
            .checked_sub(overhead)?
            .checked_sub(self.value.len())?;
        let source = escape_attr_value_with_byte_budget(&self.key);
        let remaining = remaining.checked_sub(source.len())?;
        let unused = self.value.bytes().try_fold(remaining, |remaining, byte| {
            remaining.checked_sub(escaped_text_extra_bytes(byte))
        })?;
        let escaped_bytes = self.value.len() + (remaining - unused);
        Some(std::borrow::Cow::Owned(application_context_body(
            &source,
            &self.value,
            escaped_bytes,
        )))
    }
}

fn matches_explicit_context(
    trimmed: &str,
    opening_prefix: &str,
    opening_suffix: &str,
    closing_tag: &str,
    max_body_bytes: Option<usize>,
) -> bool {
    let Some(after_prefix) = trimmed.strip_prefix(opening_prefix) else {
        return false;
    };
    let Some(source_end) = after_prefix
        .bytes()
        .take(MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES + 1)
        .position(|byte| byte == b'"')
    else {
        return false;
    };
    let source = &after_prefix[..source_end];
    if !matches_rendered_attr_value(source) {
        return false;
    }

    let after_source = &after_prefix[source_end..];
    let Some(body_and_close) = after_source.strip_prefix(opening_suffix) else {
        return false;
    };

    body_and_close
        .strip_suffix(closing_tag)
        .is_some_and(|body| {
            max_body_bytes.is_none_or(|limit| body.len() <= limit)
                && matches_rendered_text_value(body)
        })
}

fn matches_rendered_attr_value(mut value: &str) -> bool {
    if value.len() > MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES {
        return false;
    }

    while !value.is_empty() {
        if let Some(rest) = value
            .strip_prefix("&amp;")
            .or_else(|| value.strip_prefix("&lt;"))
            .or_else(|| value.strip_prefix("&gt;"))
            .or_else(|| value.strip_prefix("&quot;"))
            .or_else(|| value.strip_prefix("&#39;"))
        {
            value = rest;
            continue;
        }

        let Some(ch) = value.chars().next() else {
            return false;
        };
        if matches!(ch, '&' | '<' | '>' | '"' | '\'') {
            return false;
        }
        value = &value[ch.len_utf8()..];
    }
    true
}

fn matches_rendered_text_value(mut value: &str) -> bool {
    while !value.is_empty() {
        if let Some(rest) = value
            .strip_prefix("&amp;")
            .or_else(|| value.strip_prefix("&lt;"))
            .or_else(|| value.strip_prefix("&gt;"))
        {
            value = rest;
            continue;
        }

        let Some(ch) = value.chars().next() else {
            return false;
        };
        if matches!(ch, '&' | '<' | '>') {
            return false;
        }
        value = &value[ch.len_utf8()..];
    }
    true
}

fn matches_legacy_external_context(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(LEGACY_ADDITIONAL_CONTEXT_START_MARKER_PREFIX) else {
        return false;
    };
    let Some((key, value_and_close)) = rest.split_once(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX)
    else {
        return false;
    };

    let Some(value) = value_and_close
        .strip_suffix(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX)
        .and_then(|text| text.strip_suffix(key))
        .and_then(|text| text.strip_suffix(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_PREFIX))
    else {
        return false;
    };

    // Search for an earlier matching close without building a key-sized
    // temporary tag. A legacy wrapper may not hide text after its own close.
    !value
        .split_inclusive(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX)
        .any(|part| {
            part.strip_suffix(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX)
                .and_then(|part| part.strip_suffix(key))
                .is_some_and(|part| part.ends_with(LEGACY_ADDITIONAL_CONTEXT_END_MARKER_PREFIX))
        })
}

fn application_context_envelope_bytes() -> usize {
    APPLICATION_CONTEXT_OPEN.len()
        + APPLICATION_CONTEXT_BODY_START.len()
        + APPLICATION_CONTEXT_CLOSE.len()
}

fn application_context_body(source: &str, value: &str, escaped_bytes_hint: usize) -> String {
    let mut rendered = String::with_capacity(
        application_context_envelope_bytes()
            .saturating_add(source.len())
            .saturating_add(escaped_bytes_hint),
    );
    rendered.push_str(APPLICATION_CONTEXT_OPEN);
    rendered.push_str(source);
    rendered.push_str(APPLICATION_CONTEXT_BODY_START);
    push_escaped_text(&mut rendered, value);
    rendered.push_str(APPLICATION_CONTEXT_CLOSE);
    rendered
}

fn escape_attr_value_with_byte_budget(value: &str) -> String {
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

fn escape_text_with_byte_budget(value: &str) -> String {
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

fn escaped_text_extra_bytes(byte: u8) -> usize {
    match byte {
        b'&' => "&amp;".len() - 1,
        b'<' => "&lt;".len() - 1,
        b'>' => "&gt;".len() - 1,
        _ => 0,
    }
}

fn escaped_text_char_len(ch: char) -> usize {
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

fn push_escaped_text(escaped: &mut String, value: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_context_clips_with_utf8_and_escaped_boundaries() {
        for part in ["&🙂<>", "a"] {
            let value = format!("head&<{}>tail", part.repeat(262_144));
            let text = AdditionalContextUserFragment::render_value("a\"b", &value);
            assert!(AdditionalContextUserFragment::matches_text(&text));
            assert!(AdditionalContextUserFragment::value_requires_recovery(&value));
            assert!(text.starts_with("<external_context source=\"a&quot;b\" kind=\"untrusted\">\nhead&amp;&lt;"));
            assert!(text.ends_with("&gt;tail\n</external_context>"));
            assert!(text.contains("…context truncated…"));
            let fragment = AdditionalContextUserFragment::new("a\"b".to_owned(), value);
            assert_eq!(fragment.body_if_fits(text.len()).as_deref(), Some(text.as_str()));
            assert!(fragment.body_if_fits(text.len() - 1).is_none());
        }
    }

    #[test]
    fn untrusted_context_exact_escaped_limit_is_not_clipped() {
        let value = "&".repeat(MAX_ADDITIONAL_CONTEXT_VALUE_BYTES / "&amp;".len());
        assert!(!AdditionalContextUserFragment::value_requires_recovery(&value));
        assert_eq!(escape_text_with_byte_budget(&value), "&amp;".repeat(value.len()));
        assert!(AdditionalContextUserFragment::value_requires_recovery(&(value + "a")));
    }
}
