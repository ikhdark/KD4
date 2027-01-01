//! Untrusted snapshot values and one-off runtime notices share escaping, not lifetime.

mod escaping;
mod matching;

use crate::ContextualUserFragment;
use crate::RenderedContextFragment;
use codex_protocol::models::ResponseItem;
use self::escaping::Escaping;
use self::matching::matches_explicit_context;

/// Holds what the host tells at once: a finished background command with its output preview, or
/// the change notice for all sources that a turn tracks.
const MAX_ADDITIONAL_CONTEXT_VALUE_BYTES: usize = 12_000;
const MAX_ADDITIONAL_CONTEXT_SOURCE_LABEL_BYTES: usize = 1_536;
pub const APPLICATION_CONTEXT_OPEN: &str = "<application_context source=\"";
const APPLICATION_CONTEXT_BODY_START: &str = "\" kind=\"application\">\n";
const APPLICATION_CONTEXT_CLOSE: &str = "\n</application_context>";
pub const EXTERNAL_CONTEXT_OPEN: &str = "<external_context source=\"";
const RUNTIME_CONTEXT_OPEN: &str = "<external_context origin=\"runtime\" source=\"";
const EXTERNAL_CONTEXT_BODY_START: &str = "\" kind=\"untrusted\">\n";
const EXTERNAL_CONTEXT_CLOSE: &str = "\n</external_context>";

fn external_context_body(open: &str, source: &str, body: &str) -> String {
    format!("{open}{source}{EXTERNAL_CONTEXT_BODY_START}{body}{EXTERNAL_CONTEXT_CLOSE}")
}

fn matches_external_context(text: &str, open: &str) -> bool {
    matches_explicit_context(
        text.trim(),
        open,
        EXTERNAL_CONTEXT_BODY_START,
        EXTERNAL_CONTEXT_CLOSE,
        Some(MAX_ADDITIONAL_CONTEXT_VALUE_BYTES),
    )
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

    /// A notice is not a snapshot entry, even if a client uses the very same key.
    /// Keep the origin outside escaped data and the payload at untrusted user authority.
    pub fn runtime_notice(key: &str, value: &str) -> ResponseItem {
        let text = Self::render_external(RUNTIME_CONTEXT_OPEN, key, value);
        ContextualUserFragment::into(RenderedContextFragment::new("user", text))
    }

    pub fn matches_runtime_notice(text: &str) -> bool {
        matches_external_context(text, RUNTIME_CONTEXT_OPEN)
    }

    /// Render without copying a supplied value before clipping it.
    pub fn render_value(key: &str, value: &str) -> String {
        Self::render_external(EXTERNAL_CONTEXT_OPEN, key, value)
    }

    fn render_external(open: &str, key: &str, value: &str) -> String {
        let source = Escaping::Attribute.render_bounded(key);
        let body = Escaping::Text.render_bounded(value);
        external_context_body(open, &source, &body)
    }

    /// Whether rendering this untrusted value would omit source text.
    pub fn value_requires_recovery(value: &str) -> bool {
        Escaping::Text.len_if_fits(value, MAX_ADDITIONAL_CONTEXT_VALUE_BYTES).is_none()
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

    fn matches_text(text: &str) -> bool {
        matches_external_context(text, EXTERNAL_CONTEXT_OPEN)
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
        let source = Escaping::Attribute.render_bounded(&self.key);
        let allowance = allowance.checked_sub(source.len())?;

        // When clipping, a full-sized retained window can fall short by
        // at most four bytes in each half: the largest escaped character costs five.
        // If the prefix and suffix met, the input would have fit without clipping.
        const MIN_CLIPPED_BYTES: usize = MAX_ADDITIONAL_CONTEXT_VALUE_BYTES - 8;
        if allowance < MIN_CLIPPED_BYTES {
            Escaping::Text.len_if_fits(&self.value, allowance)?;
        }

        let body = Escaping::Text.render_bounded(&self.value);
        (body.len() <= allowance)
            .then(|| std::borrow::Cow::Owned(external_context_body(EXTERNAL_CONTEXT_OPEN, &source, &body)))
    }
}

pub struct AdditionalContextDeveloperFragment;

impl AdditionalContextDeveloperFragment {
    /// Render a complete developer-owned value without copying the source first.
    pub fn render_value(key: &str, value: &str) -> String {
        let source = Escaping::Attribute.render_bounded(key);
        let mut rendered = String::with_capacity(
            (APPLICATION_CONTEXT_OPEN.len()
                + APPLICATION_CONTEXT_BODY_START.len()
                + APPLICATION_CONTEXT_CLOSE.len())
                .saturating_add(source.len())
                .saturating_add(value.len()),
        );
        rendered.push_str(APPLICATION_CONTEXT_OPEN);
        rendered.push_str(&source);
        rendered.push_str(APPLICATION_CONTEXT_BODY_START);
        Escaping::Text.push(&mut rendered, value);
        rendered.push_str(APPLICATION_CONTEXT_CLOSE);
        rendered
    }

    pub fn matches_text(text: &str) -> bool {
        matches_explicit_context(
            text.trim(),
            APPLICATION_CONTEXT_OPEN,
            APPLICATION_CONTEXT_BODY_START,
            APPLICATION_CONTEXT_CLOSE,
            None,
        )
    }
}
