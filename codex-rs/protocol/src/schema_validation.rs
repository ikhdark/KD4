//! Admission limits for untrusted schema documents in KD4.
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::hash::Hasher;
use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::Weak;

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

/// One compiled validator for one exact admitted schema document.
///
/// Owners holding the same serialized document, member order and number
/// lexemes included, share one instance while any of them is alive, so that
/// document is compiled at most once per live contract. The compile inputs are
/// fixed: draft detection from the document and [`DenyExternalSchemaRetrieval`].
/// Whether a contract is still current is its owner's question, not this one's.
pub struct SharedSchemaValidator {
    schema: Value,
    compiled: OnceLock<Result<Arc<jsonschema::Validator>, jsonschema::ValidationError<'static>>>,
}

impl SharedSchemaValidator {
    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// The compilation result once some owner has produced it. Never compiles
    /// and never waits.
    pub fn compiled(
        &self,
    ) -> Option<Result<&Arc<jsonschema::Validator>, &jsonschema::ValidationError<'static>>> {
        self.compiled.get().map(Result::as_ref)
    }

    /// Compile on first use. This is synchronous CPU work and concurrent
    /// callers wait for the one compilation, so async callers run it on a
    /// blocking thread.
    pub fn validator(
        &self,
    ) -> Result<&Arc<jsonschema::Validator>, &jsonschema::ValidationError<'static>> {
        self.compiled
            .get_or_init(|| {
                jsonschema::options()
                    .with_retriever(DenyExternalSchemaRetrieval)
                    .build(&self.schema)
                    .map(Arc::new)
            })
            .as_ref()
    }
}

#[derive(Default)]
struct SharedSchemaValidators {
    by_digest: HashMap<u64, Vec<Weak<SharedSchemaValidator>>>,
    /// Entries the last sweep left; the next sweep runs once the map doubles.
    len_after_sweep: usize,
}

/// Admit `schema` under the limits of [`check_input_schema`], then return the
/// contract shared by every owner of that exact document. Nothing is compiled
/// here. The digest only selects candidates; a contract is shared after an
/// exact comparison of the two documents.
pub fn shared_schema_validator(
    schema: &Value,
) -> Result<Arc<SharedSchemaValidator>, SchemaInputLimitExceeded> {
    struct Digest<H>(H);

    impl<H: Hasher> Write for Digest<H> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // `Value` equality ignores member order, which can change the order of
    // reported errors; one contract serves one serialized document only.
    fn same_document(left: &Value, right: &Value) -> bool {
        match (left, right) {
            (Value::Object(left), Value::Object(right)) => {
                left.len() == right.len()
                    && left.iter().zip(right).all(|((left_key, left), (right_key, right))| {
                        left_key == right_key && same_document(left, right)
                    })
            }
            (Value::Array(left), Value::Array(right)) => {
                left.len() == right.len()
                    && left.iter().zip(right).all(|(left, right)| same_document(left, right))
            }
            (Value::Object(_) | Value::Array(_), _) | (_, Value::Object(_) | Value::Array(_)) => {
                false
            }
            _ => left == right,
        }
    }

    fn live_contract(
        contracts: &mut SharedSchemaValidators,
        digest: u64,
        schema: &Value,
        retired: &mut Vec<Arc<SharedSchemaValidator>>,
    ) -> Option<Arc<SharedSchemaValidator>> {
        let candidates = contracts.by_digest.get_mut(&digest)?;
        let mut found = None;
        candidates.retain(|candidate| {
            let Some(candidate) = candidate.upgrade() else {
                return false;
            };
            if found.is_none() && same_document(&candidate.schema, schema) {
                found = Some(candidate);
            } else {
                // Another owner may release it meanwhile; drop it after the lock.
                retired.push(candidate);
            }
            true
        });
        if candidates.is_empty() {
            contracts.by_digest.remove(&digest);
        }
        found
    }

    static CONTRACTS: OnceLock<(RandomState, Mutex<SharedSchemaValidators>)> = OnceLock::new();

    check_input_schema(schema)?;
    let (hasher, contracts) = CONTRACTS.get_or_init(Default::default);
    let mut digest = Digest(hasher.build_hasher());
    // The document serialized a moment ago for admission; an error here could
    // only shorten the digest, never make two different documents compare equal.
    serde_json::to_writer(&mut digest, schema).ok();
    let digest = digest.0.finish();

    let mut retired = Vec::new();
    let found = live_contract(
        &mut contracts.lock().unwrap_or_else(PoisonError::into_inner),
        digest,
        schema,
        &mut retired,
    );
    retired.clear();
    if let Some(contract) = found {
        return Ok(contract);
    }

    // Copy the document outside the lock, then let a concurrent first owner win.
    let contract = Arc::new(SharedSchemaValidator {
        schema: schema.clone(),
        compiled: OnceLock::new(),
    });
    let contract = {
        let mut contracts = contracts.lock().unwrap_or_else(PoisonError::into_inner);
        match live_contract(&mut contracts, digest, schema, &mut retired) {
            Some(existing) => existing,
            None => {
                // A document nobody asks for again leaves its dead entry here,
                // and only this sweep removes it. Each contract was already
                // dropped by its last owner, so this frees no document or validator.
                if contracts.by_digest.len() > contracts.len_after_sweep.saturating_mul(2).max(64) {
                    contracts.by_digest.retain(|_, candidates| {
                        candidates.retain(|candidate| candidate.strong_count() > 0);
                        !candidates.is_empty()
                    });
                    contracts.len_after_sweep = contracts.by_digest.len();
                }
                contracts.by_digest.entry(digest).or_default().push(Arc::downgrade(&contract));
                contract
            }
        }
    };
    drop(retired);
    Ok(contract)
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
