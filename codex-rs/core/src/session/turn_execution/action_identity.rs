//! Canonicalize tool payloads and classify actions for evidence and deterministic reuse.

use codex_config::schema::canonicalize as canonicalize_json;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use codex_command_analysis::command_shape::CommandInvocation;
use crate::validation::ValidationClassification;
use crate::validation::classify_validation;

#[derive(Clone, Copy, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ActionKind {
    Function,
    ToolSearch,
    Custom,
}

pub(super) struct CanonicalToolAction {
    kind: ActionKind,
    pub(super) value: Value,
    pub(super) identity_payload: Option<String>,
}

pub(super) fn canonical_tool_action(payload: &ToolPayload) -> CanonicalToolAction {
    match payload {
        ToolPayload::Function { arguments } => {
            match crate::tools::handlers::parsed_function_argument_value(arguments).unwrap_or_else(
                || serde_json::from_str::<Value>(arguments).map_err(|err| err.to_string()),
            ) {
                Ok(arguments) => {
                    let value = canonicalize_json(&arguments);
                    let identity_payload = serde_json::to_string(&value).ok();
                    CanonicalToolAction {
                        kind: ActionKind::Function,
                        value,
                        identity_payload,
                    }
                }
                Err(_) => CanonicalToolAction {
                    kind: ActionKind::Function,
                    value: Value::String(arguments.clone()),
                    identity_payload: None,
                },
            }
        }
        ToolPayload::ToolSearch { arguments } => CanonicalToolAction {
            kind: ActionKind::ToolSearch,
            value: Value::String(arguments.query.clone()),
            identity_payload: Some(arguments.query.clone()),
        },
        ToolPayload::Custom { input } => CanonicalToolAction {
            kind: ActionKind::Custom,
            value: Value::String(input.clone()),
            identity_payload: Some(input.clone()),
        },
    }
}

pub(super) fn deterministic_action_identity(
    tool_name: &ToolName,
    action: &CanonicalToolAction,
) -> Option<String> {
    if !tool_name_matches(tool_name, "wait") && !tool_name_matches(tool_name, "wait_agent") {
        return None;
    }
    if action.kind != ActionKind::Function {
        return None;
    }
    if action.value.get("force_fresh").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let arguments = action.identity_payload.as_deref()?;
    let action_class = serde_json::to_string(tool_name).ok()?;
    Some(format!("{action_class}\n{arguments}"))
}

pub(super) fn structured_action_identity_from_canonical(
    tool_name: &ToolName,
    payload: &ToolPayload,
    canonical: &CanonicalToolAction,
) -> Option<StructuredActionIdentity> {
    if canonical.identity_payload.is_none() {
        // Retain invalid bytes only for argument-error diagnosis. Do not give
        // malformed input a successful replay or wait identity.
        let identity = hex::encode(Sha256::digest(
            serde_json::to_vec(&(tool_name, "invalid_function_arguments", &canonical.value))
                .ok()?,
        ));
        return Some(StructuredActionIdentity {
            evidence_identity: identity.clone(),
            identity,
            class: StructuredActionClass::InvalidArguments,
        });
    }
    // Fresh execution must bypass both replay lookup and storage, including
    // consecutive calls that all explicitly request force_fresh.
    if canonical.value.get("force_fresh").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let class = source_invocation_class_from_canonical(tool_name, payload, canonical);
    let normalized_read = if tool_name_matches(tool_name, "read_file") {
        Some(crate::tools::handlers::canonical_read_file_arguments(
            canonical.identity_payload.as_deref()?,
        )?)
    } else {
        None
    };
    let normalized_payload = normalized_read
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .ok()?;
    let action = serde_json::to_string(&(
        tool_name,
        normalized_payload
            .as_deref()
            .or(canonical.identity_payload.as_deref())?,
    ))
    .ok()?;
    let identity = hex::encode(Sha256::digest(action.as_bytes()));
    let mut evidence_arguments = normalized_read.unwrap_or_else(|| canonical.value.clone());
    if ["exec_command", "write_stdin"]
        .iter()
        .any(|name| tool_name_matches(tool_name, name))
        && let Some(arguments) = evidence_arguments.as_object_mut()
    {
        arguments.remove("max_output_tokens");
        arguments.remove("yield_time_ms");
    }
    let evidence_identity = hex::encode(Sha256::digest(
        serde_json::to_vec(&(tool_name, evidence_arguments)).ok()?,
    ));
    Some(StructuredActionIdentity {
        identity,
        evidence_identity,
        class,
    })
}

pub(super) fn canonical_tool_payload(action: &CanonicalToolAction) -> Value {
    serde_json::json!({
        "kind": action.kind,
        "value": action.value,
    })
}

fn command_invocation(tool_name: &ToolName, arguments: &Value) -> Option<CommandInvocation> {
    if !tool_name_matches(tool_name, crate::tools::EXEC_COMMAND_TOOL_NAME) {
        return None;
    }
    let script_field = "cmd";
    let args = match arguments.get("args") {
        Some(value) => Some(
            value
                .as_array()?
                .iter()
                .map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?,
        ),
        None => None,
    };
    CommandInvocation::from_parts(
        &tool_name.name,
        script_field,
        arguments.get(script_field).and_then(Value::as_str),
        arguments.get("kind").and_then(Value::as_str),
        arguments.get("program").and_then(Value::as_str),
        args.as_deref(),
        arguments.get("script_body").and_then(Value::as_str),
    )
    .ok()
}

pub(super) fn validation_status_from_arguments(tool_name: &ToolName, arguments: &Value) -> bool {
    let Some(invocation) = command_invocation(tool_name, arguments) else {
        return false;
    };
    matches!(
        classify_validation(&invocation),
        ValidationClassification::Validation { leaves, .. } if !leaves.is_empty()
    )
}

pub(super) fn is_wait_tool(tool_name: &ToolName) -> bool {
    tool_name_matches(tool_name, "wait")
}

fn source_invocation_class_from_canonical(
    tool_name: &ToolName,
    payload: &ToolPayload,
    canonical: &CanonicalToolAction,
) -> StructuredActionClass {
    if ["read_file", "file_search", "query_structured"]
        .iter()
        .any(|candidate| tool_name_matches(tool_name, candidate))
    {
        return StructuredActionClass::PreciseSource;
    }
    if ["read_tool_output", "list_files"]
        .iter()
        .any(|candidate| tool_name_matches(tool_name, candidate))
    {
        return StructuredActionClass::BroadSource;
    }
    if !tool_name_matches(tool_name, crate::tools::EXEC_COMMAND_TOOL_NAME) {
        return StructuredActionClass::Other;
    }
    if !matches!(payload, ToolPayload::Function { .. }) || canonical.identity_payload.is_none() {
        return StructuredActionClass::Other;
    }
    let Some(invocation) = command_invocation(tool_name, &canonical.value) else {
        return StructuredActionClass::Other;
    };
    match invocation {
        CommandInvocation::Argv { program, args } => classify_read_only_evidence_program(
            &program,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        ),
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            // This intentionally admits only literal, simple command forms. Shell
            // expansion, quoting, redirection and composition must execute normally.
            if script.chars().any(|c| {
                matches!(
                    c,
                    ';' | '&'
                        | '|'
                        | '>'
                        | '<'
                        | '`'
                        | '$'
                        | '('
                        | ')'
                        | '\n'
                        | '\r'
                        | '\''
                        | '"'
                        | '#'
                )
            }) {
                return StructuredActionClass::Other;
            }
            let words = script.split_whitespace().collect::<Vec<_>>();
            match words.split_first() {
                Some((program, args)) => classify_read_only_evidence_program(program, args),
                None => StructuredActionClass::Other,
            }
        }
    }
}

fn classify_read_only_evidence_program(program: &str, args: &[&str]) -> StructuredActionClass {
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    // Optional replay is limited to known options; unknown options may execute
    // preprocessors, external diff helpers, pagers, or write output files.
    let known_options: &[&str] = match program {
        "rg" => &[
            "--files",
            "-n",
            "--line-number",
            "-l",
            "--files-with-matches",
            "-i",
            "-F",
            "--fixed-strings",
            "--hidden",
            "--no-ignore",
            "-g",
            "--glob",
            "--",
            "-q",
            "--count",
            "-c",
        ],
        "grep" => &["-n", "-i", "-F", "-r", "-R", "-l", "-q", "-c", "--"],
        "cat" | "head" | "tail" => &["-n", "-c", "--"],
        "git" => &[
            "--short",
            "--porcelain",
            "--stat",
            "--check",
            "--name-only",
            "--name-status",
            "--oneline",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--cached",
            "--staged",
            "--",
            "-n",
            "-p",
            "-s",
            "-z",
        ],
        _ => return StructuredActionClass::Other,
    };
    if args
        .iter()
        .any(|arg| arg.starts_with('-') && !known_options.contains(arg))
    {
        return StructuredActionClass::Other;
    }
    match program {
        "rg" if args.contains(&"--files") => StructuredActionClass::BroadSource,
        "rg" | "grep" | "cat" | "head" | "tail" if !args.is_empty() => {
            StructuredActionClass::PreciseSource
        }
        "git" => match args.first().copied() {
            Some("status" | "log" | "ls-files") => StructuredActionClass::BroadSource,
            Some("diff" | "show" | "grep" | "blame") => StructuredActionClass::PreciseSource,
            _ => StructuredActionClass::Other,
        },
        _ => StructuredActionClass::Other,
    }
}

pub(super) fn tool_name_matches(tool_name: &ToolName, candidate: &str) -> bool {
    tool_name.namespace.is_none() && tool_name.name == candidate
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StructuredActionClass {
    BroadSource,
    PreciseSource,
    InvalidArguments,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct StructuredActionIdentity {
    pub(super) identity: String,
    pub(super) evidence_identity: String,
    pub(super) class: StructuredActionClass,
}
