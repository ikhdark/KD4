use crate::config_toml::ConfigToml;
use crate::types::RawMcpServerConfig;
use codex_features::MULTI_AGENT_V2_CONFIG_KEY;
use codex_features::user_settable_features;
use schemars::r#gen::SchemaGenerator;
use schemars::r#gen::SchemaSettings;
use schemars::schema::InstanceType;
use schemars::schema::ObjectValidation;
use schemars::schema::RootSchema;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde_json::Map;
use serde_json::Value;
use std::path::Path;

pub fn config_version_schema(_: &mut SchemaGenerator) -> Schema {
    SchemaObject {
        instance_type: Some(InstanceType::Integer.into()),
        enum_values: Some(vec![Value::from(crate::config_toml::CURRENT_CONFIG_VERSION)]),
        ..Default::default()
    }.into()
}

/// Schema for the public, user-settable `[features]` map.
pub fn features_schema(schema_gen: &mut SchemaGenerator) -> Schema {
    let mut object = SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        ..Default::default()
    };

    let mut validation = ObjectValidation::default();
    validation.properties.insert(
        MULTI_AGENT_V2_CONFIG_KEY.to_string(),
        schema_gen.subschema_for::<codex_features::MultiAgentV2ConfigToml>(),
    );
    for feature in user_settable_features() {
        validation
            .properties
            .insert(feature.key.to_string(), schema_gen.subschema_for::<bool>());
    }
    validation.additional_properties = Some(Box::new(Schema::Bool(false)));
    object.object = Some(Box::new(validation));

    Schema::Object(object)
}

/// Schema for the `[mcp_servers]` map using the raw input shape.
pub fn mcp_servers_schema(schema_gen: &mut SchemaGenerator) -> Schema {
    let mut object = SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        ..Default::default()
    };

    let validation = ObjectValidation {
        additional_properties: Some(Box::new(schema_gen.subschema_for::<RawMcpServerConfig>())),
        ..Default::default()
    };
    object.object = Some(Box::new(validation));

    Schema::Object(object)
}

/// Build the config schema for `config.toml`.
pub fn config_schema() -> RootSchema {
    SchemaSettings::draft07()
        .with(|settings| {
            settings.option_add_null_type = false;
        })
        .into_generator()
        .into_root_schema_for::<ConfigToml>()
}

/// Canonicalize a JSON value by sorting its keys.
pub fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            let mut sorted = Map::with_capacity(map.len());
            for (key, child) in entries {
                sorted.insert(key.clone(), canonicalize(child));
            }
            Value::Object(sorted)
        }
        _ => value.clone(),
    }
}

/// Apply TOML-specific annotations to each Draft 7 schema node, not to values
/// stored in examples, enums, or defaults.
fn normalize_toml_schema(schema: &mut Value) {
    let Some(schema) = schema.as_object_mut() else {
        return;
    };

    if schema.get("type").and_then(Value::as_str) == Some("integer") {
        let (min, max) = match schema.get("format").and_then(Value::as_str) {
            Some("int8") => (Value::from(i8::MIN), Value::from(i8::MAX)),
            Some("int16") => (Value::from(i16::MIN), Value::from(i16::MAX)),
            Some("int32") => (Value::from(i32::MIN), Value::from(i32::MAX)),
            Some("uint8") => (Value::from(0), Value::from(u8::MAX)),
            Some("uint16") => (Value::from(0), Value::from(u16::MAX)),
            Some("uint32") => (Value::from(0), Value::from(u32::MAX)),
            Some("uint64") => (Value::from(0), Value::from(i64::MAX)),
            // Even target-dependent integers must fit in toml::Value.
            _ => (Value::from(i64::MIN), Value::from(i64::MAX)),
        };
        // Keep tighter field ranges. Use exact JSON integers for the TOML
        // endpoints and compare f64 only when the schema supplied a float.
        let minimum = schema.entry("minimum").or_insert(min);
        if minimum
            .as_f64()
            .is_some_and(|value| value < i64::MIN as f64)
        {
            *minimum = Value::from(i64::MIN);
        }
        let maximum = schema.entry("maximum").or_insert(max);
        let exceeds_toml_maximum = if let Some(value) = maximum.as_u64() {
            value > i64::MAX as u64
        } else if maximum.as_i64().is_none() {
            // i64::MAX rounds up to 2^63 in f64, outside the TOML range.
            maximum
                .as_f64()
                .is_some_and(|value| value >= i64::MAX as f64)
        } else {
            false
        };
        if exceeds_toml_maximum {
            *maximum = Value::from(i64::MAX);
        }
    }

    if let Some(mut default) = schema.remove("default")
        && normalize_toml_default(&mut default)
    {
        schema.insert("default".to_string(), default);
    }

    for key in ["definitions", "properties", "patternProperties", "dependencies"] {
        if let Some(children) = schema.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                normalize_toml_schema(child);
            }
        }
    }
    for key in [
        "additionalItems",
        "additionalProperties",
        "allOf",
        "anyOf",
        "contains",
        "else",
        "if",
        "items",
        "not",
        "oneOf",
        "propertyNames",
        "then",
    ] {
        if let Some(child) = schema.get_mut(key) {
            if let Some(children) = child.as_array_mut() {
                for child in children {
                    normalize_toml_schema(child);
                }
            } else {
                normalize_toml_schema(child);
            }
        }
    }
}

/// Serde serializes absent options as null; the equivalent TOML table omits
/// those keys. A null at the root or in an array has no TOML representation.
fn normalize_toml_default(value: &mut Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(entries) => {
            entries.retain(|_, value| !value.is_null());
            entries.values_mut().all(normalize_toml_default)
        }
        Value::Array(items) => items.iter_mut().all(normalize_toml_default),
        _ => true,
    }
}

/// Render the config schema as pretty-printed JSON.
pub fn config_schema_json() -> anyhow::Result<Vec<u8>> {
    let mut value = serde_json::to_value(config_schema())?;
    normalize_toml_schema(&mut value);
    let value = canonicalize(&value);
    let json = serde_json::to_vec_pretty(&value)?;
    Ok(json)
}

/// Write the config schema fixture to disk.
pub fn write_config_schema(out_path: &Path) -> anyhow::Result<()> {
    let json = config_schema_json()?;
    std::fs::write(out_path, json)?;
    Ok(())
}
