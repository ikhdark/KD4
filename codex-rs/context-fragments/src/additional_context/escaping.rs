use super::MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES;
use super::MAX_ADDITIONAL_CONTEXT_VALUE_BYTES;

// These fragment envelopes preserve whitespace and control characters verbatim.
#[derive(Clone, Copy)]
pub(super) enum Escaping {
    Attribute,
    Text,
}

impl Escaping {
    fn replacement(self, ch: char) -> Option<&'static str> {
        match ch {
            '&' => Some("&amp;"),
            '<' => Some("&lt;"),
            '>' => Some("&gt;"),
            '"' if matches!(self, Self::Attribute) => Some("&quot;"),
            '\'' if matches!(self, Self::Attribute) => Some("&#39;"),
            _ => None,
        }
    }

    pub(super) fn len_if_fits(self, value: &str, budget: usize) -> Option<usize> {
        // Only ASCII escapes expand; UTF-8 bytes are already counted by len().
        let remaining = budget.checked_sub(value.len())?;
        let unused = value.bytes().try_fold(remaining, |remaining, byte| {
            remaining.checked_sub(self.replacement(char::from(byte)).map_or(0, |s| s.len() - 1))
        })?;
        Some(budget - unused)
    }

    pub(super) fn push(self, escaped: &mut String, value: &str) {
        for ch in value.chars() {
            match self.replacement(ch) {
                Some(entity) => escaped.push_str(entity),
                None => escaped.push(ch),
            }
        }
    }

    pub(super) fn render_bounded(self, value: &str) -> String {
        let (max_bytes, marker) = match self {
            Self::Attribute => (MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES, "…source truncated…"),
            Self::Text => (MAX_ADDITIONAL_CONTEXT_VALUE_BYTES, "…context truncated…"),
        };
        if let Some(bytes) = self.len_if_fits(value, max_bytes) {
            let mut escaped = String::with_capacity(bytes);
            self.push(&mut escaped, value);
            return escaped;
        }

        let (prefix_end, suffix_start, kept_bytes) =
            escaped_bounds(value, max_bytes - marker.len(), |ch| {
                self.replacement(ch).map_or(ch.len_utf8(), str::len)
            });
        let mut escaped = String::with_capacity(kept_bytes + marker.len());
        self.push(&mut escaped, &value[..prefix_end]);
        escaped.push_str(marker);
        self.push(&mut escaped, &value[suffix_start..]);
        debug_assert!(escaped.len() <= max_bytes);
        escaped
    }

    pub(super) fn matches_rendered(self, mut value: &str) -> bool {
        while let Some(ch) = value.chars().next() {
            if ch == '&' {
                let Some(rest) = ['&', '<', '>', '"', '\''].into_iter()
                    .filter_map(|ch| self.replacement(ch))
                    .find_map(|entity| value.strip_prefix(entity))
                else {
                    return false;
                };
                value = rest;
            } else if self.replacement(ch).is_some() {
                return false;
            } else {
                value = &value[ch.len_utf8()..];
            }
        }
        true
    }
}

fn escaped_bounds(
    value: &str,
    content_budget: usize,
    escaped_char_len: impl Fn(char) -> usize,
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
