//! Owns the lazily read metadata of bound tools.

use std::sync::Arc;

use crate::runtime::EnabledToolCatalog;
use crate::runtime::RuntimeState;
use crate::runtime::value::throw_type_error;

const NO_CONTRACT_SECTIONS: &str = "This contract has no sections; .description is complete.";
const MISSING_DESCRIPTION: &str = "missing tool description";

pub(in crate::runtime::globals) fn all_tools_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _key: v8::Local<v8::Name>,
    _args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let enabled_tools = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools))
        .unwrap_or_default();
    match build_all_tools_value(scope, &enabled_tools) {
        Ok(value) => retval.set(value),
        Err(error) => throw_type_error(scope, &error),
    }
}

fn shared_description<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    description: &str,
) -> Result<v8::Local<'s, v8::String>, String> {
    // Internalization shares description storage between callable metadata and
    // the optional discovery array within this cell's isolate.
    v8::String::new_from_utf8(
        scope,
        description.as_bytes(),
        v8::NewStringType::Internalized,
    )
    .ok_or_else(|| "failed to allocate tool description".to_string())
}

fn build_all_tools_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    catalog: &EnabledToolCatalog,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let enabled_tools = &catalog.tools;
    let array = v8::Array::new(scope, enabled_tools.len() as i32);
    let name_key = v8::String::new(scope, "name")
        .ok_or_else(|| "failed to allocate ALL_TOOLS name key".to_string())?;
    let description_key = v8::String::new(scope, "description")
        .ok_or_else(|| "failed to allocate ALL_TOOLS description key".to_string())?;
    let guidance_key = v8::String::new(scope, "namespace_instructions")
        .ok_or_else(|| "failed to allocate namespace instructions key".to_string())?;
    let guidance_ref_key = v8::String::new(scope, "namespace_instructions_ref")
        .ok_or_else(|| "failed to allocate namespace instructions reference key".to_string())?;
    let mut first_guidance = std::collections::BTreeMap::new();

    for (index, tool) in enabled_tools.iter().enumerate() {
        let item = v8::Object::new(scope);
        let name = v8::String::new(scope, catalog.presentation_name(index))
            .ok_or_else(|| "failed to allocate ALL_TOOLS name".to_string())?;
        // This boundary is explicit producer metadata, never inferred shared
        // prose. Full callable metadata and resolve_tool remain self-contained.
        let guidance = tool.namespace_description.as_deref().map(str::trim).filter(|text| !text.is_empty());
        // Discovery prints this, so it carries the bounded core; resolve_tool serves the rest.
        let core = codex_code_mode_protocol::contract_core(&tool.description);
        let local = guidance.and_then(|guidance| core.strip_prefix(guidance))
            .and_then(|rest| rest.strip_prefix("\n\n")).unwrap_or(core);
        let description = shared_description(scope, local)?;
        if let Some(guidance) = guidance {
            let first = *first_guidance.entry((tool.tool_name.namespace.as_deref(), guidance)).or_insert(index);
            let reference = shared_description(scope, catalog.presentation_name(first))?;
            if item.set(scope, guidance_ref_key.into(), reference.into()) != Some(true) {
                return Err("failed to set namespace instructions reference".into());
            }
            if first == index {
                let instructions = shared_description(scope, guidance)?;
                if item.set(scope, guidance_key.into(), instructions.into()) != Some(true) {
                    return Err("failed to set namespace instructions".into());
                }
            }
        }

        if item.set(scope, name_key.into(), name.into()) != Some(true) {
            return Err("failed to set ALL_TOOLS name".to_string());
        }
        if item.set(scope, description_key.into(), description.into()) != Some(true) {
            return Err("failed to set ALL_TOOLS description".to_string());
        }
        if array.set_index(scope, index as u32, item.into()) != Some(true) {
            return Err("failed to append ALL_TOOLS metadata".to_string());
        }
    }

    Ok(array.into())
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
