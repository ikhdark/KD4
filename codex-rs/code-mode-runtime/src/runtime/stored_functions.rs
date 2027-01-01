//! Functions as stored values: their source is kept and compiled again on load.

use serde_json::Value as JsonValue;

use super::module_loader::MAIN_MODULE;
use super::output_projection::json_codec;

/// Resource name of a loaded function in a stack trace, followed by its key.
pub(super) const RESOURCE_PREFIX: &str = "store:";
const UNNAMED_RESOURCE: &str = "store:function";
const MAX_RESOURCE_KEY_BYTES: usize = 128;

/// The record lives in the stored presentation, which only the host writes.
/// Stored data, however it is spelled, never becomes code on load.
const RECORD_KEY: &str = "storedFunction";

// Cells are modules and so is the code inside them. Keep a loaded function strict.
const OPEN: &str = "\"use strict\";(";
const CLOSE: &str = "\n)";

const NO_REUSABLE_SOURCE: &str =
    "store keeps arrow functions and function expressions. Wrap a method or class in an arrow function.";
const NOT_FROM_A_CELL: &str =
    "store keeps functions written in a cell. Built-in helpers are available in every cell; call them inside an arrow function.";
const OWN_SOURCE_ONLY: &str = concat!(
    "\nHint: a stored function keeps only its own source, not variables of the cell that stored it. ",
    "Pass the value as an argument or load() it inside the function.",
);

pub(super) enum Captured {
    /// Not a function with source of its own. The JSON path decides.
    Data,
    Source(String),
    Refused(&'static str),
    /// Over the remaining session storage. The quota owner reports it.
    TooLarge,
}

/// A record beside the source text. Earlier builds skip it and load the source as a string.
pub(super) fn record() -> JsonValue {
    serde_json::json!([{ (RECORD_KEY): true, "path": [] }])
}

pub(super) fn is_record(presentation: &JsonValue) -> bool {
    presentation[0][RECORD_KEY] == true
}

pub(super) fn capture(
    scope: &mut v8::PinScope<'_, '_>,
    key: &str,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Captured {
    let Ok(function) = v8::Local::<v8::Function>::try_from(value) else {
        return Captured::Data;
    };
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    // The projector holds the original Function.prototype.toString, so a
    // replaced one cannot substitute other text.
    let source = json_codec(&mut tc, value, "function_source")
        .and_then(|source| v8::Local::<v8::String>::try_from(source).ok());
    let Some(source) = source else {
        return Captured::Data;
    };
    if source.utf8_length(&tc) > max_bytes {
        return Captured::TooLarge;
    }
    let source = source.to_rust_string_lossy(&tc);
    // Nested tools and native helpers have no source. Tool callables still
    // store their name and description as before.
    if source.ends_with("{ [native code] }") {
        return Captured::Data;
    }
    // Helpers written in JavaScript do have source, but it needs the bootstrap
    // scope that built them. Only the text of a cell can run again by itself.
    let written_in_cell = function.get_script_origin(&tc).resource_name().is_some_and(|name| {
        let name = name.to_rust_string_lossy(&tc);
        name == MAIN_MODULE || name.starts_with(RESOURCE_PREFIX)
    });
    if !written_in_cell {
        return Captured::Refused(NOT_FROM_A_CELL);
    }
    // A method or accessor is not an expression, and a class cannot be called.
    let class = source.strip_prefix("class").is_some_and(|rest| {
        !rest.starts_with(|next: char| next.is_alphanumeric() || matches!(next, '_' | '$'))
            && !rest.trim_start().starts_with("=>")
    });
    if class || compile(&mut tc, key, &source).is_none() {
        return Captured::Refused(NO_REUSABLE_SOURCE);
    }
    Captured::Source(source)
}

/// Evaluates the function expression. This creates the function and runs none of its body.
pub(super) fn compile<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: &str,
    source: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let text = v8::String::new(scope, &format!("{OPEN}{source}{CLOSE}"))?;
    let name = v8::String::new(scope, &resource_name(key))?;
    // Lines and columns in an error count within the function itself.
    let origin = v8::ScriptOrigin::new(
        scope, name.into(), 0, -(OPEN.len() as i32), false, 0, None, false, false, false, None,
    );
    let function = v8::Script::compile(scope, text, Some(&origin))?.run(scope)?;
    function.is_function().then_some(function)
}

fn resource_name(key: &str) -> String {
    // Keep the name readable back from a stack frame.
    if key.len() <= MAX_RESOURCE_KEY_BYTES
        && key.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'(' | b')'))
    {
        format!("{RESOURCE_PREFIX}{key}")
    } else {
        UNNAMED_RESOURCE.to_owned()
    }
}

/// A stored function that reads a variable of the cell it came from.
pub(super) fn missing_variable_hint(error: &str) -> Option<&'static str> {
    let mut lines = error.lines();
    let undefined = lines.next().is_some_and(|line| {
        line.starts_with("ReferenceError: ") && line.ends_with(" is not defined")
    });
    (undefined && lines.next().is_some_and(|frame| frame.contains(RESOURCE_PREFIX)))
        .then_some(OWN_SOURCE_ONLY)
}
