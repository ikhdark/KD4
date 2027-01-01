//! One discriminator for decoding, lifecycle validation, and safe diagnostics.

use serde::Deserialize;
use std::borrow::Cow;

macro_rules! frame_kinds {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        /// Only names recognized by the stream decoder may become telemetry tags.
        pub fn known_response_frame_name(name: &str) -> Option<&'static str> {
            match name {
                $($name => Some($name),)+
                _ => None,
            }
        }
        #[derive(Debug, PartialEq, Eq)]
        pub(crate) enum FrameKind<'a> {
            $($variant,)+
            Extension(Cow<'a, str>),
        }

        impl<'a> FrameKind<'a> {
            fn parse(name: Cow<'a, str>) -> Self {
                match name.as_ref() {
                    $($name => Self::$variant,)+
                    _ => Self::Extension(name),
                }
            }

            pub(super) fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::Extension(name) => name,
                }
            }
        }
    };
}

frame_kinds! {
    Error => "error",
    RateLimits => "codex.rate_limits",
    Metadata => "response.metadata",
    CodexMetadata => "codex.response.metadata",
    Created => "response.created",
    Queued => "response.queued",
    InProgress => "response.in_progress",
    Compacting => "response.compaction.compacting",
    Failed => "response.failed",
    Incomplete => "response.incomplete",
    Completed => "response.completed",
    ItemAdded => "response.output_item.added",
    ItemDone => "response.output_item.done",
    OutputTextDelta => "response.output_text.delta",
    RefusalDelta => "response.refusal.delta",
    RefusalDone => "response.refusal.done",
    CustomInputDelta => "response.custom_tool_call_input.delta",
    ArgumentsDelta => "response.function_call_arguments.delta",
    SummaryTextDelta => "response.reasoning_summary_text.delta",
    SummaryTextDone => "response.reasoning_summary_text.done",
    ReasoningTextDelta => "response.reasoning_text.delta",
    SummaryPartAdded => "response.reasoning_summary_part.added",
    ServerTiming => "responsesapi.websocket_timing",
    Message => "message",
}

impl<'de: 'a, 'a> Deserialize<'de> for FrameKind<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Name<'a>(#[serde(borrow)] Cow<'a, str>);

        Name::deserialize(deserializer).map(|Name(name)| Self::parse(name))
    }
}

impl FrameKind<'_> {
    /// Diagnostic-only names and extensions can reuse fields with incompatible types.
    pub(super) fn requires_valid_payload(&self) -> bool {
        !matches!(self, Self::Message | Self::Queued | Self::ServerTiming | Self::Extension(_))
    }

    pub(crate) fn diagnostic_name(&self) -> &str {
        match self {
            Self::Extension(_) => "unknown",
            _ => self.as_str(),
        }
    }

    pub(super) fn carries_scoped_receipt(&self) -> bool {
        matches!(self, Self::InProgress | Self::Completed)
    }

    pub(super) fn fragment_owner(&self) -> Option<&'static str> {
        match self {
            Self::OutputTextDelta | Self::RefusalDelta | Self::RefusalDone => Some("message"),
            Self::ArgumentsDelta => Some("function_call"),
            Self::CustomInputDelta => Some("custom_tool_call"),
            Self::ReasoningTextDelta | Self::SummaryTextDelta | Self::SummaryTextDone
            | Self::SummaryPartAdded => Some("reasoning"),
            _ => None,
        }
    }
}
