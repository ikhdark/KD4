use std::path::PathBuf;

use schemars::schema::InstanceType;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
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

pub(super) fn typed_schema(kind: InstanceType) -> SchemaObject {
    SchemaObject {
        instance_type: Some(kind.into()),
        ..Default::default()
    }
}

pub(super) fn constant_schema(value: impl Into<serde_json::Value>) -> Schema {
    SchemaObject {
        const_value: Some(value.into()),
        ..Default::default()
    }
    .into()
}

/// Constrain a property without requiring it to be present.
pub(super) fn property_if_present(name: &str, predicate: impl Into<Schema>) -> SchemaObject {
    let mut schema = SchemaObject::default();
    schema.object().properties.insert(name.to_owned(), predicate.into());
    schema
}

pub(super) fn required_property(name: &str, predicate: impl Into<Schema>) -> SchemaObject {
    let mut schema = property_if_present(name, predicate);
    schema.object().required.insert(name.to_owned());
    schema
}

pub(super) fn negated_schema(schema: Schema) -> Schema {
    let mut negated = SchemaObject::default();
    negated.subschemas().not = Some(Box::new(schema));
    negated.into()
}

/// Match a supplied Option value: neither omission nor an explicit null.
pub(super) fn non_null_property(name: &str) -> Schema {
    required_property(name, negated_schema(typed_schema(InstanceType::Null).into())).into()
}

/// Refine a shared payload schema at a lifecycle-specific use site without
/// changing the schema used for start events, history, or other snapshots.
pub(super) fn schema_excluding_fields<T: schemars::JsonSchema>(
    generator: &mut schemars::r#gen::SchemaGenerator,
    fields: &[(&str, &str)],
) -> schemars::schema::Schema {
    use schemars::schema::{ObjectValidation, SubschemaValidation};

    let excluded = SchemaObject {
        object: Some(Box::new(ObjectValidation {
            required: fields.iter().map(|(name, _)| (*name).to_owned()).collect(),
            properties: fields
                .iter()
                .map(|(name, value)| ((*name).to_owned(), constant_schema(*value)))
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
