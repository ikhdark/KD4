//! Owns the control frame sent when the server retires a stdio connection.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Stdio transport control frame, sent only after a negotiated connection is retired.
/// Parse it separately from application notifications and initialize again on the same pipes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "method", content = "params")]
pub enum StdioConnectionRetiredNotification {
    #[serde(rename = "transport/stdioConnectionRetired")]
    Retired { reason: StdioConnectionRetiredReason },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum StdioConnectionRetiredReason {
    OutputBacklog,
    IngressSaturation,
}
