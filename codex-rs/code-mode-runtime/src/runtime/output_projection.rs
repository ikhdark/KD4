//! Model-only serialization of unmodified tool return objects. Weak keys avoid
//! retaining results after JavaScript releases them. Trusted display recipes
//! travel only with their values through the existing store/load path.
mod bounded_json;
mod retained_stdout;
mod stored_presentation;
mod tool_results;

use serde_json::Value;

use super::RuntimeState;
use super::value::json_to_v8;

use retained_stdout::compact_retained_stdout;
pub(super) use bounded_json::bounded_graph_json_codec;
pub(super) use bounded_json::bounded_helper_evidence_json_codec;
pub(super) use bounded_json::bounded_json_codec;
pub(super) use bounded_json::json_codec;
pub(super) use bounded_json::stringify;
pub(super) use bounded_json::stringify_attributed_with_limit;
pub(super) use bounded_json::stringify_with_limit;
pub(super) use stored_presentation::capture_stored_presentation;
pub(super) use stored_presentation::restore_stored_presentation;
pub(super) use tool_results::tool_result_to_v8;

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
    let is_proxy = v8::Function::new(scope, super::callbacks::is_proxy_callback)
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
