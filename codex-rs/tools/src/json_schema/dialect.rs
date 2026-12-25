//! Owns the identifier rules of each JSON Schema draft.

use serde_json::Value as JsonValue;

#[derive(Clone, Copy)]
pub(crate) enum SchemaResourceDialect {
    Draft04,
    Draft06Or07,
    Current,
}

impl SchemaResourceDialect {
    pub(super) fn for_uri(self, dialect: Option<&str>) -> Self {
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

    pub(super) fn ignores_ref_siblings(self) -> bool {
        !matches!(self, Self::Current)
    }
}
