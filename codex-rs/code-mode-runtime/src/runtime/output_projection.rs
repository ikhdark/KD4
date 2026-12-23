//! Model-only serialization of unmodified tool return objects. Weak keys avoid
//! retaining results after JavaScript releases them. Trusted display recipes
//! travel only with their values through the existing store/load path.
mod retained_stdout;

use codex_code_mode_protocol::OutputAttribution;
use serde_json::Value;

use super::RuntimeState;
use super::value::json_to_v8;

use retained_stdout::compact_retained_stdout;

pub(super) const PROJECTOR_UNAVAILABLE: &str = "output projector unavailable";

// One closure per isolate: the fragments share captured intrinsics and weak
// identity maps. Keep the order and whitespace stable for V8's code cache.
const PROJECTOR: &str = concat!(
    "((isProxy, boxedKind, projectTool, isNativeError, statuses) => {\n",
    "const {BatchStatus, ToolFailureCode} = statuses;\n",
    include_str!("selection.js"), "\n",
    include_str!("output_projection/registry.js"),
    include_str!("output_projection/diagnostics.js"),
    include_str!("output_projection/source_frames.js"),
    include_str!("output_projection/canonical.js"),
    include_str!("output_projection/search.js"),
    "  return ", include_str!("output_projection/project.js"),
    "})",
);

fn project_tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let serialized = args.get(0).to_rust_string_lossy(scope);
    let raw = match serde_json::from_str::<Value>(&serialized) {
        Ok(raw) => raw,
        Err(error) if error.is_syntax() => {
            // This private callback receives JSON already serialized by the
            // host or by the projector itself. Its original value is usable
            // even when the optional serde projection cannot reparse it
            // (for example, a structured selection plus its result envelope
            // exceeds serde's nesting limit). Undefined selects raw display.
            return;
        }
        Err(error) => {
            super::value::throw_type_error(scope, &format!("invalid projection source: {error}"));
            return;
        }
    };
    let namespace = (!args.get(1).is_null_or_undefined())
        .then(|| args.get(1).to_rust_string_lossy(scope));
    let name = args.get(2).to_rust_string_lossy(scope);
    let tool = codex_protocol::ToolName::new(namespace, name);
    if let Some(mut projected) = codex_code_mode_protocol::printed_tool_result(&tool, &raw) {
        if args.get(3).is_true() && tool.namespace.is_none() && tool.name == "exec_command"
            && let Some(printed) = projected.as_object_mut()
        {
            compact_retained_stdout(&raw, printed);
        }
        match json_to_v8(scope, &projected) {
            Some(projected) => retval.set(projected),
            None => super::value::throw_type_error(scope, "failed to materialize output projection"),
        }
    }
}

pub(super) fn extract_result_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector));
    let Some(function) = function else {
        super::value::throw_type_error(scope, "result extractor unavailable");
        return;
    };
    let Some(mode) = v8::String::new(scope, "extract_result") else {
        super::value::throw_type_error(scope, "failed to allocate result extraction mode");
        return;
    };
    let receiver = v8::undefined(scope).into();
    if let Some(value) = function.call(scope, receiver, &[args.get(0), mode.into(), args.get(1)]) {
        retval.set(value);
    }
}

fn is_proxy_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    retval.set_bool(args.get(0).is_proxy());
}

fn is_native_error_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    retval.set_bool(args.get(0).is_native_error());
}

fn boxed_value_kind_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = args.get(0);
    let kind = if value.is_number_object() {
        1
    } else if value.is_string_object() {
        2
    } else if value.is_boolean_object() {
        3
    } else {
        0
    };
    retval.set_int32(kind);
}

// Every one-use isolate compiles the projector. Later isolates take the first
// one's compilation from the bootstrap scripts' process-wide code cache.
static PROJECTOR_SCRIPT: super::globals::BootstrapScript =
    super::globals::BootstrapScript::new(PROJECTOR, "output projector");

pub(super) fn prepare(
    scope: &mut v8::PinScope<'_, '_>,
    statuses: v8::Local<'_, v8::Value>,
) -> Result<v8::Global<v8::Function>, String> {
    let factory = PROJECTOR_SCRIPT
        .prepare(scope)?
        .run(scope)
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok())
        .ok_or_else(|| "failed to install output projector".to_string())?;
    let is_proxy = v8::Function::new(scope, is_proxy_callback)
        .ok_or_else(|| "failed to install proxy guard".to_string())?;
    let boxed_kind = v8::Function::new(scope, boxed_value_kind_callback)
        .ok_or_else(|| "failed to install JSON wrapper brand checks".to_string())?;
    let project_tool = v8::Function::new(scope, project_tool_callback)
        .ok_or_else(|| "failed to install lazy output projection".to_string())?;
    let is_native_error = v8::Function::new(scope, is_native_error_callback)
        .ok_or_else(|| "failed to install error brand check".to_string())?;
    let receiver = v8::undefined(scope).into();
    let function = factory
        .call(
            scope,
            receiver,
            &[
                is_proxy.into(),
                boxed_kind.into(),
                project_tool.into(),
                is_native_error.into(),
                statuses,
            ],
        )
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok())
        .ok_or_else(|| "failed to initialize output projector".to_string())?;
    Ok(v8::Global::new(scope, function))
}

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
        None => super::value::throw_type_error(scope, "failed to materialize native file selection"),
    }
}

pub(super) fn tool_result_to_v8<'s>(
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

// Invoked only by the private, owned search helper after it constructs a
// search result. Never attach native extraction provenance.
pub(super) fn register_search_projection_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let value = args.get(0);
    let Ok(Some(raw)) = super::value::v8_value_to_json(scope, value) else { return };
    let Some(original) = json_to_v8(scope, &raw) else { return };
    let Some(operation) = v8::String::new(scope, "search_display") else { return };
    let context = match args.get(1).uint32_value(scope) {
        Some(context) => v8::Integer::new_from_unsigned(scope, context).into(),
        None => v8::null(scope).into(),
    };
    let Some(function) = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
    else {
        return;
    };
    let receiver = v8::undefined(scope).into();
    let _ = function.call(scope, receiver, &[value, operation.into(), original, context]);
}

pub(super) fn register(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    raw: &Value,
    projected: &Value,
    source_fragments: bool,
) -> Result<(), String> {
    let original = json_to_v8(scope, raw)
        .ok_or_else(|| "failed to serialize projection source".to_string())?;
    let projected = json_to_v8(scope, projected)
        .ok_or_else(|| "failed to serialize output projection".to_string())?;
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| PROJECTOR_UNAVAILABLE.to_string())?;
    let receiver = v8::undefined(scope).into();
    let source_fragments = v8::Boolean::new(scope, source_fragments).into();
    function
        .call(
            scope,
            receiver,
            &[value, original, projected, source_fragments],
        )
        .ok_or_else(|| "failed to register output projection".to_string())?;
    Ok(())
}

pub(super) fn stringify<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::String>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    function
        .call(scope, receiver, &[value])
        .and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
}

pub(super) fn stringify_with_limit<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<v8::Local<'s, v8::String>>, String> {
    let value = bounded_json_codec_mode(scope, value, max_bytes, "display");
    if value.is_some_and(|value| value.is_null()) {
        return Err(super::value::payload_limit_error(max_bytes));
    }
    Ok(value.and_then(|value| v8::Local::<v8::String>::try_from(value).ok()))
}

pub(super) fn stringify_attributed_with_limit<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<(v8::Local<'s, v8::String>, OutputAttribution)>, String> {
    let Some(rendered) = bounded_json_codec_mode(scope, value, max_bytes, "display_attributed") else {
        return Ok(None);
    };
    if rendered.is_null() {
        return Err(super::value::payload_limit_error(max_bytes));
    }
    if let Ok(text) = v8::Local::<v8::String>::try_from(rendered) {
        return Ok(Some((text, OutputAttribution::default())));
    }
    Ok((|| {
        let packet = v8::Local::<v8::Array>::try_from(rendered).ok()?;
        let text = v8::Local::<v8::String>::try_from(packet.get_index(scope, 0)?).ok()?;
        let attribution = packet.get_index(scope, 1)
            .and_then(|json| v8::Local::<v8::String>::try_from(json).ok())
            .filter(|json| json.utf8_length(scope) <= 24 * 1024)
            .and_then(|json| serde_json::from_str(&json.to_rust_string_lossy(scope)).ok())
            .unwrap_or_default();
        Some((text, attribution))
    })())
}

pub(super) fn json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    function.call(scope, receiver, &[value, mode.into()])
}

pub(super) fn bounded_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "canonical")
}

pub(super) fn bounded_helper_evidence_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "helper_evidence")
}

pub(super) fn register_native_failure_message(
    scope: &mut v8::PinScope<'_, '_>,
    error: v8::Local<'_, v8::Value>,
    message: v8::Local<'_, v8::String>,
) {
    let Some(function) = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
    else {
        return;
    };
    let Some(operation) = v8::String::new(scope, "native_failure_message") else {
        return;
    };
    let receiver = v8::undefined(scope).into();
    let _ = function.call(scope, receiver, &[error, operation.into(), message.into()]);
}

pub(super) fn bounded_graph_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "graph_evidence")
}

fn bounded_json_codec_mode<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    let limit = v8::Number::new(scope, max_bytes as f64);
    function.call(scope, receiver, &[value, mode.into(), limit.into()])
}

pub(super) fn capture_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<(Option<Value>, bool)> {
    let packet = json_codec(scope, value, "capture_presentation")?;
    let packet = v8::Local::<v8::Array>::try_from(packet).ok()?;
    let metadata = packet.get_index(scope, 0)?;
    let required = packet.get_index(scope, 1)?.is_true();
    let records = super::value::v8_value_to_json(scope, metadata)
        .ok()
        .flatten()
        .filter(|value| value.as_array().is_some_and(|entries| !entries.is_empty()));
    Some((records, required))
}

pub(super) fn restore_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    metadata: &Value,
) -> Option<()> {
    let metadata = json_to_v8(scope, metadata)?;
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, "restore_presentation")?;
    function.call(scope, receiver, &[value, mode.into(), metadata])?;
    Some(())
}
