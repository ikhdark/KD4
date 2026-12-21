//! Hidden user-context fragment for extension-owned model steering.

use super::ContextualUserFragment;
use super::escape_fragment_delimiters;
use std::error::Error;
use std::fmt;

use codex_context_fragments::user_context::INTERNAL_CONTEXT;
use codex_context_fragments::user_context::is_internal_context;
use codex_context_fragments::user_context::is_valid_internal_context_source;

/// Source label for hidden internal model context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalContextSource(String);

impl InternalContextSource {
    /// Creates a source label for an internal model-context fragment.
    ///
    /// Sources are intentionally constrained so the value can be embedded in the
    /// wrapper without escaping and still remain easy to audit in stored history.
    pub fn new(source: impl Into<String>) -> Result<Self, InvalidInternalContextSource> {
        let source = source.into();
        if is_valid_internal_context_source(&source) {
            Ok(Self(source))
        } else {
            Err(InvalidInternalContextSource { source })
        }
    }

    /// Creates a source label from a trusted static string.
    pub fn from_static(source: &'static str) -> Self {
        Self::new(source)
            .unwrap_or_else(|_| panic!("invalid static internal context source: {source}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Error returned when an internal model-context source is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidInternalContextSource {
    source: String,
}

impl fmt::Display for InvalidInternalContextSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = &self.source;
        write!(
            f,
            "invalid internal model context source {source:?}; expected [a-z][a-z0-9_]*"
        )
    }
}

impl Error for InvalidInternalContextSource {}

/// Hidden runtime-owned context injected into model input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalModelContextFragment {
    source: InternalContextSource,
    body: String,
}

impl InternalModelContextFragment {
    /// Creates hidden model context with an extension-owned source label.
    pub fn new(source: InternalContextSource, body: impl Into<String>) -> Self {
        Self {
            source,
            body: body.into(),
        }
    }
}

impl ContextualUserFragment for InternalModelContextFragment {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        INTERNAL_CONTEXT
    }

    fn matches_text(text: &str) -> bool {
        is_internal_context(text)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned({
            let source = self.source.as_str();
            let (open, close) = INTERNAL_CONTEXT;
            let body = escape_fragment_delimiters(&self.body, &[open, close]);
            format!(" source=\"{source}\">\n{body}\n")
        })
    }
}
