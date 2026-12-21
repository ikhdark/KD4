mod escaping;
mod matching;

use crate::ContextualUserFragment;
use self::escaping::escape_attr_value_with_byte_budget;
use self::escaping::escape_text_with_byte_budget;
use self::escaping::escaped_text_char_len;
use self::escaping::escaped_text_extra_bytes;
use self::escaping::push_escaped_text;
use self::matching::matches_explicit_context;
use self::matching::matches_legacy_external_context;

const MAX_ADDITIONAL_CONTEXT_VALUE_BYTES: usize = 4_000;
const MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES: usize = 1_536;
const APPLICATION_CONTEXT_OPEN: &str = "<application_context source=\"";
const APPLICATION_CONTEXT_BODY_START: &str = "\" kind=\"application\">\n";
const APPLICATION_CONTEXT_CLOSE: &str = "\n</application_context>";
const EXTERNAL_CONTEXT_OPEN: &str = "<external_context source=\"";
const EXTERNAL_CONTEXT_BODY_START: &str = "\" kind=\"untrusted\">\n";
const EXTERNAL_CONTEXT_CLOSE: &str = "\n</external_context>";

fn external_context_body(source: &str, body: &str) -> String {
    format!("{EXTERNAL_CONTEXT_OPEN}{source}{EXTERNAL_CONTEXT_BODY_START}{body}{EXTERNAL_CONTEXT_CLOSE}")
}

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
        external_context_body(&source, &body)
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
        (body.len() <= allowance)
            .then(|| std::borrow::Cow::Owned(external_context_body(&source, &body)))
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
