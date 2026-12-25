//! Owns conversion of a tool result into its JavaScript value.

use serde_json::Value;

use super::PROJECTOR_UNAVAILABLE;
use super::bounded_json::json_codec;
use super::super::RuntimeState;
use super::super::value::json_to_v8;

// A successful file envelope may be used only for its current source hash.
// Keep the original serialization as the immutable baseline, but parse its
// selected rows only when the script actually observes the results property.
fn defer_file_results(raw: &Value, tool: &codex_protocol::ToolName) -> bool {
    tool.namespace.is_none()
        && tool.name == "read_file"
        && raw["complete"] == true
        && raw["results"].as_array().is_some_and(|rows| {
            rows.iter()
                .filter_map(|row| row.get("text").and_then(Value::as_str))
                .map(str::len)
                .sum::<usize>() >= 4 * 1024
        })
}

fn file_results_callback(
    scope: &mut v8::PinScope<'_, '_>,
    key: v8::Local<'_, v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let materialized = (|| {
        let original = json_codec(scope, args.data(), "parse")?;
        let original = v8::Local::<v8::Object>::try_from(original).ok()?;
        let results = original.get(scope, key.into())?;
        let function = scope.get_slot::<RuntimeState>()
            .map(|state| v8::Local::new(scope, &state.output_projector))?;
        let operation = v8::String::new(scope, "native_file_results")?;
        let receiver = v8::undefined(scope).into();
        function.call(scope, receiver, &[args.holder().into(), operation.into(), results])?;
        Some(results)
    })();
    match materialized {
        Some(results) => retval.set(results),
        None => super::super::value::throw_type_error(scope, "failed to materialize native file selection"),
    }
}

pub(in crate::runtime) fn tool_result_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    raw: &Value,
    tool: &codex_protocol::ToolName,
    runtime_tool_call_id: &str,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let json = if tool.namespace.is_none() && tool.name == "read_file" {
        // Join only pages from this synchronous serialization, before parsing,
        // lazy materialization or attribution. No partial value escapes on error.
        let mut joined = None;
        codex_protocol::artifact::script_pages::write(raw, |page| {
            let next = v8::String::new(scope, page)
                .ok_or_else(|| std::io::Error::other("failed to allocate file page"))?;
            joined = Some(match joined {
                None => next,
                Some(previous) => v8::String::concat(scope, previous, next)
                    .ok_or_else(|| std::io::Error::other("failed to join file pages"))?,
            });
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        joined.ok_or("empty file response")?
    } else {
        let serialized = serde_json::to_string(raw).map_err(|error| error.to_string())?;
        v8::String::new(scope, &serialized)
            .ok_or_else(|| "failed to allocate tool response".to_string())?
    };
    let lazy_file_results = defer_file_results(raw, tool);
    let header;
    let wire = if lazy_file_results {
        // Preserve key order: replace the results value in place, not the
        // property. Serialize borrowed fields instead of cloning source text.
        let fields = raw.as_object().ok_or("expected file result object")?;
        let mut map = serde_json::Serializer::new(Vec::new());
        let mut output = serde::Serializer::serialize_map(&mut map, Some(fields.len()))
            .map_err(|error| error.to_string())?;
        for (key, value) in fields {
            serde::ser::SerializeMap::serialize_entry(
                &mut output, key, if key == "results" { &Value::Null } else { value },
            ).map_err(|error| error.to_string())?;
        }
        serde::ser::SerializeMap::end(output).map_err(|error| error.to_string())?;
        header = v8::String::new_from_utf8(scope, &map.into_inner(), v8::NewStringType::Normal)
            .ok_or_else(|| "failed to allocate native file result metadata".to_string())?;
        header
    } else {
        json
    };
    let value = json_codec(scope, wire.into(), "parse")
        .ok_or_else(|| "failed to parse tool response".to_string())?;
    if lazy_file_results {
        let object = v8::Local::<v8::Object>::try_from(value)
            .map_err(|_| "native file result metadata is not an object".to_string())?;
        let key = v8::String::new(scope, "results")
            .ok_or_else(|| "failed to allocate native file result key".to_string())?;
        if object.set_lazy_data_property_with_data(
            scope, key.into(), file_results_callback, json.into(), v8::PropertyAttribute::NONE,
            v8::SideEffectType::HasSideEffect, v8::SideEffectType::HasSideEffect,
        ) != Some(true) {
            return Err("failed to defer native file selection".into());
        }
    }
    if !raw.is_object() && !raw.is_array() {
        return Ok(value);
    }
    // All structured native results retain extraction identity; only the
    // existing eligible envelopes acquire lazy display recipes.
    let read_tool = codex_code_mode_protocol::is_read_name(&tool.name);
    let presentation = raw.is_object()
        && (tool.namespace.is_some() || tool.name.starts_with("mcp__")
            || read_tool || codex_code_mode_protocol::is_command_name(&tool.name)
            || matches!(tool.name.as_str(), "update_plan" | "apply_patch" | "inspect_files" | "list_files"
                | "get_agent_task" | "submit_agent_receipt" | "mcp_resources" | "list_mcp_resources"
                | "read_mcp_resource"));
    let native_owner = tool.namespace.is_none() && scope.get_slot::<RuntimeState>()
        .is_some_and(|state| state.enabled_tools.native_index(&tool.name).is_some());
    let native = json_to_v8(scope, &serde_json::json!({
        "nativeOwner": native_owner,
        "presentation": presentation,
        "callId": runtime_tool_call_id,
        "lazyFileResults": lazy_file_results,
    })).ok_or_else(|| "failed to allocate native result identity".to_string())?;
    let namespace: v8::Local<v8::Value> = match tool.namespace.as_deref() {
        Some(namespace) => v8::String::new(scope, namespace)
            .ok_or_else(|| "failed to allocate projection namespace".to_string())?.into(),
        None => v8::null(scope).into(),
    };
    let name = v8::String::new(scope, &tool.name)
        .ok_or_else(|| "failed to allocate projection tool name".to_string())?;
    let fragments = v8::Boolean::new(scope, tool.namespace.is_none() && read_tool);
    let function = scope.get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| PROJECTOR_UNAVAILABLE.to_string())?;
    let receiver = v8::undefined(scope).into();
    function.call(scope, receiver, &[value, json.into(), namespace, name.into(), fragments.into(), native])
        .ok_or_else(|| "failed to register lazy output projection".to_string())?;
    Ok(value)
}
