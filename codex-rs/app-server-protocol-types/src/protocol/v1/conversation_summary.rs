//! Owns the deprecated getConversationSummary payloads.

use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(from = "ConversationSummarySelector")]
#[ts(as = "ConversationSummarySelector")]
pub enum GetConversationSummaryParams {
    #[serde(untagged)]
    RolloutPath {
        #[serde(rename = "rolloutPath")]
        rollout_path: PathBuf,
    },
    #[serde(untagged)]
    ThreadId {
        #[serde(rename = "conversationId")]
        conversation_id: ThreadId,
    },
}

// Reject only the other selector, even when it is explicitly null. Unrelated
// extension fields remain accepted and the public Rust variants stay unchanged.
#[derive(Deserialize, JsonSchema, TS)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum ConversationSummarySelector {
    RolloutPath {
        rollout_path: PathBuf,
        #[serde(
            rename = "conversationId",
            default,
            deserialize_with = "reject_summary_selector"
        )]
        #[schemars(schema_with = "absent_summary_selector_schema")]
        #[ts(optional, type = "never")]
        _conversation_id: Option<()>,
    },
    ThreadId {
        conversation_id: ThreadId,
        #[serde(
            rename = "rolloutPath",
            default,
            deserialize_with = "reject_summary_selector"
        )]
        #[schemars(schema_with = "absent_summary_selector_schema")]
        #[ts(optional, type = "never")]
        _rollout_path: Option<()>,
    },
}

fn reject_summary_selector<'de, D: serde::Deserializer<'de>>(
    _deserializer: D,
) -> Result<Option<()>, D::Error> {
    Err(serde::de::Error::custom("expected exactly one conversation selector"))
}

fn absent_summary_selector_schema(
    _generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    schemars::schema::Schema::Bool(false)
}

impl From<ConversationSummarySelector> for GetConversationSummaryParams {
    fn from(selector: ConversationSummarySelector) -> Self {
        match selector {
            ConversationSummarySelector::RolloutPath { rollout_path, .. } => {
                Self::RolloutPath { rollout_path }
            }
            ConversationSummarySelector::ThreadId { conversation_id, .. } => {
                Self::ThreadId { conversation_id }
            }
        }
    }
}

impl JsonSchema for GetConversationSummaryParams {
    fn schema_name() -> String {
        "GetConversationSummaryParams".to_owned()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        ConversationSummarySelector::json_schema(generator)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GetConversationSummaryResponse {
    pub summary: ConversationSummary,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub conversation_id: ThreadId,
    pub path: PathBuf,
    pub preview: String,
    pub timestamp: Option<String>,
    pub updated_at: Option<String>,
    pub model_provider: String,
    pub cwd: PathBuf,
    pub cli_version: String,
    pub source: SessionSource,
    pub git_info: Option<ConversationGitInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub struct ConversationGitInfo {
    pub sha: Option<String>,
    pub branch: Option<String>,
    pub origin_url: Option<String>,
}
