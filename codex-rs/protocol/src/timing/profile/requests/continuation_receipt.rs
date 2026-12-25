//! Identifies a continuation the host answered without the model.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum DeterministicContinuationClass {
    #[default]
    UnchangedWait,
    ArtifactRange,
    AgentEventWait,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum DeterministicContinuationHostAction {
    #[default]
    AwaitStateChange,
    DrainArtifactRanges,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, JsonSchema, TS)]
#[schemars(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct TurnTimingDeterministicContinuationReceipt {
    pub class: DeterministicContinuationClass,
    pub resource_identity_hash: String,
    pub state_revision: String,
    pub host_action: DeterministicContinuationHostAction,
    pub wire_identity: String,
    /// Internal proof of the owner-specific action bounds. The owning
    /// subsystem retains the exact typed bounds; telemetry identity carries
    /// only this redacted hash. It is intentionally absent from every wire,
    /// schema, and generated TypeScript representation.
    #[schemars(skip)]
    #[ts(skip)]
    pub action_bounds_hash: String,
    pub suppressed_continuation_count: u32,
}

impl TurnTimingDeterministicContinuationReceipt {
    pub fn new(
        class: DeterministicContinuationClass,
        resource_identity_hash: String,
        state_revision: String,
        host_action: DeterministicContinuationHostAction,
        action_bounds_hash: String,
        suppressed_continuation_count: u32,
    ) -> Self {
        let wire_identity = derive_continuation_wire_identity(
            class,
            &resource_identity_hash,
            &state_revision,
            host_action,
        );
        Self {
            class,
            resource_identity_hash,
            state_revision,
            host_action,
            wire_identity,
            action_bounds_hash,
            suppressed_continuation_count,
        }
    }

    pub fn wire_identity(&self) -> String {
        self.expected_wire_identity()
    }

    pub fn runtime_identity(&self) -> Option<String> {
        if self.action_bounds_hash.is_empty() {
            return None;
        }
        Some(format!(
            "{}|bounds:{}:{}",
            self.expected_wire_identity(),
            self.action_bounds_hash.len(),
            self.action_bounds_hash,
        ))
    }

    fn expected_wire_identity(&self) -> String {
        derive_continuation_wire_identity(
            self.class,
            &self.resource_identity_hash,
            &self.state_revision,
            self.host_action,
        )
    }
}

fn derive_continuation_wire_identity(
    class: DeterministicContinuationClass,
    resource_identity_hash: &str,
    state_revision: &str,
    host_action: DeterministicContinuationHostAction,
) -> String {
    fn class_name(class: DeterministicContinuationClass) -> &'static str {
        match class {
            DeterministicContinuationClass::UnchangedWait => "unchanged_wait",
            DeterministicContinuationClass::ArtifactRange => "artifact_range",
            DeterministicContinuationClass::AgentEventWait => "agent_event_wait",
        }
    }
    fn action_name(action: DeterministicContinuationHostAction) -> &'static str {
        match action {
            DeterministicContinuationHostAction::AwaitStateChange => "await_state_change",
            DeterministicContinuationHostAction::DrainArtifactRanges => "drain_artifact_ranges",
        }
    }
    format!(
        "v1|{}|{}:{}|{}:{}|{}",
        class_name(class),
        resource_identity_hash.len(),
        resource_identity_hash,
        state_revision.len(),
        state_revision,
        action_name(host_action),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeterministicContinuationReceiptRef<'a> {
    class: DeterministicContinuationClass,
    resource_identity_hash: &'a str,
    state_revision: &'a str,
    host_action: DeterministicContinuationHostAction,
    wire_identity: String,
    suppressed_continuation_count: u32,
}

impl Serialize for TurnTimingDeterministicContinuationReceipt {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let expected = self.expected_wire_identity();
        DeterministicContinuationReceiptRef {
            class: self.class,
            resource_identity_hash: &self.resource_identity_hash,
            state_revision: &self.state_revision,
            host_action: self.host_action,
            wire_identity: expected,
            suppressed_continuation_count: self.suppressed_continuation_count,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeterministicContinuationReceiptOwned {
    class: DeterministicContinuationClass,
    resource_identity_hash: String,
    state_revision: String,
    host_action: DeterministicContinuationHostAction,
    #[serde(default)]
    wire_identity: Option<String>,
    suppressed_continuation_count: u32,
}

impl<'de> Deserialize<'de> for TurnTimingDeterministicContinuationReceipt {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = DeterministicContinuationReceiptOwned::deserialize(deserializer)?;
        let expected = derive_continuation_wire_identity(
            wire.class,
            &wire.resource_identity_hash,
            &wire.state_revision,
            wire.host_action,
        );
        if let Some(serialized) = wire.wire_identity
            && serialized != expected
        {
            return Err(serde::de::Error::custom(
                "deterministic continuation wireIdentity does not match its canonical public fields",
            ));
        }
        Ok(Self {
            class: wire.class,
            resource_identity_hash: wire.resource_identity_hash,
            state_revision: wire.state_revision,
            host_action: wire.host_action,
            wire_identity: expected,
            action_bounds_hash: String::new(),
            suppressed_continuation_count: wire.suppressed_continuation_count,
        })
    }
}
