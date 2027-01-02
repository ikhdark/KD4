//! Owns the decoded events a response stream delivers.

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use futures::Stream;
use serde::Deserialize;

use crate::error::ApiError;
use crate::response_event_channel::ResponseEventReceiver;

#[derive(Debug)]
pub enum ResponseEvent {
    Created { response_id: Option<String> },
    SafetyBuffering(SafetyBuffering),
    OutputItemDone(ResponseItem),
    OutputItemAdded(ResponseItem),
    /// Server-reported model header, or the response envelope's model when
    /// no header was supplied. A difference alone does not prove rerouting.
    ServerModel(String),
    /// Emitted when the server recommends additional account verification.
    ModelVerifications(Vec<ModelVerification>),
    /// Emitted when the server includes moderation metadata for first-party turn presentation.
    TurnModerationMetadata(TurnModerationMetadataEvent),
    /// Emitted when `X-Reasoning-Included: true` is present on the response,
    /// meaning the server already accounted for past reasoning tokens and the
    /// client should not re-estimate them.
    ServerReasoningIncluded(bool),
    Completed {
        response_id: String,
        token_usage: Option<TokenUsage>,
        /// Did the model affirmatively end its turn? Some providers do not set this,
        /// so we rely on fallback logic when this is `None`.
        end_turn: Option<bool>,
    },
    OutputTextDelta(String),
    ToolCallInputDelta {
        item_id: String,
        call_id: Option<String>,
        delta: String,
    },
    ReasoningSummaryDelta {
        delta: String,
        summary_index: i64,
    },
    ReasoningSummaryDone {
        item_id: String,
        text: String,
        summary_index: i64,
    },
    ReasoningContentDelta {
        delta: String,
        content_index: i64,
    },
    ReasoningSummaryPartAdded {
        summary_index: i64,
    },
    RateLimits(RateLimitSnapshot, crate::QuotaSource),
}

impl ResponseEvent {
    /// Creation (even without an ID) or output confirms the request. A
    /// connection-level notice can arrive before the request was sent.
    pub fn confirms_request_acceptance(&self) -> bool {
        matches!(self, Self::Created { .. }) || self.advances_model_response()
    }

    /// Reports provider output progress, excluding response headers and sideband events.
    pub fn advances_model_response(&self) -> bool {
        match self {
            Self::OutputTextDelta(delta)
            | Self::ToolCallInputDelta { delta, .. }
            | Self::ReasoningSummaryDelta { delta, .. }
            | Self::ReasoningContentDelta { delta, .. } => !delta.is_empty(),
            Self::OutputItemAdded(_)
            | Self::OutputItemDone(_)
            | Self::ReasoningSummaryDone { .. }
            | Self::Completed { .. } => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SafetyBuffering {
    pub use_cases: Vec<String>,
    pub reasons: Vec<String>,
    #[serde(skip)]
    pub show_buffering_ui: bool,
    #[serde(rename = "retry_model")]
    pub faster_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SafetyBufferingTreatment {
    pub faster_model: Option<String>,
}

pub struct ResponseStream {
    pub rx_event: ResponseEventReceiver<ApiError>,
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx_event.poll_recv(cx)
    }
}
