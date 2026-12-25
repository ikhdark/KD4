//! Owns the error returned when a bounded queue or slot is full.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::JSONRPCErrorError;

pub const SERVER_OVERLOADED_RETRY: &str = "Server overloaded; retry later.";

pub const OVERLOADED_ERROR_CODE: i64 = -32001;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub enum OverloadReason {
    TransportIngress,
    TransportEgress,
    SerializedRequestQueue,
    InProcessRequestQueue,
    InProcessServerRequestQueue,
    RemoteAppServerEventQueue,
    InProcessAppServerEventQueue,
    InFlightTaskCapacity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct OverloadErrorData {
    pub reason: OverloadReason,
    /// Whether the rejected operation may be attempted again after backoff.
    /// For `transportEgress`, the current server only emits a retryable error
    /// for a read-only history page whose response could not be queued. A lost
    /// reply or event is not by itself permission to replay a mutating request.
    pub retryable: bool,
}

pub fn overloaded_error(reason: OverloadReason, message: impl Into<String>) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: OVERLOADED_ERROR_CODE,
        message: message.into(),
        data: Some(serde_json::json!({
            "reason": reason,
            "retryable": true,
        })),
    }
}
