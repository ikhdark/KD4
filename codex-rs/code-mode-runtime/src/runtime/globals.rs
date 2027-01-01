//! Compile immutable bootstrap scripts and install the cell's global bindings.

mod bootstrap_scripts;
mod evidence;
#[path = "globals/orchestration/files/preview_syntax.rs"]
mod preview_syntax;
mod tool_bindings;
mod tool_metadata;

use std::sync::Arc;

use super::RuntimeState;
use super::callbacks::yield_control_callback;
use super::output_callbacks::format_tool_result_callback;
use super::output_callbacks::generated_image_callback;
use super::output_callbacks::image_callback;
use super::output_callbacks::text_callback;
use super::storage_callbacks::load_callback;
use super::storage_callbacks::store_callback;

use evidence::output_projections_callback;
use tool_bindings::build_all_tool_names_value;
use tool_bindings::build_tools_object;
use tool_bindings::install_exec_alias;
use tool_bindings::resolve_tool_callback;
pub(super) use bootstrap_scripts::BootstrapScript;
pub(super) use bootstrap_scripts::PreparedHelpers;
pub(super) use bootstrap_scripts::prepare_helpers;

pub(super) fn install_globals<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    prepared: PreparedHelpers<'s>,
    worker_scratch: Option<&str>,
) -> Result<(), String> {
    let global = scope.get_current_context().global(scope);
    delete_global(scope, global, "console")?;
    delete_global(scope, global, "Atomics")?;
    delete_global(scope, global, "SharedArrayBuffer")?;
    delete_global(scope, global, "WebAssembly")?;

    let enabled_tools = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools))
        .unwrap_or_default();
    let tools = build_tools_object(scope, &enabled_tools)?;
    let all_tool_names = build_all_tool_names_value(scope, &enabled_tools)?;
    let resolve_tool = helper_function(scope, "resolve_tool", resolve_tool_callback)?;
    let text = helper_function(scope, "text", text_callback)?;
    let extract_result = helper_function(
        scope,
        "extract_result",
        super::output_projection::extract_result_callback,
    )?;
    let format_tool_result =
        helper_function(scope, "format_tool_result", format_tool_result_callback)?;
    let image = helper_function(scope, "image", image_callback)?;
    let generated_image = helper_function(scope, "generatedImage", generated_image_callback)?;
    let store = helper_function(scope, "store", store_callback)?;
    let load = helper_function(scope, "load", load_callback)?;
    let list_keys = helper_function(scope, "listKeys", super::storage_callbacks::list_keys_callback)?;
    let delete_stored = helper_function(
        scope,
        "deleteStored",
        super::storage_callbacks::delete_stored_callback,
    )?;
    let yield_control = helper_function(scope, "yield_control", yield_control_callback)?;

    set_global(scope, global, "tools", tools.into())?;
    let projections_key = v8::String::new(scope, "output_projections")
        .ok_or_else(|| "failed to allocate output_projections key".to_string())?;
    let no_data = v8::undefined(scope).into();
    if global.set_lazy_data_property_with_data(
        scope, projections_key.into(), output_projections_callback, no_data,
        v8::PropertyAttribute::NONE, v8::SideEffectType::HasSideEffect,
        v8::SideEffectType::HasSideEffect,
    ) != Some(true) {
        return Err("failed to install lazy output_projections".to_string());
    }
    set_global(scope, global, "ALL_TOOL_NAMES", all_tool_names)?;
    set_global(scope, global, "resolve_tool", resolve_tool.into())?;
    set_global(scope, global, "text", text.into())?;
    set_global(scope, global, "extract_result", extract_result.into())?;
    set_global(
        scope,
        global,
        "format_tool_result",
        format_tool_result.into(),
    )?;
    set_global(scope, global, "image", image.into())?;
    set_global(scope, global, "generatedImage", generated_image.into())?;
    set_global(scope, global, "store", store.into())?;
    set_global(scope, global, "load", load.into())?;
    set_global(scope, global, "listKeys", list_keys.into())?;
    set_global(scope, global, "deleteStored", delete_stored.into())?;
    set_global(scope, global, "yield_control", yield_control.into())?;
    let monotonic_now = helper_function(
        scope,
        "__codex_monotonic_now",
        super::callbacks::monotonic_now_callback,
    )?;
    set_global(scope, global, "__codex_monotonic_now", monotonic_now.into())?;
    let cell_source = helper_function(scope, "__codex_cell_source", super::callbacks::cell_source_callback)?;
    set_global(scope, global, "__codex_cell_source", cell_source.into())?;
    let hold_effects = helper_function(scope, "__codex_hold_effects", super::callbacks::hold_effects_callback)?;
    set_global(scope, global, "__codex_hold_effects", hold_effects.into())?;
    let is_proxy = helper_function(
        scope,
        "__codex_is_proxy",
        super::callbacks::is_proxy_callback,
    )?;
    set_global(scope, global, "__codex_is_proxy", is_proxy.into())?;
    install_exec_alias(scope, global, &enabled_tools)?;
    let text_encoding = prepared.text_encoding.run(scope)
        .and_then(|factory| v8::Local::<v8::Function>::try_from(factory).ok())
        .ok_or_else(|| "invalid text encoding factory".to_string())?;
    let encode = helper_function(scope, "encodeUtf8", super::text_encoding::encode_callback)?;
    let encode_into = helper_function(scope, "encodeUtf8Into", super::text_encoding::encode_into_callback)?;
    let decode = helper_function(scope, "decodeUtf8", super::text_encoding::decode_callback)?;
    let incomplete_tail = helper_function(scope, "incompleteTail", super::text_encoding::incomplete_tail_callback)?;
    let receiver = v8::undefined(scope).into();
    text_encoding.call(scope, receiver, &[encode.into(), encode_into.into(), decode.into(), incomplete_tail.into()])
        .ok_or_else(|| "failed to install text encoding helpers".to_string())?;
    // Before the helpers capture JSON.stringify and compare it by identity.
    prepared.json_stringify.run(scope)
        .ok_or_else(|| "failed to install exact JSON integers".to_string())?;
    let observe_aggregate = helper_function(scope, "__codex_aggregate_observation",
        super::observation_callbacks::aggregate_observation_callback)?;
    set_global(scope, global, "__codex_aggregate_observation", observe_aggregate.into())?;
    prepared.aggregates.run(scope)
        .ok_or_else(|| "failed to install promise aggregate provenance".to_string())?;
    let command_facts = prepared.command_facts.run(scope)
        .ok_or_else(|| "failed to install command facts".to_string())?;
    let command_facts = v8::Local::<v8::Function>::try_from(command_facts)
        .map_err(|_| "invalid command facts factory".to_string())?;
    let classify = helper_function(scope, "classifyCommandExit", classify_command_exit)?;
    let command_facts = command_facts.call(scope, receiver, &[classify.into(), prepared.statuses])
        .ok_or_else(|| "failed to initialize command facts".to_string())?;
    // Keep helper registration capabilities private to the owned closures.
    let factory = prepared.orchestration.run(scope)
        .ok_or_else(|| "failed to install orchestration helpers".to_string())?;
    let factory = v8::Local::<v8::Function>::try_from(factory)
        .map_err(|_| "invalid orchestration helper factory".to_string())?;
    let register = helper_function(scope, "registerSearchProjection",
        super::output_projection::register_search_projection_callback)?;
    let projector = scope.get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| super::output_projection::PROJECTOR_UNAVAILABLE.to_string())?;
    let register_command = projector.call(scope, receiver, &[])
        .ok_or_else(|| "failed to initialize command evidence registration".to_string())?;
    let observe_helper = helper_function(scope, "observeHelper",
        super::observation_callbacks::helper_observation_callback)?;
    let callback_capacity = helper_function(scope, "canAdmitCallback",
        super::callbacks::callback_capacity_available)?;
    let expired_search_keys = helper_function(scope, "expiredSearchKeys",
        super::storage_callbacks::expired_search_keys_callback)?;
    let snapshot_bytes = helper_function(scope, "snapshotBytes", super::storage_callbacks::snapshot_bytes)?;
    let session_fact = helper_function(scope, "sessionFact", super::storage_callbacks::session_fact)?;
    let undoubled_regex = helper_function(scope, "undoubledRegex", super::regex_escapes::undoubled_regex_callback)?;
    let resolve_native = helper_function(scope, "resolveNativeTool",
        tool_bindings::resolve_native_tool_callback)?;
    let emit_answer = helper_function(scope, "emitAnswer", super::output_callbacks::checked_answer_callback)?;
    let preview_syntax = helper_function(scope, "previewSyntax", preview_syntax::preview_syntax)?;
    let utf8_length = helper_function(scope, "utf8Length", super::text_encoding::utf8_length_callback)?;
    let scratch_dir = v8::String::new(scope, worker_scratch.unwrap_or(".local/scratch"))
        .ok_or_else(|| "failed to allocate scratch directory".to_string())?;
    factory.call(scope, receiver, &[
        register.into(), register_command, observe_helper.into(),
        callback_capacity.into(), expired_search_keys.into(),
        snapshot_bytes.into(), session_fact.into(), undoubled_regex.into(), resolve_native.into(), command_facts, prepared.statuses,
        emit_answer.into(), scratch_dir.into(), preview_syntax.into(), utf8_length.into(),
    ])
        .ok_or_else(|| "failed to initialize orchestration helpers".to_string())?;
    Ok(())
}

// Only the exceptional exit path crosses into Rust. No object traversal,
// coercion of user values or serialization of the command transcript.
fn classify_command_exit(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    use codex_code_mode_protocol::command_outcome::{CommandExit, CommandResult};
    let code = args.get(0);
    let exit = if code.is_int32() { code.int32_value(scope).map(i64::from) } else { None };
    let result = args.get(2);
    let comparison = result.is_string()
        && v8::String::new(scope, CommandResult::Differences.as_str())
            .is_some_and(|name| result.strict_equals(name.into()));
    let kind = CommandExit::from_receipt(
        exit, args.get(1).is_true(), comparison.then_some(CommandResult::Differences),
        Some(args.get(3).is_true()),
    );
    retval.set_bool(kind.expected_nonzero());
}

fn helper_function<'s, F>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
    callback: F,
) -> Result<v8::Local<'s, v8::Function>, String>
where
    F: v8::MapFnTo<v8::FunctionCallback>,
{
    let name =
        v8::String::new(scope, name).ok_or_else(|| "failed to allocate helper name".to_string())?;
    let template = v8::FunctionTemplate::builder(callback)
        .data(name.into())
        .build(scope);
    template
        .get_function(scope)
        .ok_or_else(|| "failed to create helper function".to_string())
}

fn set_global<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
    name: &str,
    value: v8::Local<'s, v8::Value>,
) -> Result<(), String> {
    let key = global_key(scope, name)?;
    if global.set(scope, key.into(), value) == Some(true) {
        Ok(())
    } else {
        Err(format!("failed to set global `{name}`"))
    }
}

fn global_key<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
) -> Result<v8::Local<'s, v8::String>, String> {
    v8::String::new(scope, name)
        .ok_or_else(|| format!("failed to allocate global `{name}`"))
}

fn delete_global<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
    name: &str,
) -> Result<(), String> {
    let key = global_key(scope, name)?;
    if global.delete(scope, key.into()) == Some(true) {
        Ok(())
    } else {
        Err(format!("failed to remove global `{name}`"))
    }
}
