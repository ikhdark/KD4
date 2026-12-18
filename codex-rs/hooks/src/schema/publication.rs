//! Publication and recovery of the generated hook contracts.

use std::path::Path;

use codex_config::schema::canonicalize as canonicalize_json;
use schemars::JsonSchema;
use schemars::r#gen::SchemaSettings;
use schemars::schema::RootSchema;
use serde_json::Value;

use super::InterruptCommandInput;
use super::InterruptCommandOutputWire;
use super::PermissionRequestCommandInput;
use super::PermissionRequestCommandOutputWire;
use super::PostCompactCommandInput;
use super::PostCompactCommandOutputWire;
use super::PostToolUseCommandInput;
use super::PostToolUseCommandOutputWire;
use super::PreCompactCommandInput;
use super::PreCompactCommandOutputWire;
use super::PreToolUseCommandInput;
use super::PreToolUseCommandOutputWire;
use super::SessionStartCommandInput;
use super::SessionStartCommandOutputWire;
use super::StopCommandInput;
use super::StopCommandOutputWire;
use super::SubagentStartCommandInput;
use super::SubagentStartCommandOutputWire;
use super::SubagentStopCommandInput;
use super::SubagentStopCommandOutputWire;
use super::UserPromptSubmitCommandInput;
use super::UserPromptSubmitCommandOutputWire;

const GENERATED_DIR: &str = "generated";
const POST_TOOL_USE_INPUT_FIXTURE: &str = "post-tool-use.command.input.schema.json";
const POST_TOOL_USE_OUTPUT_FIXTURE: &str = "post-tool-use.command.output.schema.json";
const PERMISSION_REQUEST_INPUT_FIXTURE: &str = "permission-request.command.input.schema.json";
const PERMISSION_REQUEST_OUTPUT_FIXTURE: &str = "permission-request.command.output.schema.json";
const POST_COMPACT_INPUT_FIXTURE: &str = "post-compact.command.input.schema.json";
const POST_COMPACT_OUTPUT_FIXTURE: &str = "post-compact.command.output.schema.json";
const PRE_TOOL_USE_INPUT_FIXTURE: &str = "pre-tool-use.command.input.schema.json";
const PRE_TOOL_USE_OUTPUT_FIXTURE: &str = "pre-tool-use.command.output.schema.json";
const PRE_COMPACT_INPUT_FIXTURE: &str = "pre-compact.command.input.schema.json";
const PRE_COMPACT_OUTPUT_FIXTURE: &str = "pre-compact.command.output.schema.json";
const SESSION_START_INPUT_FIXTURE: &str = "session-start.command.input.schema.json";
const SESSION_START_OUTPUT_FIXTURE: &str = "session-start.command.output.schema.json";
const USER_PROMPT_SUBMIT_INPUT_FIXTURE: &str = "user-prompt-submit.command.input.schema.json";
const USER_PROMPT_SUBMIT_OUTPUT_FIXTURE: &str = "user-prompt-submit.command.output.schema.json";
const SUBAGENT_START_INPUT_FIXTURE: &str = "subagent-start.command.input.schema.json";
const SUBAGENT_START_OUTPUT_FIXTURE: &str = "subagent-start.command.output.schema.json";
const SUBAGENT_STOP_INPUT_FIXTURE: &str = "subagent-stop.command.input.schema.json";
const SUBAGENT_STOP_OUTPUT_FIXTURE: &str = "subagent-stop.command.output.schema.json";
const STOP_INPUT_FIXTURE: &str = "stop.command.input.schema.json";
const STOP_OUTPUT_FIXTURE: &str = "stop.command.output.schema.json";
const INTERRUPT_INPUT_FIXTURE: &str = "interrupt.command.input.schema.json";
const INTERRUPT_OUTPUT_FIXTURE: &str = "interrupt.command.output.schema.json";

// These generated schemas are published contracts for hook authors and tooling.
// Runtime serialization and parsing use the typed wire structs in the parent module,
// while semantic output constraints remain owned by `engine::output_parser`.
// Runtime JSON Schema validation would require a separate compatibility decision.
pub fn write_schema_fixtures(schema_root: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(schema_root)?;
    let publication_lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(schema_root.join(".generated.lock"))?;
    publication_lock.lock()?;
    let destination = schema_root.join(GENERATED_DIR);
    let backup = schema_root.join(".generated.previous");
    // Recover a directory retired by an interrupted publication before
    // generating anything new. An existing destination takes precedence.
    if backup.try_exists()? {
        if destination.try_exists()? {
            std::fs::remove_dir_all(&backup)?;
        } else {
            std::fs::rename(&backup, &destination)?;
        }
    }
    let staging = tempfile::Builder::new().prefix(".generated.stage.").tempdir_in(schema_root)?;
    let generated_dir = staging.path().join(GENERATED_DIR);
    std::fs::create_dir(&generated_dir)?;

    write_schema(
        &generated_dir.join(POST_TOOL_USE_INPUT_FIXTURE),
        schema_json::<PostToolUseCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(POST_TOOL_USE_OUTPUT_FIXTURE),
        schema_json::<PostToolUseCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(PERMISSION_REQUEST_INPUT_FIXTURE),
        schema_json::<PermissionRequestCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(PERMISSION_REQUEST_OUTPUT_FIXTURE),
        schema_json::<PermissionRequestCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(POST_COMPACT_INPUT_FIXTURE),
        schema_json::<PostCompactCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(POST_COMPACT_OUTPUT_FIXTURE),
        schema_json::<PostCompactCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(PRE_COMPACT_INPUT_FIXTURE),
        schema_json::<PreCompactCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(PRE_COMPACT_OUTPUT_FIXTURE),
        schema_json::<PreCompactCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(PRE_TOOL_USE_INPUT_FIXTURE),
        schema_json::<PreToolUseCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(PRE_TOOL_USE_OUTPUT_FIXTURE),
        schema_json::<PreToolUseCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(SESSION_START_INPUT_FIXTURE),
        schema_json::<SessionStartCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(SESSION_START_OUTPUT_FIXTURE),
        schema_json::<SessionStartCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(USER_PROMPT_SUBMIT_INPUT_FIXTURE),
        schema_json::<UserPromptSubmitCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(USER_PROMPT_SUBMIT_OUTPUT_FIXTURE),
        schema_json::<UserPromptSubmitCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(SUBAGENT_START_INPUT_FIXTURE),
        schema_json::<SubagentStartCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(SUBAGENT_START_OUTPUT_FIXTURE),
        schema_json::<SubagentStartCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(SUBAGENT_STOP_INPUT_FIXTURE),
        schema_json::<SubagentStopCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(SUBAGENT_STOP_OUTPUT_FIXTURE),
        schema_json::<SubagentStopCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(STOP_INPUT_FIXTURE),
        schema_json::<StopCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(STOP_OUTPUT_FIXTURE),
        schema_json::<StopCommandOutputWire>()?,
    )?;
    write_schema(
        &generated_dir.join(INTERRUPT_INPUT_FIXTURE),
        schema_json::<InterruptCommandInput>()?,
    )?;
    write_schema(
        &generated_dir.join(INTERRUPT_OUTPUT_FIXTURE),
        schema_json::<InterruptCommandOutputWire>()?,
    )?;

    let had_previous = destination.try_exists()?;
    if had_previous {
        std::fs::rename(&destination, &backup)?;
    }
    if let Err(publish_error) = std::fs::rename(&generated_dir, &destination) {
        if had_previous && let Err(restore_error) = std::fs::rename(&backup, &destination) {
            anyhow::bail!(
                "schema publication failed: {publish_error}; restoration failed: {restore_error}; previous schemas remain at {}",
                backup.display()
            );
        }
        return Err(publish_error.into());
    }
    if had_previous {
        std::fs::remove_dir_all(&backup)?;
    }
    Ok(())
}

fn write_schema(path: &Path, json: Vec<u8>) -> anyhow::Result<()> {
    std::fs::write(path, json)?;
    Ok(())
}

fn schema_json<T>() -> anyhow::Result<Vec<u8>>
where
    T: JsonSchema,
{
    let schema = schema_for_type::<T>();
    let mut value = serde_json::to_value(schema)?;
    if value["title"].as_str().is_some_and(|title| title.ends_with(".command.output")) {
        apply_supported_output_constraints(&mut value);
    }
    let value = canonicalize_json(&value);
    Ok(serde_json::to_vec_pretty(&value)?)
}

// Keep producer-facing constraints here instead of changing deserialization:
// the runtime still needs to recognize and report unsupported output.
fn apply_supported_output_constraints(schema: &mut Value) {
    fn rejects_null(schema: &Value, definitions: &Value) -> bool {
        schema["type"].as_str().is_some_and(|kind| kind != "null")
            || schema["$ref"]
                .as_str()
                .and_then(|reference| reference.strip_prefix("#/definitions/"))
                .is_some_and(|name| {
                    definitions[name]["type"].as_str().is_some_and(|kind| kind != "null")
                })
            || schema["allOf"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| rejects_null(part, definitions)))
    }

    fn remove_misleading_defaults(schema: &mut Value, definitions: &Value) {
        if schema.get("default") == Some(&Value::Null) && rejects_null(schema, definitions)
            && let Some(object) = schema.as_object_mut()
        {
            object.remove("default");
        }
        for key in ["properties", "definitions"] {
            if let Some(children) = schema.get_mut(key).and_then(Value::as_object_mut) {
                for child in children.values_mut() {
                    remove_misleading_defaults(child, definitions);
                }
            }
        }
    }

    let definitions = schema["definitions"].clone();
    remove_misleading_defaults(schema, &definitions);
    let title = schema["title"].as_str().unwrap_or_default();
    let require_reason = matches!(
        title,
        "stop.command.output" | "subagent-stop.command.output"
            | "post-tool-use.command.output" | "user-prompt-submit.command.output"
    );
    match title {
        "permission-request.command.output" => {
            let decision = &mut schema["definitions"]["PermissionRequestDecisionWire"]["properties"];
            decision["interrupt"]["const"] = Value::Bool(false);
            if let Some(properties) = decision.as_object_mut() {
                properties.remove("updatedInput");
                properties.remove("updatedPermissions");
            }
        }
        "post-tool-use.command.output" => {
            if let Some(properties) =
                schema["definitions"]["PostToolUseHookSpecificOutputWire"]["properties"].as_object_mut()
            {
                properties.remove("updatedMCPToolOutput");
            }
        }
        _ => {}
    }
    if require_reason {
        // All four decision fields currently admit only "block". Mirror
        // str::trim's Unicode whitespace set without regex-engine-dependent \\S.
        schema["dependencies"] = serde_json::json!({
            "decision": {
                "properties": { "reason": { "pattern": r"[^\t\n\u000b\u000c\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]" } },
                "required": ["reason"],
            },
        });
    }
}

fn schema_for_type<T>() -> RootSchema
where
    T: JsonSchema,
{
    SchemaSettings::draft07()
        .with(|settings| {
            settings.option_add_null_type = false;
        })
        .into_generator()
        .into_root_schema_for::<T>()
}
