use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::InstanceType;
use schemars::schema::NumberValidation;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MultiAgentV2ConfigToml {
    /// Maximum concurrent agent threads in a session, including the root.
    /// A value of 1 leaves no capacity for child threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "multi_agent_v2_concurrency_schema")]
    pub max_concurrent_threads_per_session: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "multi_agent_wait_timeout_schema")]
    pub min_wait_timeout_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "multi_agent_wait_timeout_schema")]
    pub max_wait_timeout_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "multi_agent_wait_timeout_schema")]
    pub default_wait_timeout_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_agent_usage_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_usage_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[a-zA-Z0-9_-]+$"))]
    pub tool_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_spawn_agent_metadata: Option<bool>,
}

fn multi_agent_v2_concurrency_schema(_generator: &mut SchemaGenerator) -> Schema {
    integer_schema(
        crate::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION as i64,
        None,
    )
}

fn multi_agent_wait_timeout_schema(_generator: &mut SchemaGenerator) -> Schema {
    integer_schema(
        crate::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS,
        Some(crate::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS),
    )
}

fn integer_schema(minimum: i64, maximum: Option<i64>) -> Schema {
    Schema::Object(SchemaObject {
        instance_type: Some(InstanceType::Integer.into()),
        number: Some(Box::new(NumberValidation {
            minimum: Some(minimum as f64),
            maximum: maximum.map(|value| value as f64),
            ..Default::default()
        })),
        ..Default::default()
    })
}

/// Minimum supported per-session thread cap for multi-agent v2.
pub const MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION: usize = 1;

/// Default per-session thread cap for multi-agent v2, including the root agent.
pub const MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION: usize = 5;

/// Minimum supported wait timeout for multi-agent tools.
pub const MULTI_AGENT_MIN_WAIT_TIMEOUT_MS: i64 = 60_000;

/// Maximum supported wait timeout for multi-agent tools.
pub const MULTI_AGENT_MAX_WAIT_TIMEOUT_MS: i64 = 60 * 60 * 1000;

/// Default wait timeout for multi-agent tools.
pub const MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS: i64 = MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
