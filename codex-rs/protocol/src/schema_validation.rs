//! Admission limits for untrusted schema documents in KD4.
use std::fmt;
use std::io;
use std::io::Write;

use serde_json::Value;

const MAX_SCHEMA_BYTES: usize = 4 * 1024 * 1024;
const MAX_SCHEMA_NODES: usize = 100_000;
const MAX_SCHEMA_DEPTH: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub enum SchemaInputLimitExceeded {
    Bytes,
    Nodes,
    Depth,
}

impl fmt::Display for SchemaInputLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes => write!(f, "JSON Schema exceeds the {MAX_SCHEMA_BYTES}-byte limit"),
            Self::Nodes => write!(f, "JSON Schema exceeds the {MAX_SCHEMA_NODES}-node limit"),
            Self::Depth => write!(
                f,
                "JSON Schema exceeds the nesting limit of {MAX_SCHEMA_DEPTH}"
            ),
        }
    }
}

impl std::error::Error for SchemaInputLimitExceeded {}

/// Bound the already-parsed document before cloning, meta-validating or compiling it.
/// This is not a transport limit or a deadline for local evaluation.
pub fn check_input_schema(schema: &Value) -> Result<(), SchemaInputLimitExceeded> {
    fn check_nodes(
        value: &Value,
        remaining: &mut usize,
        depth: usize,
    ) -> Result<(), SchemaInputLimitExceeded> {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(SchemaInputLimitExceeded::Depth);
        }
        *remaining = remaining
            .checked_sub(1)
            .ok_or(SchemaInputLimitExceeded::Nodes)?;
        match value {
            Value::Array(items) => {
                for item in items {
                    check_nodes(item, remaining, depth + 1)?;
                }
            }
            Value::Object(items) => {
                for item in items.values() {
                    check_nodes(item, remaining, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    struct Budget(usize);

    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("JSON Schema exceeds byte budget"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut remaining = MAX_SCHEMA_NODES;
    check_nodes(schema, &mut remaining, 1)?;
    // Serialize into a bounded counter so escaped keys/values count without allocating a copy.
    serde_json::to_writer(Budget(MAX_SCHEMA_BYTES), schema)
        .map_err(|_| SchemaInputLimitExceeded::Bytes)
}

/// Untrusted KD4 contracts may reference bundled and local resources, but must
/// not initiate external retrieval even if Cargo enables a resolver elsewhere.
pub struct DenyExternalSchemaRetrieval;

impl jsonschema::Retrieve for DenyExternalSchemaRetrieval {
    fn retrieve(
        &self,
        _uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("external JSON Schema retrieval is disabled for KD4 inputs".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_schema_budget_counts_serialized_bytes_and_escapes() {
        let string = Value::String("a".repeat(MAX_SCHEMA_BYTES - 2));
        assert_eq!(check_input_schema(&string), Ok(()));
        let string = Value::String("a".repeat(MAX_SCHEMA_BYTES - 1));
        assert_eq!(
            check_input_schema(&string),
            Err(SchemaInputLimitExceeded::Bytes)
        );
        let string = Value::String("\n".repeat(MAX_SCHEMA_BYTES / 2));
        assert_eq!(
            check_input_schema(&string),
            Err(SchemaInputLimitExceeded::Bytes)
        );
    }

    #[test]
    fn input_schema_budget_bounds_structure() {
        let array = Value::Array(vec![Value::Null; MAX_SCHEMA_NODES - 1]);
        assert_eq!(check_input_schema(&array), Ok(()));
        let array = Value::Array(vec![Value::Null; MAX_SCHEMA_NODES]);
        assert_eq!(
            check_input_schema(&array),
            Err(SchemaInputLimitExceeded::Nodes)
        );

        let mut value = Value::Null;
        for _ in 1..MAX_SCHEMA_DEPTH {
            value = Value::Array(vec![value]);
        }
        assert_eq!(check_input_schema(&value), Ok(()));
        let value = Value::Array(vec![value]);
        assert_eq!(
            check_input_schema(&value),
            Err(SchemaInputLimitExceeded::Depth)
        );
    }

    #[test]
    fn input_schema_retriever_keeps_embedded_refs_without_external_io() {
        let options = jsonschema::options().with_retriever(DenyExternalSchemaRetrieval);
        let schema = json!({
            "$id": "https://schema.example.test/root",
            "$defs": { "base": { "$id": "definitions", "type": "string" } },
            "$ref": "definitions"
        });
        check_input_schema(&schema).unwrap();
        let validator = options.build(&schema).unwrap();
        assert!(validator.is_valid(&json!("example")));
        assert!(!validator.is_valid(&json!(false)));
        let error = options
            .build(&json!({"$ref": "https://schema.example.test/missing"}))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("external JSON Schema retrieval is disabled")
        );
    }
}
