//! Owns the elicitation request with its response as callers see them.

use rmcp::model::ElicitRequestParams;
use rmcp::model::ElicitResult;
use rmcp::model::ElicitationAction;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq)]
pub enum Elicitation {
    Mcp(ElicitRequestParams),
    OpenAiForm {
        meta: Option<serde_json::Value>,
        message: String,
        requested_schema: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationResponse {
    pub action: ElicitationAction,
    pub content: Option<serde_json::Value>,
    #[serde(rename = "_meta")]
    pub meta: Option<serde_json::Value>,
}

impl From<ElicitResult> for ElicitationResponse {
    fn from(value: ElicitResult) -> Self {
        Self {
            action: value.action,
            content: value.content,
            meta: value.meta.map(|meta| serde_json::Value::Object(meta.0)),
        }
    }
}

impl From<ElicitationResponse> for ElicitResult {
    /// Preserves object metadata supported by RMCP. Non-object metadata is omitted;
    /// the runtime's custom response serializer supports arbitrary JSON metadata.
    fn from(value: ElicitationResponse) -> Self {
        let mut result = Self::new(value.action);
        result.content = value.content;
        result.meta = value.meta.and_then(|meta| match meta {
            serde_json::Value::Object(meta) => Some(rmcp::model::MetaObject(meta)),
            _ => None,
        });
        result
    }
}
