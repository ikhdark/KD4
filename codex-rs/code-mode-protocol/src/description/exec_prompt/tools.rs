//! Tool discovery, the way into the reference, and lazy contracts.

use super::EXEC_REFERENCE_LOCATOR;

pub(super) const DISCOVERY: &str = r#"- The tools declared below need no lookup. For others: `const fn = resolve_tool(name)`, or `resolve_tool(group,{operation})` for one operation of a group; undefined means unavailable. `await fn(args)` calls it, a group with {operation, arguments}. fn.description is its contract and fn.section(name) a section it lists. For several names, `resolve_tools(names)` returns functions or diagnostics in order; check each. Find names with resolve_tool("tool_search"). Never infer arguments from a name."#;

pub(super) fn helpers(workflows: &str) -> String {
    format!(
        "Helpers. A name like `/workflows/processes` is a JSON pointer into `{EXEC_REFERENCE_LOCATOR}`, which holds the full contracts: \
         `await tools.read_file({{path:\"{EXEC_REFERENCE_LOCATOR}\", selectors:[{{kind:\"json_pointer\", pointer:\"/workflows/processes\"}}]}})`. \
         Names: {workflows}."
    )
}

pub(super) fn tool_discovery() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["resolve_tool", "resolve_tools", "ALL_TOOL_NAMES", "ALL_TOOLS"],
        "resolve_tool": "resolve_tool(name,{operation?,diagnostic?,expect_section?}) returns the admitted callable, or undefined if the tool or the operation is unavailable; diagnostic:true returns a diagnostic object instead of undefined. .description is the core contract and .section(name) a listed detail section; an unknown section returns an index or notice, not a contract. Check numbered continuations. Discovery names are not interchangeable with JavaScript property paths: invoke the returned function or the exact declared tools namespace/member. Follow namespace_instructions_ref and operation rules.",
        "group": "For a native group pass its advertised name with {operation} to check that operation, not just the group. If callable, read its listed .section(operation) and call it with {operation, arguments}, the operation's input object inside arguments. For structured records ask the read tool for .section('structured') or .section('json_pointer'), not its entire arguments union.",
        "expect_section": "resolve_tool(name,{expect_section:{name:section,text:expected}}) returns the callable only if the admitted section equals text exactly. A changed or missing section returns {status,name,section,observed}, an unavailable tool a diagnostic. The section name must be nonempty.",
        "resolve_tools": "resolve_tools(names) takes 1–64 nonempty exact names and returns callables or unavailable diagnostics in the same order, repeats included. Check typeof each result === 'function' before use.",
        "catalog": "ALL_TOOL_NAMES lists the names and ALL_TOOLS the entries of the tools admitted to this cell. Find others with resolve_tool('tool_search')."
    })
}

const LAZY_NESTED_TOOL_SCHEMA_GUIDANCE: &str = r#"Stable built-in contracts may follow; external and omitted contracts remain lazy. Omission is not deactivation: resolve known exact names locally; calls still pass current authorization."#;

pub(super) fn append_contracts(description: &mut String) {
    // The grammar is stable; callers can append eager built-in contracts to
    // this description. External inventory changes stay lazy.
    description.push_str("\n\n");
    description.push_str(LAZY_NESTED_TOOL_SCHEMA_GUIDANCE);
}
