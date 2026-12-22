//! Bind the enabled tool catalog, aliases and lazy, per-isolate metadata.

use std::sync::Arc;

use crate::runtime::EnabledToolCatalog;
use crate::runtime::RuntimeState;
use crate::runtime::callbacks::tool_callback;
use crate::runtime::tool_catalog::ResolutionStatus;
use crate::runtime::value;
use crate::runtime::value::throw_type_error;

use super::helper_function;
use super::set_global;

/// Bare call forms the model reaches for inside a cell. Each forwards to the
/// native `exec_command` nested tool when it is enabled; otherwise calling one throws
/// a TypeError that names the canonical `tools.<name>(...)` form and the
/// enabled tool names, so a single bad guess never loses the whole round.
const EXEC_COMMAND_ALIASES: &[&str] = &["exec", "exec_command", "execTool", "shell"];
const EXEC_COMMAND_GLOBAL_NAME: &str = "exec_command";

pub(super) fn install_tool_aliases<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
    enabled_tools: &EnabledToolCatalog,
) -> Result<(), String> {
    let exec_command_index = enabled_tools.native_index(EXEC_COMMAND_GLOBAL_NAME);
    for alias in EXEC_COMMAND_ALIASES {
        // A real nested tool that happens to share an alias name keeps its own
        // identity on `tools`; only free names become forwarding aliases.
        if *alias != EXEC_COMMAND_GLOBAL_NAME && enabled_tools.index_of(alias).is_some() {
            continue;
        }
        if let Some(index) = exec_command_index {
            install_tool_property(scope, global, alias, index)?;
        } else {
            let function = helper_function(scope, alias, missing_exec_alias_callback)?;
            set_global(scope, global, alias, function.into())?;
        }
    }
    Ok(())
}

fn missing_exec_alias_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let enabled_names = scope
        .get_slot::<RuntimeState>()
        .map(|state| {
            state
                .enabled_tools
                .tools
                .iter()
                .map(|tool| tool.global_name.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let listed = if enabled_names.is_empty() {
        "(no nested tools are enabled)".to_string()
    } else {
        enabled_names.join(", ")
    };
    throw_type_error(
        scope,
        &format!(
            "no native `exec_command` nested tool is enabled in this cell, so `exec(...)` cannot run a command; call `await tools.<name>(...)` with one of: {listed}"
        ),
    );
}

pub(super) fn build_all_tool_names_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    catalog: &EnabledToolCatalog,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let array = v8::Array::new(scope, catalog.tools.len() as i32);
    for index in 0..catalog.tools.len() {
        let name = v8::String::new(scope, catalog.presentation_name(index))
            .ok_or_else(|| "failed to allocate ALL_TOOL_NAMES name".to_string())?;
        if array.set_index(scope, index as u32, name.into()) != Some(true) {
            return Err("failed to append ALL_TOOL_NAMES name".to_string());
        }
    }
    Ok(array.into())
}

// Private to built-in helpers. Keep the public resolver's aliases and
// namespace conveniences out of implicit dispatch, even if scripts replace
// globals. The returned callable still uses normal admission and routing.
pub(super) fn resolve_native_tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let name = args.get(0).to_rust_string_lossy(scope);
    let operation = args.get(1).is_string().then(|| args.get(1).to_rust_string_lossy(scope));
    let Some(index) = scope.get_slot::<RuntimeState>().and_then(|state| {
        let catalog = &state.enabled_tools;
        catalog.native_index(&name).filter(|&index| {
            operation.as_deref().is_none_or(|op| catalog.supports_operation(index, op))
        })
    }) else {
        return;
    };
    match tool_function(scope, index) {
        Ok(function) => retval.set(function.into()),
        Err(error) => throw_type_error(scope, &error),
    }
}

fn return_diagnostic(
    scope: &mut v8::PinScope<'_, '_>,
    mut retval: v8::ReturnValue<v8::Value>,
    diagnostic: &serde_json::Value,
    kind: &str,
) {
    match value::json_to_v8(scope, diagnostic) {
        Some(value) => retval.set(value),
        None => throw_type_error(scope, &format!("failed to create {kind} diagnostic")),
    }
}

pub(super) fn resolve_tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let options = if args.length() > 1 && !args.get(1).is_undefined() {
        match value::v8_value_to_json(scope, args.get(1)) {
            Ok(Some(options)) if options.is_object() => options,
            _ => {
                throw_type_error(
                    scope,
                    "resolve_tool options must be { diagnostic?: boolean, operation?: string, expect_section?: { name: string, text: string } }",
                );
                return;
            }
        }
    } else {
        serde_json::Value::Null
    };
    let expected_section = match options.get("expect_section") {
        None => None,
        Some(expected) => match (expected["name"].as_str(), expected["text"].as_str()) {
            (Some(name), Some(text)) if !name.is_empty() => Some((name, text)),
            _ => {
                throw_type_error(scope, "expect_section requires a nonempty name and exact text");
                return;
            }
        },
    };
    let required_operation = match options.get("operation") {
        None => None,
        Some(value) => match value.as_str() {
            Some(operation) if !operation.is_empty() => Some(operation),
            _ => {
                throw_type_error(scope, "operation must be a nonempty native operation name");
                return;
            }
        },
    };
    let diagnostic = options["diagnostic"] == true || expected_section.is_some();
    let requested_name = (args.length() > 0 && args.get(0).is_string())
        .then(|| args.get(0).to_rust_string_lossy(scope));
    let enabled_tools = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools));
    let Some(index) = enabled_tools.as_deref().and_then(|enabled_tools| {
        requested_name
            .as_deref()
            .and_then(|name| enabled_tools.resolve_script_spelling(name))
    }) else {
        if diagnostic {
            let value = enabled_tools
                .as_deref()
                .unwrap_or(&EnabledToolCatalog::default())
                .resolution_diagnostic(requested_name.as_deref());
            return_diagnostic(scope, retval, &value, "resolution");
            return;
        }
        retval.set(v8::undefined(scope).into());
        return;
    };
    if let Some(operation) = required_operation
        && !enabled_tools
            .as_deref()
            .is_some_and(|catalog| catalog.supports_operation(index, operation))
    {
        if diagnostic {
            let value = serde_json::json!({
                "status": ResolutionStatus::OperationUnavailable, "name": requested_name, "operation": operation,
            });
            return_diagnostic(scope, retval, &value, "operation");
        } else {
            retval.set(v8::undefined(scope).into());
        }
        return;
    }
    if let Some((name, expected)) = expected_section {
        let Some(tool) = enabled_tools.as_deref().and_then(|catalog| catalog.get(index)) else {
            throw_type_error(scope, "missing enabled tool");
            return;
        };
        // Compare the admitted entry, not the callable's mutable properties.
        // In particular, the prose listing available sections is not a section.
        let observed = codex_code_mode_protocol::contract_section(&tool.description, name);
        if observed != Some(expected) {
            let value = serde_json::json!({
                "status": ResolutionStatus::ContractChanged,
                "name": requested_name,
                "section": name,
                "observed": observed,
            });
            return_diagnostic(scope, retval, &value, "section");
            return;
        }
    }
    match tool_function(scope, index) {
        Ok(function) => retval.set(function.into()),
        Err(error) => throw_type_error(scope, &error),
    }
}

pub(super) fn build_tools_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    catalog: &EnabledToolCatalog,
) -> Result<v8::Local<'s, v8::Object>, String> {
    let tools = v8::Object::new(scope);
    let enabled_tools = &catalog.tools;

    for (tool_index, tool) in enabled_tools.iter().enumerate() {
        if !tool.global_name.contains('.') {
            install_tool_property(scope, tools, &tool.global_name, tool_index)?;
        }
        let presentation = scope.get_slot::<RuntimeState>()
            .map(|state| state.enabled_tools.presentation_name(tool_index).to_owned());
        if let Some(presentation) = presentation
            && !presentation.contains('.') && presentation != tool.global_name
        {
            install_tool_property(scope, tools, &presentation, tool_index)?;
        }
    }
    // The catalog also uses this admitted set when rewriting declarations.
    for ((namespace, member), index) in &catalog.namespace_aliases {
        // Namespace aliases never shadow a canonical top-level callable.
        let namespace_key = v8::String::new(scope, namespace)
            .ok_or_else(|| "failed to allocate tool namespace".to_string())?;
        let namespace = if tools.has_own_property(scope, namespace_key.into()) == Some(true) {
            let value = tools
                .get(scope, namespace_key.into())
                .ok_or_else(|| "failed to read tool namespace".to_string())?;
            if value.is_function() {
                continue;
            }
            value
                .to_object(scope)
                .ok_or_else(|| "failed to read tool namespace".to_string())?
        } else {
            let namespace = v8::Object::new(scope);
            let null = v8::null(scope);
            namespace.set_prototype(scope, null.into());
            tools.create_data_property(scope, namespace_key.into(), namespace.into());
            namespace
        };
        install_tool_property(scope, namespace, member, *index)?;
    }
    Ok(tools)
}

pub(super) fn all_tools_callback(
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

fn install_tool_property<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
    name: &str,
    index: usize,
) -> Result<(), String> {
    let key = v8::String::new(scope, name)
        .ok_or_else(|| "failed to allocate tool name".to_string())?;
    let index = u32::try_from(index).map_err(|_| "tool callback index exceeds u32".to_string())?;
    let data = v8::Integer::new_from_unsigned(scope, index);
    if object.set_lazy_data_property_with_data(
        scope,
        key.into(),
        tool_property_callback,
        data.into(),
        v8::PropertyAttribute::NONE,
        v8::SideEffectType::HasSideEffect,
        v8::SideEffectType::HasSideEffect,
    ) != Some(true) {
        return Err("failed to install lazy tool callable".to_string());
    }
    Ok(())
}

fn tool_property_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(index) = args.data().uint32_value(scope) else {
        throw_type_error(scope, "missing tool index");
        return;
    };
    match tool_function(scope, index as usize) {
        Ok(function) => retval.set(function.into()),
        Err(error) => throw_type_error(scope, &error),
    }
}

fn tool_function<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    tool_index: usize,
) -> Result<v8::Local<'s, v8::Function>, String> {
    // One callable/metadata pair per immutable catalog entry in this cell.
    // Keep it in host state, not the user-mutable `tools` object. A new cell
    // owns a new cache, so changed capabilities cannot reuse old functions.
    let cached = scope
        .get_slot::<RuntimeState>()
        .and_then(|state| state.tool_functions.get(&tool_index).cloned());
    if let Some(cached) = cached {
        return Ok(v8::Local::new(scope, cached));
    }
    let enabled_tools = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools))
        .ok_or_else(|| "missing enabled tools".to_string())?;
    enabled_tools
        .get(tool_index)
        .ok_or_else(|| "missing enabled tool".to_string())?;
    let index =
        u32::try_from(tool_index).map_err(|_| "tool callback index exceeds u32".to_string())?;
    let data = v8::Integer::new_from_unsigned(scope, index);
    let template = v8::FunctionTemplate::builder(tool_callback)
        .data(data.into())
        .build(scope);
    let function = template
        .get_function(scope)
        .ok_or_else(|| "failed to create tool function".to_string())?;
    let metadata = v8::Object::new(scope);
    let name = v8::String::new(scope, enabled_tools.presentation_name(tool_index))
        .ok_or_else(|| "failed to allocate tool name".to_string())?;
    function.set_name(name);
    set_global(scope, metadata, "name", name.into())?;
    let description_key = v8::String::new(scope, "description")
        .ok_or_else(|| "failed to allocate description key".to_string())?;
    for object in [metadata, function.into()] {
        if object.set_lazy_data_property_with_data(
            scope,
            description_key.into(),
            tool_description_callback,
            data.into(),
            v8::PropertyAttribute::NONE,
            v8::SideEffectType::HasSideEffect,
            v8::SideEffectType::HasSideEffect,
        ) != Some(true)
        {
            return Err("failed to install lazy tool description".into());
        }
    }
    let section = v8::FunctionTemplate::builder(tool_section_callback)
        .data(data.into())
        .build(scope)
        .get_function(scope)
        .ok_or_else(|| "failed to create tool section reader".to_string())?;
    set_global(scope, function.into(), "section", section.into())?;
    // Keep JSON discovery receipts compatible while allowing direct invocation.
    let to_json = v8::FunctionTemplate::builder(tool_metadata_callback)
        .data(metadata.into())
        .build(scope)
        .get_function(scope)
        .ok_or_else(|| "failed to create tool metadata serializer".to_string())?;
    set_global(scope, function.into(), "toJSON", to_json.into())?;
    let retained = v8::Global::new(scope, function);
    scope
        .get_slot_mut::<RuntimeState>()
        .ok_or_else(|| "missing runtime state".to_string())?
        .tool_functions
        .insert(tool_index, retained);
    Ok(function)
}

fn tool_metadata_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    retval.set(args.data());
}

fn tool_description_callback(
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
        throw_type_error(scope, "missing tool description");
        return;
    };
    match shared_description(scope, codex_code_mode_protocol::contract_core(&tool.description)) {
        Ok(description) => retval.set(description.into()),
        Err(error) => throw_type_error(scope, &error),
    }
}

/// Reads one named contract section locally, without a tool call. An unknown name answers with
/// the valid ones instead of throwing, so a wrong guess cannot end the cell.
fn tool_section_callback(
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
        throw_type_error(scope, "missing tool description");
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
                "This contract has no sections; .description is complete.".to_string()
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
