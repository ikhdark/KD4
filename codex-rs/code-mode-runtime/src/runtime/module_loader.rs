use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::REGEX_ESCAPES_CORRECTED_NOTICE;
use serde_json::Value as JsonValue;

use super::RuntimeState;
use super::value::json_to_v8;
use super::value::value_to_error_text;

const INVALID_REGEX: &str = "SyntaxError: Invalid regular expression: ";

pub(super) fn evaluate_main_module(
    scope: &mut v8::PinScope<'_, '_>,
    source_text: &str,
) -> Result<Option<v8::Global<v8::Promise>>, String> {
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let source = v8::String::new(&tc, source_text)
        .ok_or_else(|| "failed to allocate exec source".to_string())?;
    let origin = script_origin(&mut tc, "exec_main.mjs")?;
    let mut source = v8::script_compiler::Source::new(source, Some(&origin));
    let mut module = v8::script_compiler::compile_module(&tc, &mut source);
    if module.is_none() {
        module = compile_with_single_escapes(&mut tc, source_text);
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
                "\nInserting `{closing}` immediately before the caret parses as a module. Check the grouping; no corrected code was run."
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
        let origin = script_origin(&mut tc, "exec_main.mjs").ok()?;
        let mut candidate = v8::script_compiler::Source::new(candidate, Some(&origin));
        if let Some(module) = v8::script_compiler::compile_module(&tc, &mut candidate) {
            let state = tc.get_slot_mut::<RuntimeState>()?;
            // A later failure must keep the text that ran as its draft.
            state.edit_source = String::from_utf16(&source).ok();
            state.emit_output(FunctionCallOutputContentItem::InputText {
                text: format!(
                    "{REGEX_ESCAPES_CORRECTED_NOTICE}{}. A regex literal takes one backslash.",
                    readings.join("; ")
                ),
            });
            return Some(module);
        }
        // Each literal may carry the same slip. Any other error means the cell
        // needs its author, who should see the original source's diagnostic.
        let exception = tc.exception()?;
        if !value_to_error_text(&mut tc, exception).starts_with(INVALID_REGEX) {
            return None;
        }
        let message = tc.message()?;
        let offset = usize::try_from(message.get_start_position()).ok()?;
        let line = message.get_line_number(&tc)?;
        let column = message.get_start_column() + 1;
        let repaired = super::regex_escapes::repair_literal(&source, offset)?;
        readings.push(format!("exec_main.mjs:{line}:{column} {}", repaired.description));
        source = repaired.source;
    }
    None
}

/// Verify a local diagnostic with the same parser, not a bracket counter
/// (strings, regex literals and template expressions have different rules).
/// Never instantiate a candidate or silently choose between valid edits.
fn missing_closer(
    scope: &mut v8::PinScope<'_, '_>,
    source: &str,
    offset: usize,
    error: &str,
) -> Option<char> {
    let token = match error.lines().next()? {
        "SyntaxError: Unexpected token ')'" => ')',
        "SyntaxError: Unexpected token ']'" => ']',
        "SyntaxError: Unexpected token '}'" => '}',
        _ => return None,
    };
    if source.len() > 128 * 1024 {
        return None;
    }
    let mut units = source.encode_utf16().collect::<Vec<_>>();
    if units.get(offset).copied()? != token as u16 {
        return None;
    }
    units.insert(offset, 0);
    let mut found = None;
    for closing in [')', ']', '}'] {
        if closing == token {
            continue;
        }
        units[offset] = closing as u16;
        let tc = std::pin::pin!(v8::TryCatch::new(scope));
        let mut tc = tc.init();
        let candidate = v8::String::new_from_two_byte(&tc, &units, v8::NewStringType::Normal)?;
        let origin = script_origin(&mut tc, "exec_main.mjs").ok()?;
        let mut candidate = v8::script_compiler::Source::new(candidate, Some(&origin));
        if v8::script_compiler::compile_module(&tc, &mut candidate).is_some()
            && found.replace(closing).is_some()
        {
            return None;
        }
    }
    found
}

fn compile_error_hint(message: &str) -> Option<&'static str> {
    if message == "SyntaxError: Illegal return statement" {
        return Some("This cell is an ES module. Use if/else to guard the remaining work, or return inside an awaited async function.");
    }
    // Literals with one possible reading have already compiled. Explain the rest
    // from V8's diagnostic without rewriting or re-evaluating the cell.
    let regex = message.strip_prefix(INVALID_REGEX)?;
    match regex {
        _ if regex == "missing /" || regex.contains(r"\\[") => Some(
            r"Check the closing / and any open character class. In a regex literal, \[ matches [; \\[ can open a class that hides the closing /.",
        ),
        _ if regex.contains(r"\\(") || regex.contains(r"\\)") => Some(
            r"In a regex literal, \( and \) match parentheses. Outside a class, \\( matches a backslash and opens a group.",
        ),
        _ if regex.ends_with("(/: Unterminated group") => Some(
            r"Check the / after the opening parenthesis. An unescaped / ends a regex literal; use \/\/ to match //.",
        ),
        _ => None,
    }
}

/// `exec_main.mjs:line:column` plus a bounded excerpt of the line with a caret.
fn compile_error_location(line: usize, utf16_column: usize, source: &str) -> String {
    const CONTEXT_CHARS: usize = 80;
    // Find the reported line in the existing source using JavaScript line
    // terminators. CRLF is one terminator. Don't scan past the visible suffix.
    let is_line_end = |ch| matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}');
    let mut source_chars = source.chars().peekable();
    for _ in 1..line {
        match source_chars.find(|&ch| is_line_end(ch)) {
            Some('\r') if source_chars.peek() == Some(&'\n') => {
                source_chars.next();
            }
            Some(_) => {}
            None => break,
        }
    }
    let mut chars = source_chars.take_while(|&ch| !is_line_end(ch)).peekable();
    // Keep V8's UTF-16 location and align the caret to a complete scalar,
    // including when the reported column falls inside a surrogate pair.
    let mut remaining = utf16_column;
    let mut prefix = std::collections::VecDeque::with_capacity(CONTEXT_CHARS);
    while let Some(&ch) = chars.peek() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            break;
        };
        remaining = next;
        chars.next();
        if prefix.len() == CONTEXT_CHARS {
            prefix.pop_front();
        }
        prefix.push_back(ch);
    }
    let caret = " ".repeat(prefix.len());
    let excerpt: String = prefix.into_iter().chain(chars.take(CONTEXT_CHARS)).collect();
    format!(
        "\n    at exec_main.mjs:{line}:{}\n{excerpt}\n{caret}^",
        utf16_column + 1,
    )
}

pub(super) fn exit_requested(scope: &v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<RuntimeState>()
        .map(|state| state.exit_requested)
        .unwrap_or(false)
}

#[derive(Debug)]
pub(super) enum ToolResponseSettlement {
    Completed,
    Failed,
    CompletedAfterDeadline,
}

pub(super) fn resolve_tool_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: String,
    response: Result<JsonValue, String>,
    completed_result: Option<JsonValue>,
) -> Result<Option<(String, ToolResponseSettlement)>, String> {
    let (resolver, tool_name) = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
        state.pending_tool_calls.remove(&id)
    }
    .ok_or_else(|| format!("unknown tool call `{id}`"))?;
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.causal.result_received();
    }
    let transport_success = response.is_ok();
    let completed_after_deadline = completed_result.is_some();
    tracing::info!(
        event.name = "codex.code_mode_nested_tool.runtime_receipt",
        runtime_tool_call_id = %id,
        tool_name = %tool_name,
        transport_success,
        "runtime received nested result before resolving JavaScript promise"
    );

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let resolver = v8::Local::new(&tc, &resolver);
    let settled = match response {
        Ok(result) => {
            let value = super::output_projection::tool_result_to_v8(&mut tc, &result, &tool_name, &id)?;
            resolver.resolve(&tc, value)
        }
        Err(error_text) => {
            let value = super::value::error_value(&mut tc, &error_text);
            if let Some(result) = completed_result {
                // A late receipt is not evidence of rollback. Keep exact
                // completed evidence on the same canonical Error.results path
                // used by graph recovery, without reporting timely success.
                let results = serde_json::json!({"completed": {
                    "status": super::receipt_status::BatchStatus::Rejected, "value": result,
                    "reason": "completed after the nested deadline", "retry_safe": false
                }});
                let results = json_to_v8(&mut tc, &results)
                    .ok_or_else(|| "failed to serialize late tool evidence".to_string())?;
                let key = v8::String::new(&tc, "results")
                    .ok_or_else(|| "failed to allocate late evidence key".to_string())?;
                let object = value.to_object(&tc)
                    .ok_or_else(|| "failed to construct late tool error".to_string())?;
                if object.create_data_property(&tc, key.into(), results) != Some(true) {
                    return Err("failed to attach completed evidence to late tool error".to_string());
                }
            }
            resolver.reject(&tc, value)
        }
    };
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| super::value::UNKNOWN_EXCEPTION.to_string()));
    }
    if settled != Some(true) {
        return Ok(None);
    }
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record("nested_promise_settled", "", "", &id,
            serde_json::json!({"transport_success":transport_success, "completed_after_deadline":completed_after_deadline,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
    tracing::info!(
        event.name = "codex.code_mode_nested_tool.promise_settled",
        runtime_tool_call_id = %id,
        tool_name = %tool_name,
        "nested result promise settled; JavaScript continuation has not yet run"
    );
    let outcome = if transport_success {
        ToolResponseSettlement::Completed
    } else if completed_after_deadline {
        ToolResponseSettlement::CompletedAfterDeadline
    } else {
        ToolResponseSettlement::Failed
    };
    Ok(Some((id, outcome)))
}

pub(super) fn resolve_notification_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: &str,
    response: Result<(), String>,
) -> Result<(), String> {
    let resolver = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
        state.pending_notifications.remove(id)
    }
    .ok_or_else(|| format!("unknown notification `{id}`"))?;

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let resolver = v8::Local::new(&tc, &resolver);
    match response {
        Ok(()) => {
            let value = v8::undefined(&tc);
            resolver.resolve(&tc, value.into());
        }
        Err(error_text) => {
            let value = super::value::error_value(&mut tc, &error_text);
            resolver.reject(&tc, value);
        }
    }
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| super::value::UNKNOWN_EXCEPTION.to_string()));
    }
    Ok(())
}

fn script_origin<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    resource_name_: &str,
) -> Result<v8::ScriptOrigin<'s>, String> {
    let resource_name = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate script origin".to_string())?;
    let source_map_url = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate source map url".to_string())?;
    Ok(v8::ScriptOrigin::new(
        scope,
        resource_name.into(),
        0,
        0,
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
