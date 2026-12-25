//! Reads or writes one versioned rollout line.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;

use super::RolloutItem;
use super::super::DiagnosticOrigin;

pub const CURRENT_ROLLOUT_FORMAT_VERSION: u32 = 1;

#[derive(Clone)]
pub struct RolloutLine {
    pub timestamp: String,
    pub item: RolloutItem,
}

#[derive(Serialize, JsonSchema)]
struct RolloutLineSchema<'a> {
    pub timestamp: &'a str,
    #[schemars(range(min = "CURRENT_ROLLOUT_FORMAT_VERSION", max = "CURRENT_ROLLOUT_FORMAT_VERSION"))]
    pub format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_origin: Option<&'a DiagnosticOrigin>,
    #[serde(flatten)]
    pub item: &'a RolloutItem,
}

impl JsonSchema for RolloutLine {
    fn schema_name() -> String {
        "RolloutLine".to_string()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::schema::Schema {
        let mut schema = RolloutLineSchema::json_schema(generator);
        // Only the recorder's completed-command encoding supports this
        // alias. Keep it out of TurnItem's general-purpose representation.
        let alias: schemars::schema::Schema = serde_json::from_value(serde_json::json!({
            "if": {"properties": {"payload": {
                "type": "object",
                "required": ["type", "item"],
                "properties": {
                    "type": {"const": "item_completed"},
                    "item": {"type": "object", "required": ["stdout_from_aggregated_output"]}
                }
            }}},
            "then": {"properties": {"payload": {"properties": {"item": {
                "required": ["type", "aggregated_output"],
                "properties": {
                    "type": {"const": "CommandExecution"},
                    "stdout_from_aggregated_output": {"const": true},
                    "aggregated_output": {"type": "string"}
                },
                "not": {"required": ["stdout"]}
            }}}}}
        })).expect("valid command stdout alias schema");
        if let schemars::schema::Schema::Object(object) = &mut schema {
            object.subschemas().all_of.get_or_insert_default().push(alias);
        }
        schema
    }
}

impl Serialize for RolloutLine {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RolloutLineSchema {
            timestamp: &self.timestamp,
            format_version: CURRENT_ROLLOUT_FORMAT_VERSION,
            diagnostic_origin: None,
            item: &self.item,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RolloutLine {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::decode_json_value(Value::deserialize(deserializer)?)
    }
}

impl RolloutLine {
    /// Decode a JSON value that the caller already owns, without rebuilding
    /// the JSON tree through another serde deserialization.
    pub fn from_json_value(value: Value) -> Result<Self, serde_json::Error> {
        Self::decode_json_value(value)
    }

    fn decode_json_value<E: serde::de::Error>(mut value: Value) -> Result<Self, E> {
        let fields = value
            .as_object_mut()
            .ok_or_else(|| E::custom("rollout line must be an object"))?;
        let timestamp = fields
            .remove("timestamp")
            .ok_or_else(|| E::missing_field("timestamp"))?;
        let timestamp = serde_json::from_value(timestamp).map_err(E::custom)?;
        let version = fields
            .remove("format_version")
            .ok_or_else(|| E::missing_field("format_version"))?;
        let version = serde_json::from_value::<u32>(version).map_err(E::custom)?;
        if version != CURRENT_ROLLOUT_FORMAT_VERSION {
            return Err(E::custom(format!(
                "unsupported rollout format version {version}; this build supports version {CURRENT_ROLLOUT_FORMAT_VERSION}"
            )));
        }
        // Older request totals include a separate skills bucket. Preserve
        // its contribution without changing totals or emitting the retired key.
        if fields.get("type").and_then(Value::as_str) == Some("event_msg")
            && let Some(requests) = fields.get_mut("payload")
                .filter(|event| matches!(event.get("type").and_then(Value::as_str), Some("task_complete" | "turn_aborted")))
                .and_then(|event| event.pointer_mut("/timing/modelRequests"))
                .and_then(Value::as_array_mut)
        {
            for request in requests {
                if let Some(categories) = request.get_mut("requestTokenCategories").and_then(Value::as_object_mut)
                    && let Some(skills) = categories.remove("skills").and_then(|value| value.as_u64())
                    && skills != 0
                {
                    let other = categories.entry("otherInjectedContext").or_insert(Value::from(0));
                    *other = other.as_u64().and_then(|count| count.checked_add(skills))
                        .ok_or_else(|| E::custom("invalid legacy injected context token count"))?.into();
                }
            }
        }
        if let Some(item) = fields
            .get_mut("payload")
            .filter(|event| matches!(event.get("type").and_then(Value::as_str), Some("item_started" | "item_completed")))
            .and_then(|event| event.get_mut("item"))
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("UserMessage"))
        {
            crate::user_input::discard_retired_selections(item.get_mut("content"));
        }

        if let Some(item) = fields
            .get_mut("payload")
            .and_then(Value::as_object_mut)
            .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("item_completed"))
            .and_then(|payload| payload.get_mut("item"))
            .and_then(Value::as_object_mut)
            && let Some(alias) = item.remove("stdout_from_aggregated_output")
        {
            if alias != Value::Bool(true)
                || item.get("type").and_then(Value::as_str) != Some("CommandExecution")
                || item.contains_key("stdout")
            {
                return Err(E::custom("invalid command stdout alias"));
            }
            let output = item
                .get("aggregated_output")
                .and_then(Value::as_str)
                .ok_or_else(|| E::custom("missing command stdout alias target"))?;
            item.insert("stdout".into(), Value::String(output.to_owned()));
        }

        let item = serde_json::from_value(Value::Object(std::mem::take(fields)))
            .map_err(E::custom)?;
        Ok(Self { timestamp, item })
    }
}
