//! Compare bounded candidate snapshots supplied by the private plan preview closure.

use codex_tool_artifacts::source::code_sections::SyntaxAdvisories;

use crate::runtime::value::bounded_string;

pub(super) fn preview_syntax(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(rows) = v8::Local::<v8::Array>::try_from(args.get(0)) else { return };
    let mut syntax = SyntaxAdvisories::default();
    let mut reports = Vec::new();
    // The plan limits the row count. Also bound copies here independently
    // of the caller, including paths echoed by the advisory owner.
    let mut path_bytes = 128 * 1024;
    for index in 0..rows.length().min(256) {
        let Some(row) = rows.get_index(scope, index)
            .and_then(|value| v8::Local::<v8::Array>::try_from(value).ok())
        else { break };
        let field = |index| {
            v8::Local::<v8::String>::try_from(row.get_index(scope, index)?).ok()
        };
        let (Some(path), Some(before), Some(after)) = (field(0), field(1), field(2)) else { break };
        let Ok(path) = bounded_string(scope, path, path_bytes) else { break };
        path_bytes -= path.len();
        let before = bounded_string(scope, before, SyntaxAdvisories::MAX_SOURCE_BYTES).ok();
        let after = bounded_string(scope, after, SyntaxAdvisories::MAX_SOURCE_BYTES).ok();
        reports.push(syntax.compare(&path, &path, before.as_deref(), after.as_deref()));
    }
    if let Ok(json) = serde_json::to_string(&reports)
        && let Some(encoded) = v8::String::new(scope, &json)
        && let Some(value) = v8::json::parse(scope, encoded)
    {
        retval.set(value);
    }
}
