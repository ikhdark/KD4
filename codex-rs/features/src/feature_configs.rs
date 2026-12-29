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
}

fn multi_agent_v2_concurrency_schema(_generator: &mut SchemaGenerator) -> Schema {
    Schema::Object(SchemaObject {
        instance_type: Some(InstanceType::Integer.into()),
        number: Some(Box::new(NumberValidation {
            minimum: Some(MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION as f64),
            ..Default::default()
        })),
        ..Default::default()
    })
}

/// Minimum supported per-session thread cap for multi-agent v2.
pub const MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION: usize = 1;

/// Default per-session thread cap for multi-agent v2, including the root agent.
pub const MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION: usize = 5;
