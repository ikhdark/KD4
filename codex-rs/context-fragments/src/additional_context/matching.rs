use super::MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES;

const LEGACY_ADDITIONAL_CONTEXT_END_MARKER_SUFFIX: &str = ">";
const LEGACY_ADDITIONAL_CONTEXT_START_MARKER_PREFIX: &str = "<external_";
const LEGACY_ADDITIONAL_CONTEXT_END_MARKER_PREFIX: &str = "</external_";

pub(super) fn matches_explicit_context(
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

pub(super) fn matches_legacy_external_context(trimmed: &str) -> bool {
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
