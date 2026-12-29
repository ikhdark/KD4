//! Owns the typed inputs for shortening a model projection.

use std::sync::Arc;

use codex_utils_output_truncation::OutputDiagnosticClass as ToolOutputDiagnosticClass;
use serde::Serialize;
use serde_json::Value as JsonValue;

use super::outcome::ToolOutputOutcome;

/// Producer-owned category for a structured model-projection fragment.
///
/// Categories describe semantics only. They are not serialized into the public
/// protocol and producers remain free to omit fragments entirely.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ToolOutputProjectionFragmentKind {
    ErrorOrDiagnostic,
    ValidationFailureOrFinalSummary,
    ProcessFinalStatus,
    ContextualSpillableText,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShellOutputProjectionSource {
    pub exit_code: i32,
    pub command_text: Option<String>,
    /// The command builds, checks or tests.
    pub is_check: bool,
    /// Exact producer streams, only when they cover the same aggregate chunk.
    pub streams: Option<(String, String)>,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolOutputProjectionFragment {
    /// Stable producer-owned identity for exact selection and recovery accounting.
    pub id: Option<String>,
    pub kind: ToolOutputProjectionFragmentKind,
    pub text: Arc<str>,
    /// Defer diagnostic selection until envelope/section overhead is known.
    /// `text` remains canonical input, not an already-budgeted summary.
    pub shell_output: Option<ShellOutputProjectionSource>,
}

impl ToolOutputProjectionFragment {
    pub fn new(kind: ToolOutputProjectionFragmentKind, text: impl Into<Arc<str>>) -> Self {
        Self {
            id: None,
            kind,
            text: text.into(),
            shell_output: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// Typed inputs for reducing a textual model projection.
///
/// `spillable_text` is producer text that may be represented by an opaque
/// artifact. `essential_inline` contains control/state data that must remain
/// visible. The dispatcher must consume these fields directly and never infer
/// them by parsing a rendered response.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutputProjectionMetadata {
    pub outcome: ToolOutputOutcome,
    pub diagnostic_class: ToolOutputDiagnosticClass,
    /// Optional structured high-signal content. An empty collection preserves
    /// the generic spillable-text projection used by existing producers.
    pub fragments: Vec<ToolOutputProjectionFragment>,
    pub spillable_text: Vec<Arc<str>>,
    pub essential_inline: JsonValue,
    pub requested_limit: Option<usize>,
    /// Producer-owned exact line ranges that are safe to drain from the raw
    /// artifact without another model decision. Empty means fail open to the
    /// existing model-driven `read_tool_output` path.
    pub predetermined_ranges: Vec<ToolOutputProjectionRange>,
    /// Producer-owned exact JSON Pointer selectors that are safe to drain from
    /// the canonical JSON artifact without another model decision. Empty means
    /// fail open to the existing model-driven `read_tool_output` path.
    pub predetermined_json_pointers: Vec<ToolOutputProjectionJsonPointer>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionRange {
    /// Stable producer-owned range identity; never inferred from rendered text.
    pub id: String,
    /// Inclusive one-based line bounds in the canonical raw artifact.
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionJsonPointer {
    /// Stable producer-owned selector identity; never inferred from rendered text.
    pub id: String,
    /// RFC 6901 pointer into the canonical JSON artifact.
    pub pointer: String,
}
