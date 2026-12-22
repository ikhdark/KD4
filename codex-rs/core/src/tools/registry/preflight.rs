use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;
use codex_tools::ToolName;
use serde_json::Value;
use std::sync::Arc;
use std::sync::OnceLock;

use super::schema_diagnostics::argument_schema_diagnostic_with_focus;
use super::schema_diagnostics::bounded_preflight_diagnostic;
use super::schema_diagnostics::is_validator_indeterminate;

/// A compiled argument validator plus the schema it was compiled from.
///
/// The schema is retained deliberately. A bare `jsonschema` message names what
/// was wrong ("Additional properties are not allowed ('kind' was unexpected)",
/// "is not valid under any of the schemas listed in the 'oneOf' keyword")
/// without naming what would be right, so a rejected call gives the model
/// nothing to correct towards and the next attempt can repeat the same mistake.
/// Keeping the schema lets the rejection state the accepted shape, which is
/// already known here, instead of spending another turn on a guess.
struct CompiledArgumentValidator {
    validator: Arc<jsonschema::Validator>,
    schema: Value,
}

const SELECTOR_DIAGNOSTIC: &str =
    "native error retains the full schema diagnostic in tool_failure.details.selector_branches.";

pub(crate) fn rejection_message(tool_name: &ToolName, reason: impl std::fmt::Display) -> String {
    format!("tool `{tool_name}` rejected before execution: {reason}")
}

pub(crate) fn schema_compile_error(tool_name: &ToolName, error: impl std::fmt::Display) -> String {
    rejection_message(tool_name, format_args!("argument schema could not be compiled: {error}"))
}

fn compile_code_mode_argument_validator(
    tool_name: &ToolName,
    schema: Option<&Value>,
) -> Result<Option<CompiledArgumentValidator>, String> {
    let Some(schema) = schema else {
        return Ok(None);
    };
    // Same admission limits and compile inputs as before. When this effective
    // schema is exactly a document another owner holds, as an MCP tool's
    // canonical input schema is, that owner's compiled validator is reused;
    // a schema that differs in any way gets its own.
    let contract = codex_protocol::schema_validation::shared_schema_validator(schema)
        .map_err(|error| schema_compile_error(tool_name, error))?;
    let validator = contract.validator().map(Arc::clone).map_err(|error| {
        schema_compile_error(tool_name, bounded_preflight_diagnostic(error.masked()))
    })?;
    Ok(Some(CompiledArgumentValidator {
        validator,
        schema: schema.clone(),
    }))
}

#[derive(Default)]
pub(super) struct CodeModeArgumentPreflight {
    validator: OnceLock<Result<Option<CompiledArgumentValidator>, String>>,
}

impl CodeModeArgumentPreflight {
    pub(super) fn validate(
        &self,
        tool_name: &ToolName,
        schema: Option<&Value>,
        payload: &ToolPayload,
        parsed_function_arguments: Option<&ParsedFunctionArguments>,
        native_compatibility: bool,
    ) -> Result<(), codex_protocol::tool_failure::ToolFailure> {
        use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode, ToolFieldError};
        let reject = |message| ToolFailure::no_effects(ToolFailureCode::InvalidInput, message);
        let ToolPayload::Function { arguments } = payload else {
            return Ok(());
        };
        // Preserve the native decoders' compatibility rules. Consult the
        // advertised validator only to explain an already rejected payload.
        let native_rejection = if native_compatibility && tool_name.namespace.is_none() {
            match tool_name.name.as_str() {
                "exec_command" => Some(crate::tools::handlers::validate_exec_command_arguments(arguments)),
                "read_file" => Some(crate::tools::handlers::validate_read_file_arguments(arguments)),
                _ => None,
            }
        } else {
            None
        };
        let native_rejection = match native_rejection {
            Some(Ok(())) => return Ok(()),
            Some(Err(message)) => Some(message),
            None => None,
        };
        // The schema can only list snapshot selector kinds; name the section
        // selector that replaces a read_file-only one.
        if native_compatibility
            && tool_name.namespace.is_none()
            && tool_name.name == "read_tool_output"
            && let Some(hint) =
                crate::tools::handlers::read_tool_output_file_only_selector_hint(arguments)
        {
            return Err(reject(rejection_message(tool_name, hint)));
        }
        let value = parsed_function_arguments
            .map(ParsedFunctionArguments::checked_value)
            .transpose()
            .map_err(Clone::clone)?
            .ok_or_else(|| {
                match serde_json::from_str::<Value>(arguments) {
                    Err(error) => ToolFailure::json_argument_error(&error),
                    Ok(_) => ToolFailure::no_effects(ToolFailureCode::Failed,
                        "Parsed argument representation is unavailable; inspect the original call receipt."),
                }
            })?;
        if !value.is_object() {
            let mut failure = reject(rejection_message(
                tool_name,
                "$: expected a JSON object for arguments",
            ));
            failure.field_errors.push(ToolFieldError {
                path: String::new(), expected: "a JSON object".into(),
                correction: "Supply named arguments as a JSON object, not an array or scalar.".into(),
            });
            return Err(failure);
        }
        let mut value = std::borrow::Cow::Borrowed(value);
        if native_compatibility && tool_name.namespace.is_none() && tool_name.name == "write_stdin"
            && value.get("yield_time_ms").and_then(Value::as_u64)
                .is_some_and(|ms| ms < crate::unified_exec::MIN_YIELD_TIME_MS)
        {
            floor_short_write_stdin_yield(value.to_mut());
        }

        let validator = self
            .validator
            .get_or_init(|| compile_code_mode_argument_validator(tool_name, schema));
        let validator = validator.as_ref().map_err(|message| {
            ToolFailure::no_effects(ToolFailureCode::Failed, message.clone())
        })?;
        let native_read = native_compatibility && tool_name.namespace.is_none();
        let focus_read_file_selectors = native_read && tool_name.name == "read_file";
        let focus_selectors = focus_read_file_selectors || (native_read && tool_name.name == "read_tool_output");
        let mut tail_selector_errors = None;
        let (diagnostic, focused) = validator
            .as_ref()
            .and_then(|compiled| {
                argument_schema_diagnostic_with_focus(
                    &compiled.validator,
                    &compiled.schema,
                    &value,
                    focus_read_file_selectors,
                    focus_selectors.then_some(&mut tail_selector_errors),
                )
            })
            .map_or((None, None), |(failure, focused)| (Some(failure), focused));
        // An unresolved pattern evaluation proves nothing about the payload.
        // A native decoder's rejection of the same payload does, so it keeps
        // the explanation; selector rewrites apply only to proved violations.
        let diagnostic = match diagnostic {
            Some(failure) if is_validator_indeterminate(&failure) => {
                let mut failure = native_rejection.map(reject).unwrap_or(failure);
                failure.message = rejection_message(tool_name, &failure.message);
                return Err(failure);
            }
            diagnostic => diagnostic,
        };
        match diagnostic.or_else(|| native_rejection.map(reject)) {
            Some(mut failure) => {
                let selector_branches = |failure: &ToolFailure| serde_json::json!({
                    "message": failure.message,
                    "field_errors": failure.field_errors,
                    "details": failure.details,
                });
                // A malformed tail selector is one error on that item, not
                // a separate violation of every mutually exclusive branch.
                if let Some(indices) = tail_selector_errors {
                    let details = selector_branches(&failure);
                    failure.message = format!(
                        "Invalid tail selector. \
                        Use kind=tail with optional integer lines (1..2000) and max_bytes (1..1048576). \
                        In Code Mode, the {SELECTOR_DIAGNOSTIC}"
                    );
                    failure.field_errors = indices
                        .into_iter()
                        .map(|index| ToolFieldError {
                            path: format!("/selectors/{index}"),
                            expected: "tail with only optional bounded lines and max_bytes".into(),
                            correction: format!("Use the advertised {} selector and its required fields.", tool_name.name),
                        })
                        .collect();
                    failure.details = Some(serde_json::json!({"selector_branches": details}));
                } else if focus_read_file_selectors
                    && let Some(path) = misplaced_read_file_encoding(&value)
                {
                    let details = selector_branches(&failure);
                    failure.message = format!(
                        "Bytes selectors do not accept encoding; pass it beside path and selectors. \
                        The {SELECTOR_DIAGNOSTIC}"
                    );
                    failure.field_errors = vec![ToolFieldError {
                        path,
                        expected: "encoding at the top level of read_file arguments".into(),
                        correction: "Move encoding to /encoding; keep kind, start and end inside the bytes selector.".into(),
                    }];
                    failure.details = Some(serde_json::json!({"selector_branches": details}));
                } else if focus_read_file_selectors && misplaced_resume_filter(&value)
                {
                    let details = selector_branches(&failure);
                    failure.message = format!(
                        "For context:resume-state, pass resume_filter beside path, not inside selectors. \
                        The {SELECTOR_DIAGNOSTIC}"
                    );
                    failure.field_errors = vec![ToolFieldError {
                        path: "/selectors/0/resume_filter".into(),
                        expected: "a top-level resume_filter on context:resume-state".into(),
                        correction: "Move the filter to /resume_filter and omit the selector wrapper.".into(),
                    }];
                    failure.details = Some(serde_json::json!({"selector_branches": details}));
                } else if let Some(focused) = focused {
                    let details = selector_branches(&failure);
                    let examples = focused
                        .fields
                        .iter()
                        .take(2)
                        .map(|field| format!("${}: {}", field.path, field.expected))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let guidance = if focus_read_file_selectors && value["path"].as_str()
                        == Some(codex_code_mode::EXEC_REFERENCE_LOCATOR)
                        && value["selectors"].as_array().is_some_and(|selectors| {
                            matches!(selectors.as_slice(), [selector]
                                if selector["kind"].as_str() == Some("section"))
                        })
                    {
                        r#"The workflow index is JSON, not a Markdown section document. For a named workflow use {kind:"json_pointer",pointer:"/workflows/<name>"}."#
                    } else {
                        "Correct the listed JSON Pointer locations."
                    };
                    failure.message = format!(
                        "Invalid {} selector fields for the declared kind: {}. \
                        {guidance} \
                        The {SELECTOR_DIAGNOSTIC}",
                        tool_name.name, bounded_preflight_diagnostic(examples)
                    );
                    failure.field_errors = focused.fields;
                    failure.details = Some(serde_json::json!({
                        "field_errors_complete": focused.complete,
                        "selector_branches": details,
                    }));
                }
                failure.message = rejection_message(tool_name, &failure.message);
                Err(failure)
            }
            None => Ok(()),
        }
    }
}

// The process owner raises a short `write_stdin` wait to its floor, and a
// direct call relies on that. Check the wait the owner will apply, so the same
// call is not refused in a cell. The handler still receives the original
// arguments. Only an unsigned integer qualifies; the native decoder rejects
// every other form.
fn floor_short_write_stdin_yield(value: &mut Value) {
    let floor = crate::unified_exec::MIN_YIELD_TIME_MS;
    if let Some(requested) = value.get_mut("yield_time_ms")
        && requested.as_u64().is_some_and(|ms| ms < floor)
    {
        *requested = floor.into();
    }
}

// Diagnose the relocation only if it is the sole issue in the advertised
// shape and the relocated arguments pass the native parser. Never run them.
fn misplaced_read_file_encoding(value: &Value) -> Option<String> {
    if value.get("encoding").is_some() {
        return None;
    }
    let mut misplaced = None;
    for (index, selector) in value.get("selectors")?.as_array()?.iter().enumerate() {
        if let Some(encoding) = selector.get("encoding") {
            if misplaced.is_some()
                || selector["kind"] != "bytes"
                || !matches!(encoding.as_str(), Some("hex" | "base64"))
            {
                return None;
            }
            misplaced = Some(index);
        }
    }
    let index = misplaced?;
    let mut corrected = value.clone();
    let encoding = corrected["selectors"][index].as_object_mut()?.remove("encoding")?;
    corrected["encoding"] = encoding;
    crate::tools::handlers::validate_read_file_arguments(&corrected.to_string()).ok()?;
    Some(format!("/selectors/{index}/encoding"))
}

// A misplaced inventory filter is not a malformed data projection. Offer a
// relocation only for this unambiguous envelope and a valid filter; keep the
// general diagnostic for unrelated errors, siblings and invalid filters.
fn misplaced_resume_filter(value: &Value) -> bool {
    if value["path"] != crate::session::resume_inventory::LOCATOR
        || value.as_object().is_none_or(|args| args.len() != 2)
    {
        return false;
    }
    let Some([selector]) = value["selectors"].as_array().map(Vec::as_slice) else {
        return false;
    };
    selector["kind"] == "structured"
        && selector.as_object().is_some_and(|fields| fields.len() == 2)
        && selector.get("resume_filter").is_some_and(|filter| {
            use serde::Deserialize;
            crate::session::resume_inventory::ResumeInventoryFilter::deserialize(filter)
                .is_ok_and(|filter| filter.validate().is_ok())
        })
}
