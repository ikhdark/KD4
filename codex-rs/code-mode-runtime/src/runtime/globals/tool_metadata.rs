//! Owns the lazily read metadata of bound tools.

use std::sync::Arc;

use crate::runtime::RuntimeState;
use crate::runtime::value::throw_type_error;

const NO_CONTRACT_SECTIONS: &str = "This contract has no sections; .description is complete.";
const MISSING_DESCRIPTION: &str = "missing tool description";

fn shared_description<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    description: &str,
) -> Result<v8::Local<'s, v8::String>, String> {
    // Internalization shares description storage within this cell's isolate.
    v8::String::new_from_utf8(
        scope,
        description.as_bytes(),
        v8::NewStringType::Internalized,
    )
    .ok_or_else(|| "failed to allocate tool description".to_string())
}

pub(super) fn tool_metadata_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    retval.set(args.data());
}

pub(super) fn tool_description_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let index = args.data().uint32_value(scope).map(|index| index as usize);
    let catalog = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools));
    let Some(tool) = catalog
        .as_ref()
        .and_then(|catalog| index.and_then(|index| catalog.get(index)))
    else {
        throw_type_error(scope, MISSING_DESCRIPTION);
        return;
    };
    match shared_description(scope, codex_code_mode_protocol::contract_core(&tool.description)) {
        Ok(description) => retval.set(description.into()),
        Err(error) => throw_type_error(scope, &error),
    }
}

/// Reads one named contract section locally, without a tool call. An unknown name answers with
/// the valid ones instead of throwing, so a wrong guess cannot end the cell.
pub(super) fn tool_section_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let index = args.data().uint32_value(scope).map(|index| index as usize);
    let catalog = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools));
    let Some(tool) = catalog
        .as_ref()
        .and_then(|catalog| index.and_then(|index| catalog.get(index)))
    else {
        throw_type_error(scope, MISSING_DESCRIPTION);
        return;
    };
    let requested = args.get(0).is_string().then(|| args.get(0).to_rust_string_lossy(scope));
    let unknown;
    let text = match requested
        .as_deref()
        .and_then(|name| codex_code_mode_protocol::contract_section(&tool.description, name))
    {
        Some(text) => text,
        None => {
            let names = codex_code_mode_protocol::contract_section_names(&tool.description)
                .collect::<Vec<_>>();
            unknown = if names.is_empty() {
                NO_CONTRACT_SECTIONS.to_string()
            } else {
                format!("Sections of this contract: {}.", names.join(", "))
            };
            &unknown
        }
    };
    match v8::String::new_from_utf8(scope, text.as_bytes(), v8::NewStringType::Normal) {
        Some(text) => retval.set(text.into()),
        None => throw_type_error(scope, "failed to allocate tool section"),
    }
}
