use std::path::PathBuf;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

pub fn deserialize_empty_path_as_none<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
where
    D: Deserializer<'de>,
{
    let path = Option::<PathBuf>::deserialize(deserializer)?;
    Ok(path.filter(|path| !path.as_os_str().is_empty()))
}

pub fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    serde_with::rust::double_option::deserialize(deserializer)
}

pub fn serialize_double_option<T, S>(
    value: &Option<Option<T>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: Serializer,
{
    serde_with::rust::double_option::serialize(value, serializer)
}

// Preserve a required nullable output field while accepting older peers that omit it.
pub fn nullable_string_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    generator.subschema_for::<Option<String>>()
}

/// Refine a shared payload schema at a lifecycle-specific use site without
/// changing the schema used for start events, history, or other snapshots.
pub(super) fn schema_excluding_fields<T: schemars::JsonSchema>(
    generator: &mut schemars::r#gen::SchemaGenerator,
    fields: &[(&str, &str)],
) -> schemars::schema::Schema {
    use schemars::schema::{ObjectValidation, SchemaObject, SubschemaValidation};

    let excluded = SchemaObject {
        object: Some(Box::new(ObjectValidation {
            required: fields.iter().map(|(name, _)| (*name).to_owned()).collect(),
            properties: fields
                .iter()
                .map(|(name, value)| {
                    (
                        (*name).to_owned(),
                        SchemaObject {
                            const_value: Some(serde_json::Value::String((*value).to_owned())),
                            ..Default::default()
                        }
                        .into(),
                    )
                })
                .collect(),
            ..Default::default()
        })),
        ..Default::default()
    };
    SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            all_of: Some(vec![generator.subschema_for::<T>()]),
            not: Some(Box::new(excluded.into())),
            ..Default::default()
        })),
        ..Default::default()
    }
    .into()
}
