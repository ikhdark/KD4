//! Owns which read_tool_output arguments are accepted with their defaults.

use serde::Deserialize;
use serde_json::Value;

use crate::FunctionCallError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments::UNPARSED_FUNCTION_ARGUMENTS;
use super::spec::ITEM_LANGUAGES;
use super::spec::READ_TOOL_OUTPUT_MAX_BYTES;
use super::spec::READ_TOOL_OUTPUT_MAX_SELECTORS;
use super::spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;

const DEFAULT_LINE_COUNT: usize = 200;

fn read_tool_output_arguments_invalid(detail: impl std::fmt::Display) -> String {
    format!(
        "failed to parse read_tool_output arguments: {detail}. Consult the advertised read_tool_output schema."
    )
}

const AUDIT_EXCLUDES_CONTENT: &str = concat!(
    "audit_only:true reports on the handle and reads no content, so it cannot be combined with selectors, max_bytes or cell_recovery. ",
    "Omit audit_only to read those selections, or omit them to audit the handle; no content was read",
);

/// The schema can only say that one of these fields must be null.
fn audit_with_content(arguments: &str) -> bool {
    serde_json::from_str::<Value>(arguments).is_ok_and(|arguments| {
        arguments["audit_only"] == true
            && (!arguments["selectors"].is_null()
                || !arguments["max_bytes"].is_null()
                || arguments["cell_recovery"] == true)
    })
}

/// Shared by the handler and code-mode argument preflight: a mistake the
/// advertised schema cannot explain in words.
pub(crate) fn argument_hint(arguments: &str) -> Option<String> {
    if audit_with_content(arguments) {
        return Some(AUDIT_EXCLUDES_CONTENT.into());
    }
    file_only_selector_hint(arguments)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadToolOutputArgs {
    pub(super) artifact_id: String,
    pub(super) source_thread_id: Option<codex_protocol::ThreadId>,
    #[serde(default)]
    pub(super) audit_only: bool,
    #[serde(default)]
    pub(super) selectors: Option<Vec<ToolOutputSelector>>,
    #[serde(default)]
    pub(super) max_bytes: Option<usize>,
    #[serde(default)]
    pub(super) cell_recovery: bool,
}

pub(crate) fn validate_read_tool_output_arguments(arguments: &str) -> Result<(), codex_protocol::tool_failure::ToolFailure> {
    parse_read_tool_output_args(arguments).map(|_| ()).map_err(|error| error.failure())
}

pub(super) fn parse_read_tool_output_args(arguments: &str) -> Result<ReadToolOutputArgs, FunctionCallError> {
    if audit_with_content(arguments) {
        return Err(FunctionCallError::RespondToModel(AUDIT_EXCLUDES_CONTENT.into()));
    }
    let pasted = without_result_fields(arguments);
    parse_arguments(pasted.as_deref().unwrap_or(arguments)).map_err(|err| match err {
        FunctionCallError::Structured(mut failure) => {
            let detail = failure
                .message
                .strip_prefix(UNPARSED_FUNCTION_ARGUMENTS)
                .unwrap_or(&failure.message);
            let detail = file_only_selector_hint(arguments).unwrap_or_else(|| detail.to_string());
            failure.message = read_tool_output_arguments_invalid(&detail);
            FunctionCallError::Structured(failure)
        }
        err => err,
    })
}

/// Fields of a result of this tool, when Astra passes a recovery recipe or row back as it came.
/// A `continuation` is the selector of the next page.
fn without_result_fields(arguments: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(arguments).ok()?;
    let fields = value.as_object_mut()?;
    let count = fields.len();
    for name in ["note", "notice", "message", "instruction"] {
        fields.remove(name);
    }
    if let Some(next) = fields.remove("continuation")
        && next.is_object() && fields.get("selectors").is_none_or(Value::is_null)
    {
        fields.insert("selectors".into(), Value::Array(vec![next]));
        return Some(value.to_string());
    }
    (fields.len() < count).then(|| value.to_string())
}

/// The schema otherwise reports only its accepted selector kinds.
fn file_only_selector_hint(arguments: &str) -> Option<String> {
    file_only_selector_kind(arguments).map(|kind| format!(
        concat!(
            "`{kind}` selectors are read_file-only; ",
            "snapshots take bytes, lines, tail, section, json_pointer, structured or search selectors. ",
            "On a {ITEM_LANGUAGES}, Markdown or TOML snapshot saved with structure, select {{\"kind\":\"section\",\"id\":\"outline\"}} for item IDs, then {{\"kind\":\"section\",\"id\":\"<item id>\"}}; ",
            "otherwise search or select lines here, or use read_file on the current file",
        ),
        kind = kind,
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    ))
}

/// read_file resolves names and lines through its outline parser, which needs
/// the file path; a snapshot retains only that parser's section IDs. Name the
/// equivalent section selector instead of an unknown-variant error.
fn file_only_selector_kind(arguments: &str) -> Option<&'static str> {
    let arguments: Value = serde_json::from_str(arguments).ok()?;
    arguments["selectors"]
        .as_array()?
        .iter()
        .find_map(|selector| match selector["kind"].as_str()? {
            "symbol" => Some("symbol"),
            "enclosing" => Some("enclosing"),
            _ => None,
        })
}

pub(super) fn resolved_selectors(
    args: &ReadToolOutputArgs,
) -> Result<Vec<ToolOutputSelector>, FunctionCallError> {
    if let Some(selectors) = &args.selectors {
        if selectors.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "selectors must contain at least one selector".to_string(),
            ));
        }
        if selectors.len() > READ_TOOL_OUTPUT_MAX_SELECTORS {
            return Err(FunctionCallError::RespondToModel(format!(
                "selectors may contain at most {READ_TOOL_OUTPUT_MAX_SELECTORS} entries"
            )));
        }
        return Ok(selectors.clone());
    }
    Ok(vec![ToolOutputSelector::Lines {
        start: 1,
        end: DEFAULT_LINE_COUNT,
    }])
}

fn max_bytes_out_of_range() -> String {
    format!("max_bytes must be between 1 and {READ_TOOL_OUTPUT_MAX_BYTES}")
}

pub(super) fn resolved_max_bytes(max_bytes: Option<usize>, code_mode: bool) -> Result<usize, FunctionCallError> {
    let limit = if code_mode { READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES } else { READ_TOOL_OUTPUT_MAX_BYTES };
    match max_bytes {
        Some(0) => Err(FunctionCallError::RespondToModel(max_bytes_out_of_range())),
        Some(bytes) => Ok(bytes.min(limit)),
        None => Ok(limit),
    }
}
