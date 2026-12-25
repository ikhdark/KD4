//! Owns accepting null in addition to an existing schema.

use super::AdditionalProperties;
use super::JsonSchema;
use super::JsonSchemaPrimitiveType;
use super::JsonSchemaType;
use super::dialect::SchemaResourceDialect;
use super::references::local_schema_pointer;

impl JsonSchema {
    /// Accept explicit JSON null as well as the original schema. The enclosing
    /// object's required set still controls whether omission is allowed.
    pub fn allow_null(mut self) -> Self {
        // Plain typed shapes keep properties/items at the original schema
        // path, including focused Code Mode selector contracts.
        if self.enum_values.is_none()
            && self.any_of.is_none()
            && self.one_of.is_none()
            && self.all_of.is_none()
            && !self.contains_reference()
            && let Some(JsonSchemaType::Single(kind)) = self.schema_type.as_ref()
        {
            let kind = *kind;
            if kind != JsonSchemaPrimitiveType::Null {
                self.schema_type = Some(JsonSchemaType::Multiple(vec![
                    kind,
                    JsonSchemaPrimitiveType::Null,
                ]));
            }
            return self;
        }
        let description = self.description.take();
        let schema_dialect = self.schema_dialect.take();
        // The original branch, not the nullable wrapper, remains the target
        // of recursive references. Explicit resource IDs stay with their schema.
        let dialect = SchemaResourceDialect::Current.for_uri(schema_dialect.as_deref());
        self.relocate_local_references(dialect);
        Self {
            schema_dialect,
            ..Self::any_of(vec![self, Self::null(None)], description)
        }
    }

    fn contains_reference(&self) -> bool {
        self.schema_ref.is_some() || self.children().any(Self::contains_reference)
    }

    pub(super) fn children(&self) -> impl Iterator<Item = &Self> {
        [
            self.properties.as_ref(),
            self.defs.as_ref(),
            self.definitions.as_ref(),
        ]
        .into_iter()
        .flatten()
        .flat_map(|entries| entries.values())
        .chain(self.items.as_deref())
        .chain(self.additional_properties.iter().filter_map(|additional| {
            match additional {
                AdditionalProperties::Schema(schema) => Some(schema.as_ref()),
                AdditionalProperties::Boolean(_) => None,
            }
        }))
        .chain(
            [self.any_of.as_ref(), self.one_of.as_ref(), self.all_of.as_ref()]
                .into_iter()
                .flatten()
                .flatten(),
        )
    }

    fn relocate_local_references(&mut self, inherited: SchemaResourceDialect) {
        let dialect = inherited.for_uri(self.schema_dialect.as_deref());
        if !(dialect.ignores_ref_siblings() && self.schema_ref.is_some())
            && self
                .schema_id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && !id.starts_with('#'))
        {
            return;
        }
        if let Some(reference) = &mut self.schema_ref
            && local_schema_pointer(reference).is_some()
        {
            let fragment = reference.strip_prefix('#').unwrap_or(reference);
            *reference = format!("#/anyOf/0{fragment}");
        }
        for child in [&mut self.properties, &mut self.defs, &mut self.definitions]
            .into_iter()
            .flatten()
            .flat_map(|entries| entries.values_mut())
        {
            child.relocate_local_references(dialect);
        }
        if let Some(child) = &mut self.items {
            child.relocate_local_references(dialect);
        }
        if let Some(AdditionalProperties::Schema(child)) = &mut self.additional_properties {
            child.relocate_local_references(dialect);
        }
        for child in [&mut self.any_of, &mut self.one_of, &mut self.all_of]
            .into_iter()
            .flatten()
            .flatten()
        {
            child.relocate_local_references(dialect);
        }
    }
}
