//! Owns the JSON Schema fragments that hand-written wire schemas combine.

use schemars::schema::InstanceType;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;

// Preserve a required nullable output field while accepting older peers that omit it.
pub fn nullable_string_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    generator.subschema_for::<Option<String>>()
}

pub(in crate::protocol) fn typed_schema(kind: InstanceType) -> SchemaObject {
    SchemaObject {
        instance_type: Some(kind.into()),
        ..Default::default()
    }
}

pub(in crate::protocol) fn constant_schema(value: impl Into<serde_json::Value>) -> Schema {
    SchemaObject {
        const_value: Some(value.into()),
        ..Default::default()
    }
    .into()
}

/// Constrain a property without requiring it to be present.
pub(in crate::protocol) fn property_if_present(name: &str, predicate: impl Into<Schema>) -> SchemaObject {
    let mut schema = SchemaObject::default();
    schema.object().properties.insert(name.to_owned(), predicate.into());
    schema
}

pub(in crate::protocol) fn required_property(name: &str, predicate: impl Into<Schema>) -> SchemaObject {
    let mut schema = property_if_present(name, predicate);
    schema.object().required.insert(name.to_owned());
    schema
}

pub(in crate::protocol) fn negated_schema(schema: Schema) -> Schema {
    let mut negated = SchemaObject::default();
    negated.subschemas().not = Some(Box::new(schema));
    negated.into()
}

/// Match a supplied Option value: neither omission nor an explicit null.
pub(in crate::protocol) fn non_null_property(name: &str) -> Schema {
    required_property(name, negated_schema(typed_schema(InstanceType::Null).into())).into()
}

/// Refine a shared payload schema at a lifecycle-specific use site without
/// changing the schema used for start events, history, or other snapshots.
pub(in crate::protocol) fn schema_excluding_fields<T: schemars::JsonSchema>(
    generator: &mut schemars::r#gen::SchemaGenerator,
    fields: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) -> schemars::schema::Schema {
    use schemars::schema::SubschemaValidation;

    let mut excluded = SchemaObject::default();
    let object = excluded.object();
    for (name, value) in fields {
        object.required.insert(name.to_owned());
        object.properties.insert(name.to_owned(), constant_schema(value));
    }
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
