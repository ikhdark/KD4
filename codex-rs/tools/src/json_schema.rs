use serde::Deserialize;
use serde::Serialize;
use serde_json::Number;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

mod input;
mod mcp_projection;
mod references;

pub(crate) use input::parse_owned_tool_input_schema;
pub use input::parse_tool_input_schema;
pub use input::parse_tool_input_schema_without_compaction;
pub(crate) use mcp_projection::parse_mcp_input_schema;
pub(crate) use references::local_schema_pointer;

const DEFINITION_TABLE_KEYS: [&str; 2] = ["$defs", "definitions"];
const SCHEMA_CHILD_KEYS: [&str; 4] = ["items", "anyOf", "oneOf", "allOf"];
const COMPOSITION_SCHEMA_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];
const UNSUPPORTED_ASSERTION_KEYS: &[&str] = &[
    "not",
    "if",
    "then",
    "else",
    "prefixItems",
    "additionalItems",
    "contains",
    "minContains",
    "maxContains",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedItems",
    "unevaluatedProperties",
    "$dynamicRef",
    "$recursiveRef",
    "$dynamicAnchor",
    "$recursiveAnchor",
];

/// Primitive JSON Schema type names we support in tool definitions.
///
/// This mirrors the OpenAI Structured Outputs subset for JSON Schema `type`:
/// string, number, boolean, integer, object, array, and null.
/// Keywords such as `enum`, `const`, `anyOf`, `oneOf`, and `allOf` are modeled
/// separately.
/// See <https://developers.openai.com/api/docs/guides/structured-outputs#supported-schemas>.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JsonSchemaPrimitiveType {
    String,
    Number,
    Boolean,
    Integer,
    Object,
    Array,
    Null,
}

/// JSON Schema `type` supports either a single type name or a union of names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum JsonSchemaType {
    Single(JsonSchemaPrimitiveType),
    Multiple(Vec<JsonSchemaPrimitiveType>),
}

/// Generic JSON-Schema subset needed for our tool definitions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct JsonSchema {
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema_dialect: Option<String>,
    #[serde(rename = "$id", skip_serializing_if = "Option::is_none")]
    pub schema_id: Option<String>,
    #[serde(rename = "id", skip_serializing_if = "Option::is_none")]
    pub legacy_schema_id: Option<String>,
    #[serde(rename = "$anchor", skip_serializing_if = "Option::is_none")]
    pub schema_anchor: Option<String>,
    #[serde(rename = "$ref", skip_serializing_if = "Option::is_none")]
    pub schema_ref: Option<String>,
    #[serde(
        rename = "type",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_schema_type"
    )]
    pub schema_type: Option<JsonSchemaType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Annotation only; the harness does not apply defaults to omitted arguments.
    #[serde(
        default,
        deserialize_with = "deserialize_default_annotation",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_canonical_literal"
    )]
    pub default: Option<JsonValue>,
    /// Responses-only marker for reviewed encrypted tool parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(
        rename = "enum",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_canonical_literal"
    )]
    pub enum_values: Option<Vec<JsonValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(rename = "minLength", skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u64>,
    #[serde(rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<Number>,
    #[serde(rename = "exclusiveMinimum", skip_serializing_if = "Option::is_none")]
    pub exclusive_minimum: Option<Number>,
    #[serde(rename = "exclusiveMaximum", skip_serializing_if = "Option::is_none")]
    pub exclusive_maximum: Option<Number>,
    #[serde(rename = "multipleOf", skip_serializing_if = "Option::is_none")]
    pub multiple_of: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<JsonSchema>>,
    #[serde(rename = "minItems", skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u64>,
    #[serde(rename = "maxItems", skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<BTreeMap<String, JsonSchema>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_required"
    )]
    pub required: Option<Vec<String>>,
    #[serde(
        rename = "additionalProperties",
        skip_serializing_if = "Option::is_none"
    )]
    pub additional_properties: Option<AdditionalProperties>,
    #[serde(rename = "anyOf", skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "oneOf", skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "allOf", skip_serializing_if = "Option::is_none")]
    pub all_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "$defs", skip_serializing_if = "Option::is_none")]
    pub defs: Option<BTreeMap<String, JsonSchema>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definitions: Option<BTreeMap<String, JsonSchema>>,
}

fn deserialize_default_annotation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<JsonValue>, D::Error> {
    JsonValue::deserialize(deserializer).map(Some)
}

pub(crate) fn canonical_json(mut value: JsonValue) -> JsonValue {
    value.sort_all_objects();
    value
}

fn serialize_canonical_literal<T: Serialize, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    canonical_json(serde_json::to_value(value).map_err(serde::ser::Error::custom)?)
        .serialize(serializer)
}

fn serialize_required<S: serde::Serializer>(
    value: &Option<Vec<String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = value.clone();
    if let Some(values) = &mut value
        && values.iter().collect::<BTreeSet<_>>().len() == values.len()
    {
        values.sort();
    }
    value.serialize(serializer)
}

fn serialize_schema_type<S: serde::Serializer>(
    value: &Option<JsonSchemaType>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(value).map_err(serde::ser::Error::custom)?;
    normalize_set_keyword(&mut value, true);
    value.serialize(serializer)
}

fn normalize_set_keyword(value: &mut JsonValue, is_type: bool) {
    if let JsonValue::Array(values) = value {
        let valid = !is_type || !values.is_empty();
        let names = values
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<BTreeSet<_>>();
        if valid
            && names.len() == values.len()
            && (!is_type
                || names
                    .iter()
                    .all(|name| schema_type_from_str(name).is_some()))
        {
            if is_type && values.len() == 1 {
                // A one-element type union asserts exactly the scalar type.
                if let Some(single) = values.pop() {
                    *value = single;
                }
            } else {
                values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
    }
}

/// Normalize schema keywords only at schema positions. Literal arrays and
/// composition branch order remain authoritative.
pub(crate) fn canonical_schema(mut value: JsonValue) -> JsonValue {
    normalize_schema_keywords(&mut value);
    // Sort the complete tree once instead of rebuilding every subtree at each ancestor.
    canonical_json(value)
}

fn normalize_schema_keywords(value: &mut JsonValue) {
    if let JsonValue::Object(map) = value {
        for keyword in ["required", "type"] {
            if let Some(value) = map.get_mut(keyword) {
                normalize_set_keyword(value, keyword == "type");
            }
        }
        // Property dependencies are sets of required names, not ordered
        // declarations. Legacy dependencies can also contain full subschemas.
        if let Some(JsonValue::Object(entries)) = map.get_mut("dependentRequired") {
            for names in entries.values_mut() {
                normalize_set_keyword(names, /*is_type*/ false);
            }
        }
        if let Some(JsonValue::Object(entries)) = map.get_mut("dependencies") {
            for dependency in entries.values_mut() {
                match dependency {
                    JsonValue::Array(_) => normalize_set_keyword(dependency, /*is_type*/ false),
                    JsonValue::Object(_) => {
                        normalize_schema_keywords(dependency);
                    }
                    _ => {}
                }
            }
        }
        for keyword in [
            "properties",
            "patternProperties",
            "$defs",
            "definitions",
            "dependentSchemas",
        ] {
            if let Some(JsonValue::Object(children)) = map.get_mut(keyword) {
                for child in children.values_mut() {
                    normalize_schema_keywords(child);
                }
            }
        }
        for keyword in [
            "items",
            "prefixItems",
            "additionalProperties",
            "additionalItems",
            "anyOf",
            "oneOf",
            "allOf",
            "not",
            "if",
            "then",
            "else",
            "contains",
            "propertyNames",
            "unevaluatedProperties",
            "unevaluatedItems",
        ] {
            if let Some(child) = map.get_mut(keyword) {
                if let JsonValue::Array(children) = child {
                    for child in children {
                        normalize_schema_keywords(child);
                    }
                } else {
                    normalize_schema_keywords(child);
                }
            }
        }
    }
}

impl JsonSchema {
    /// Construct a scalar/object/array schema with a single JSON Schema type.
    fn typed(schema_type: JsonSchemaPrimitiveType, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(schema_type)),
            description,
            ..Default::default()
        }
    }

    pub fn any_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            any_of: Some(variants),
            ..Default::default()
        }
    }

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

    fn children(&self) -> impl Iterator<Item = &Self> {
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

    pub fn one_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            one_of: Some(variants),
            ..Default::default()
        }
    }

    pub fn all_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            all_of: Some(variants),
            ..Default::default()
        }
    }

    pub fn boolean(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Boolean, description)
    }

    pub fn string(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::String, description)
    }

    pub fn with_encrypted(mut self) -> Self {
        self.encrypted = Some(true);
        self
    }

    pub fn number(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Number, description)
    }

    pub fn integer(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Integer, description)
    }

    pub fn null(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Null, description)
    }

    pub fn string_enum(values: Vec<JsonValue>, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::String)),
            description,
            enum_values: Some(values),
            ..Default::default()
        }
    }

    pub fn array(items: JsonSchema, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Array)),
            description,
            items: Some(Box::new(items)),
            ..Default::default()
        }
    }

    pub fn object(
        properties: BTreeMap<String, JsonSchema>,
        required: Option<Vec<String>>,
        additional_properties: Option<AdditionalProperties>,
    ) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object)),
            properties: Some(properties),
            required,
            additional_properties,
            ..Default::default()
        }
    }
}

/// Whether additional properties are allowed, and if so, any required schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AdditionalProperties {
    Boolean(bool),
    Schema(Box<JsonSchema>),
}

impl From<bool> for AdditionalProperties {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<JsonSchema> for AdditionalProperties {
    fn from(value: JsonSchema) -> Self {
        Self::Schema(Box::new(value))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefinitionTraversal {
    Include,
    Skip,
}

fn for_each_schema_child(
    map: &serde_json::Map<String, JsonValue>,
    definition_traversal: DefinitionTraversal,
    visitor: &mut impl FnMut(&JsonValue),
) {
    if let Some(properties) = map.get("properties")
        && let Some(properties_map) = properties.as_object()
    {
        for value in properties_map.values() {
            visitor(value);
        }
    }

    for key in SCHEMA_CHILD_KEYS {
        if let Some(value) = map.get(key) {
            visitor(value);
        }
    }

    if let Some(additional_properties) = map.get("additionalProperties")
        && !matches!(additional_properties, JsonValue::Bool(_))
    {
        visitor(additional_properties);
    }

    if definition_traversal == DefinitionTraversal::Include {
        for key in DEFINITION_TABLE_KEYS {
            if let Some(definitions) = map.get(key)
                && let Some(definitions_map) = definitions.as_object()
            {
                for value in definitions_map.values() {
                    visitor(value);
                }
            }
        }
    }
}

const CARDINALITY_KEYS: [&str; 4] = ["minLength", "maxLength", "minItems", "maxItems"];

fn exact_u64_cardinality(number: &Number) -> Option<u64> {
    if let Some(value) = number.as_u64() {
        return Some(value);
    }
    // Keep the decimal spelling (serde_json arbitrary_precision). A float
    // conversion could round a fraction up to an integer, narrowing the schema.
    let text = number.to_string();
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((&text, "0"));
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{integer}{fraction}");
    let significant = digits.trim_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    if negative {
        return None;
    }
    let trailing = i64::try_from(digits.len() - digits.trim_end_matches('0').len()).ok()?;
    let fractional = i64::try_from(fraction.len()).ok()?;
    let zeroes = exponent.parse::<i64>().ok()?.checked_add(trailing)?.checked_sub(fractional)?;
    let zeroes = u32::try_from(zeroes).ok()?;
    significant.parse::<u64>().ok()?.checked_mul(10_u64.checked_pow(zeroes)?)
}

#[derive(Clone, Copy)]
pub(crate) enum SchemaResourceDialect {
    Draft04,
    Draft06Or07,
    Current,
}

impl SchemaResourceDialect {
    fn for_uri(self, dialect: Option<&str>) -> Self {
        let Some(dialect) = dialect else {
            return self;
        };
        let dialect = dialect.trim_end_matches('#');
        match dialect
            .strip_prefix("http://")
            .or_else(|| dialect.strip_prefix("https://"))
        {
            Some("json-schema.org/draft-04/schema") => Self::Draft04,
            Some("json-schema.org/draft-06/schema" | "json-schema.org/draft-07/schema") => {
                Self::Draft06Or07
            }
            _ => Self::Current,
        }
    }

    pub(crate) fn for_schema(self, schema: &serde_json::Map<String, JsonValue>) -> Self {
        self.for_uri(schema.get("$schema").and_then(JsonValue::as_str))
    }

    pub(crate) fn id_key(self) -> &'static str {
        match self {
            Self::Draft04 => "id",
            Self::Draft06Or07 | Self::Current => "$id",
        }
    }

    pub(crate) fn ignores_id(self, schema: &serde_json::Map<String, JsonValue>) -> bool {
        self.ignores_ref_siblings() && schema.contains_key("$ref")
    }

    fn ignores_ref_siblings(self) -> bool {
        !matches!(self, Self::Current)
    }
}

fn schema_type_from_str(schema_type: &str) -> Option<JsonSchemaPrimitiveType> {
    match schema_type {
        "string" => Some(JsonSchemaPrimitiveType::String),
        "number" => Some(JsonSchemaPrimitiveType::Number),
        "boolean" => Some(JsonSchemaPrimitiveType::Boolean),
        "integer" => Some(JsonSchemaPrimitiveType::Integer),
        "object" => Some(JsonSchemaPrimitiveType::Object),
        "array" => Some(JsonSchemaPrimitiveType::Array),
        "null" => Some(JsonSchemaPrimitiveType::Null),
        _ => None,
    }
}
