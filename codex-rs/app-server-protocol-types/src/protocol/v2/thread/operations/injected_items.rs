//! Owns the payloads for appending raw Responses items to a thread.

use codex_protocol::models::ResponseItem;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadInjectItemsParams {
    pub thread_id: String,
    /// Supported Responses API items to append to the thread's model-visible history.
    /// Submitting the same items in a new request appends them again. Do not retry
    /// blindly when the first request may have committed.
    #[schemars(length(min = 1), with = "Vec<InjectedResponseItem>")]
    #[ts(as = "Vec<InjectedResponseItem>")]
    pub items: Vec<JsonValue>,
}

// Give schema clients the typed union without changing the server's indexed
// invalid-item diagnostics or exporting the additional-tools extension globally.
#[allow(dead_code)]
#[derive(JsonSchema, TS)]
#[serde(untagged)]
#[ts(export_to = "v2/")]
pub(crate) enum InjectedResponseItem {
    ResponseItem(ResponseItem),
    AdditionalTools(InjectedAdditionalTools),
}

#[allow(dead_code)]
#[derive(JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub(crate) enum InjectedAdditionalTools {
    AdditionalTools {
        #[ts(optional = nullable)]
        id: Option<codex_protocol::ResponseItemId>,
        role: String,
        tools: Vec<JsonValue>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadInjectItemsResponse {}
