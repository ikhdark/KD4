//! Evaluating the cell's main module.

mod compile_errors;

use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::REGEX_ESCAPES_CORRECTED_NOTICE;

use super::RuntimeState;
use super::value::value_to_error_text;
pub(super) use crate::runtime::host_response::resolve_notification_response;
pub(super) use crate::runtime::host_response::resolve_tool_response;
use compile_errors::compile_error_hint;
use compile_errors::compile_error_location;
use compile_errors::missing_closer;

const CHECK_GROUPING: &str = "Check the grouping; no corrected code was run.";
const ONE_BACKSLASH: &str = "A regex literal takes one backslash.";

// Child modules log under this module's path, so existing log filters keep matching.
pub(super) const LOG_TARGET: &str = module_path!();

const MAIN_MODULE: &str = "exec_main.mjs";
const INVALID_REGEX: &str = "SyntaxError: Invalid regular expression: ";
const ILLEGAL_RETURN: &str = "SyntaxError: Illegal return statement";

pub(super) fn evaluate_main_module(
    scope: &mut v8::PinScope<'_, '_>,
    source_text: &str,
) -> Result<Option<v8::Global<v8::Promise>>, String> {
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let source = v8::String::new(&tc, source_text)
        .ok_or_else(|| "failed to allocate exec source".to_string())?;
    let origin = script_origin(&mut tc, MAIN_MODULE, 0)?;
    let mut source = v8::script_compiler::Source::new(source, Some(&origin));
    let mut module = v8::script_compiler::compile_module(&tc, &mut source);
    if module.is_none() {
        module = compile_with_single_escapes(&mut tc, source_text);
        if module.is_none()
            && let Some(exception) = tc.exception()
            && value_to_error_text(&mut tc, exception).lines().next() == Some(ILLEGAL_RETURN)
        {
            module = compile_as_function_body(&mut tc, source_text);
        }
        if module.is_some() {
            // The rejected text is no longer this cell's program or its error.
            tc.reset();
        }
    }
    let module = module.ok_or_else(|| {
        // A compile error has no stack frame (audit 2026-10-28 #5); name where
        // the parser stopped, as a runtime frame would.
        let offset = tc.message().and_then(|message| usize::try_from(message.get_start_position()).ok());
        let location = tc.message().and_then(|message| {
            let line = message.get_line_number(&tc)?;
            Some(compile_error_location(line, message.get_start_column(), source_text))
        });
        let mut text = tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| super::value::UNKNOWN_EXCEPTION.to_string());
        let hint = text.lines().next().and_then(compile_error_hint);
        text.push_str(&location.unwrap_or_default());
        if let Some(hint) = hint {
            text.push('\n');
            text.push_str(hint);
        } else if let Some(offset) = offset
            && let Some(closing) = missing_closer(&mut tc, source_text, offset, &text)
        {
            text.push_str(&format!(
                "\nInserting `{closing}` immediately before the caret parses as a module. {CHECK_GROUPING}"
            ));
        }
        text
    })?;
    module
        .instantiate_module(&tc, resolve_module_callback)
        .ok_or_else(|| {
            tc.exception()
                .map(|exception| value_to_error_text(&mut tc, exception))
                .unwrap_or_else(|| super::value::UNKNOWN_EXCEPTION.to_string())
        })?;
    let result = match module.evaluate(&tc) {
        Some(result) => result,
        None => {
            if exit_requested(&tc) {
                return Ok(None);
            }
            if let Some(exception) = tc.exception() {
                return Err(value_to_error_text(&mut tc, exception));
            }
            return Err(super::value::UNKNOWN_EXCEPTION.to_string());
        }
    };
    tc.perform_microtask_checkpoint();

    if result.is_promise() {
        let promise = v8::Local::<v8::Promise>::try_from(result)
            .map_err(|_| "failed to read exec promise".to_string())?;
        return Ok(Some(v8::Global::new(&tc, promise)));
    }

    Ok(None)
}

/// Compile a rejected cell whose regex literals carry the doubled escapes of a
/// quoted string. Nothing has run, the text was not a program, and only that
/// one reading is tried, so this never chooses between valid edits. The cell
/// output names every literal that was read this way.
fn compile_with_single_escapes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source_text: &str,
) -> Option<v8::Local<'s, v8::Module>> {
    const MAX_LITERALS: usize = 16;
    // Most rejected cells have no doubled escape; keep their failure path as is.
    if source_text.len() > 128 * 1024 || !source_text.contains(r"\\") {
        return None;
    }
    let mut source = source_text.encode_utf16().collect::<Vec<_>>();
    let mut readings = Vec::new();
    while readings.len() <= MAX_LITERALS {
        let tc = std::pin::pin!(v8::TryCatch::new(scope));
        let mut tc = tc.init();
        let candidate = v8::String::new_from_two_byte(&tc, &source, v8::NewStringType::Normal)?;
        let origin = script_origin(&mut tc, MAIN_MODULE, 0).ok()?;
        let mut candidate = v8::script_compiler::Source::new(candidate, Some(&origin));
        if let Some(module) = v8::script_compiler::compile_module(&tc, &mut candidate) {
            let state = tc.get_slot_mut::<RuntimeState>()?;
            // A later failure must keep the text that ran as its draft.
            state.edit_source = String::from_utf16(&source).ok();
            state.emit_output(FunctionCallOutputContentItem::InputText {
                text: format!(
                    "{REGEX_ESCAPES_CORRECTED_NOTICE}{}. {ONE_BACKSLASH}",
                    readings.join("; ")
                ),
            });
            return Some(module);
        }
        // Each literal may carry the same slip. Any other error means the cell
        // needs its author, who should see the original source's diagnostic.
        // A doubled `\\/` instead ends its literal, so V8 rejects what follows.
        let exception = tc.exception()?;
        let invalid_regex = value_to_error_text(&mut tc, exception).starts_with(INVALID_REGEX);
        let message = tc.message()?;
        let rejected = usize::try_from(message.get_start_position()).ok()?;
        let offset = if invalid_regex {
            rejected
        } else {
            super::regex_escapes::literal_closed_early(&source, rejected)?
        };
        let line = message.get_line_number(&tc)?;
        // Both offsets are on one line.
        let column = message.get_start_column() + 1 - (rejected - offset);
        let repaired = super::regex_escapes::repair_literal(&source, offset)?;
        readings.push(format!("exec_main.mjs:{line}:{column} {}", repaired.description));
        source = repaired.source;
    }
    None
}

/// Compile a cell rejected for a top-level `return` as the body of an awaited
/// function. Nothing has run. The function opens on the first
/// source line, so later errors keep the cell's own lines and columns. A
/// returned value has no other reader, so it is printed instead of lost.
fn compile_as_function_body<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source_text: &str,
) -> Option<v8::Local<'s, v8::Module>> {
    const OPEN: &str = "const __codex_cell = [async () => {";
    const CLOSE: &str = "\n}], __codex_returned = await __codex_cell[0](); if (__codex_returned !== undefined) text(__codex_returned);";
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let wrapped = v8::String::new(&tc, &format!("{OPEN}{source_text}{CLOSE}"))?;
    let origin = script_origin(&mut tc, MAIN_MODULE, -(OPEN.len() as i32)).ok()?;
    let mut wrapped = v8::script_compiler::Source::new(wrapped, Some(&origin));
    v8::script_compiler::compile_module(&tc, &mut wrapped)
}

pub(super) fn exit_requested(scope: &v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<RuntimeState>()
        .map(|state| state.exit_requested)
        .unwrap_or(false)
}

fn script_origin<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    resource_name_: &str,
    first_line_column: i32,
) -> Result<v8::ScriptOrigin<'s>, String> {
    let resource_name = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate script origin".to_string())?;
    let source_map_url = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate source map url".to_string())?;
    Ok(v8::ScriptOrigin::new(
        scope,
        resource_name.into(),
        0,
        first_line_column,
        true,
        0,
        Some(source_map_url.into()),
        true,
        false,
        true,
        None,
    ))
}

fn resolve_module_callback<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
    _referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    v8::callback_scope!(unsafe scope, context);
    let specifier = specifier.to_rust_string_lossy(scope);
    resolve_module(scope, &specifier)
}

pub(super) fn dynamic_import_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    _resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let specifier = specifier.to_rust_string_lossy(scope);
    let resolver = v8::PromiseResolver::new(scope)?;

    match resolve_module(scope, &specifier) {
        Some(module) => {
            if module.get_status() == v8::ModuleStatus::Uninstantiated
                && module
                    .instantiate_module(scope, resolve_module_callback)
                    .is_none()
            {
                let error = v8::String::new(scope, "failed to instantiate module")
                    .map(Into::into)
                    .unwrap_or_else(|| v8::undefined(scope).into());
                resolver.reject(scope, error);
                return Some(resolver.get_promise(scope));
            }
            if matches!(
                module.get_status(),
                v8::ModuleStatus::Instantiated | v8::ModuleStatus::Evaluated
            ) && module.evaluate(scope).is_none()
            {
                let error = v8::String::new(scope, "failed to evaluate module")
                    .map(Into::into)
                    .unwrap_or_else(|| v8::undefined(scope).into());
                resolver.reject(scope, error);
                return Some(resolver.get_promise(scope));
            }
            let namespace = module.get_module_namespace();
            resolver.resolve(scope, namespace);
            Some(resolver.get_promise(scope))
        }
        None => {
            let error = v8::String::new(scope, "unsupported import in exec")
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into());
            resolver.reject(scope, error);
            Some(resolver.get_promise(scope))
        }
    }
}

fn resolve_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: &str,
) -> Option<v8::Local<'s, v8::Module>> {
    if let Some(message) =
        v8::String::new(scope, &format!("Unsupported import in exec: {specifier}"))
    {
        scope.throw_exception(message.into());
    } else {
        scope.throw_exception(v8::undefined(scope).into());
    }
    None
}
