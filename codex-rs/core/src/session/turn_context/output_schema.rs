use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::schema_validation::DenyExternalSchemaRetrieval;
use codex_protocol::schema_validation::check_input_schema;
use serde_json::Value;

use super::TurnContext;

const FINAL_JSON_REQUIRED: &str = "A completed final JSON response is required.";
const CORRECT_OUTPUT_OR_SCHEMA: &str =
    "Continue the conversation with corrected output or a revised explicit schema; completed tool effects were not replayed.";

/// Locally compiled once at admission, shared by delivery and final acceptance.
#[derive(Debug)]
pub(crate) struct PreparedOutputSchema {
    original: Value,
    request: Arc<crate::client_common::RequestOutputSchema>,
    validator: jsonschema::Validator,
}

impl PartialEq for PreparedOutputSchema {
    fn eq(&self, other: &Self) -> bool {
        self.original == other.original
    }
}

impl PreparedOutputSchema {
    pub(crate) fn prepare(original: Value) -> Result<Arc<Self>, String> {
        check_input_schema(&original).map_err(|error| format!("Invalid output schema: {error}"))?;
        let validator = jsonschema::options()
            .with_retriever(DenyExternalSchemaRetrieval)
            .build(&original)
            .map_err(|error| {
                format!(
                    "Invalid output schema at {} ({} at {}): {error}",
                    error.instance_path(),
                    error.kind().keyword(),
                    error.schema_path(),
                )
            })?;
        let request = Arc::new(crate::client_common::RequestOutputSchema::new(original.clone()));
        Ok(Arc::new(Self {
            original,
            request,
            validator,
        }))
    }

    pub(crate) fn request_schema(&self) -> &Arc<crate::client_common::RequestOutputSchema> {
        &self.request
    }

    pub(crate) fn validate_text(&self, text: Option<&str>) -> Result<(), Value> {
        let text = text.ok_or_else(|| {
            serde_json::json!({
                "category": "missing_output",
                "instance_pointer": "",
                "message": FINAL_JSON_REQUIRED,
            })
        })?;
        // Parse exactly the proposed JSON: no fence stripping, defaults, type
        // conversion or mutation of the response that will be accepted.
        let value: Value = serde_json::from_str(text).map_err(|error| {
            serde_json::json!({
                "category": "invalid_json",
                "instance_pointer": "",
                "line": error.line(),
                "column": error.column(),
                "message": error.to_string(),
            })
        })?;
        const MAX_ERRORS: usize = 8;
        const MAX_DETAILS_BYTES: usize = 4 * 1024;
        fn bounded(value: &str, max: usize) -> &str {
            &value[..value.floor_char_boundary(max.min(value.len()))]
        }
        struct BoundedMessage(String);
        impl std::fmt::Write for BoundedMessage {
            fn write_str(&mut self, value: &str) -> std::fmt::Result {
                let room = 384usize.saturating_sub(self.0.len());
                let prefix = bounded(value, room);
                self.0.push_str(prefix);
                if prefix.len() == value.len() { Ok(()) } else { Err(std::fmt::Error) }
            }
        }
        let mut errors = Vec::new();
        let mut charge = 0;
        let mut omitted = false;
        let collection_started = std::time::Instant::now();
        let collected = self.validator.iter_errors(&value);
        // The vendor materializes every error before returning this iterator;
        // MAX_ERRORS bounds the report, not that work. Make it observable.
        let materialized = collected.size_hint().0;
        if materialized > MAX_ERRORS {
            tracing::event!(
                target: "codex_core::session::turn_context", tracing::Level::INFO, {
                event.name = "codex.schema_validation.errors_materialized",
                site = "final_output",
                materialized,
                shown_limit = MAX_ERRORS,
                elapsed_us = u64::try_from(collection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            });
        }
        for error in collected {
            if errors.len() == MAX_ERRORS {
                omitted = true;
                break;
            }
            let pointer = error.instance_path().as_str();
            let child_pointer = |name: &str| {
                format!("{}/{}", bounded(pointer, 128), bounded(name, 64).replace('~', "~0").replace('/', "~1"))
            };
            let field_pointers = match error.kind() {
                jsonschema::error::ValidationErrorKind::Required { property } => {
                    property.as_str().map(child_pointer).into_iter().collect::<Vec<_>>()
                }
                jsonschema::error::ValidationErrorKind::AdditionalProperties { unexpected } => {
                    omitted |= unexpected.len() > 4;
                    unexpected.iter().take(4).map(|name| child_pointer(name)).collect()
                }
                _ => vec![bounded(pointer, 128).to_string()],
            };
            let mut message = BoundedMessage(String::new());
            omitted |= std::fmt::write(&mut message, format_args!("{error}")).is_err();
            let detail = serde_json::json!({
                "instance_pointer": bounded(pointer, 128),
                "field_pointers": field_pointers,
                "schema_pointer": bounded(error.schema_path().as_str(), 128),
                "constraint": error.kind().keyword(),
                "message": message.0,
            });
            let bytes = detail.to_string().len() + 1;
            if charge + bytes > MAX_DETAILS_BYTES {
                omitted = true;
                break;
            }
            charge += bytes;
            errors.push(detail);
        }
        if errors.is_empty() && !omitted {
            Ok(())
        } else {
            Err(serde_json::json!({
                "category": "schema_mismatch",
                "instance_pointer": errors.first().and_then(|error| error.get("instance_pointer")),
                "errors": errors,
                "details_omitted": omitted,
            }))
        }
    }

    pub(crate) fn is_valid_text(&self, text: &str) -> bool {
        serde_json::from_str(text).is_ok_and(|value: Value| self.validator.is_valid(&value))

    }
}

const MAX_REPAIRS: u8 = 3;

/// Repairs of the final answer of one turn, including regular-task reentry. Context refreshes,
/// hooks and compaction cannot replenish this delivery-only budget.
#[derive(Default)]
struct FinalResponseRepair(std::sync::Mutex<RepairProgress>);

#[derive(Clone, Copy, Default)]
struct RepairProgress {
    attempts: u8,
    /// What was wrong with the answer before the last one.
    defects: usize,
}

/// More means further from a valid answer. No answer at all is the furthest.
fn defects(validation: &Value) -> usize {
    match validation["category"].as_str() {
        Some("schema_mismatch") => {
            let errors = validation["errors"].as_array().map_or(0, Vec::len);
            errors + if validation["details_omitted"] == true { 1_000 } else { 0 }
        }
        Some("invalid_json") => 10_000,
        _ => 100_000,
    }
}

impl TurnContext {
    /// The first repair is always granted, another one only while the answers get better.
    pub(crate) fn claim_final_response_repair(&self, validation: &Value) -> bool {
        let repair = self.extension_data.get_or_init(FinalResponseRepair::default);
        let mut progress = repair.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let defects = defects(validation);
        if progress.attempts >= MAX_REPAIRS || progress.attempts > 0 && defects >= progress.defects {
            return false;
        }
        *progress = RepairProgress { attempts: progress.attempts + 1, defects };
        true
    }
    pub(crate) fn final_response_validation_error(&self, validation: Value) -> CodexErr {
        let attempts = self.extension_data.get::<FinalResponseRepair>()
            .map_or(0, |repair| repair.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).attempts);
        CodexErr::FinalResponseValidation(serde_json::json!({
            "category": if attempts > 0 { "repair_exhausted" } else { "repair_unavailable" },
            "repair_policy": { "max_attempts": MAX_REPAIRS, "attempts": attempts },
            "validation": validation,
            "recoverable": true,
            "recovery": CORRECT_OUTPUT_OR_SCHEMA,
        }))
    }
}
