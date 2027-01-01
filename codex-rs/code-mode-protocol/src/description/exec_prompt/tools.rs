//! Tool discovery, the way into the reference, and lazy contracts.

pub(super) const DISCOVERY: &str = concat!(
    "Use declared tools directly. ",
    "For others, `const fn = resolve_tool(name)` returns the admitted callable or undefined. ",
    "Use `ALL_TOOL_NAMES` for exact names; no search is required to call one. ",
    "Check fn.description and the listed fn.section(name) before `await fn(args)`; never infer arguments from a name. ",
    "For a group check `resolve_tool(group,{operation})` and pass {operation, arguments}. ",
    "More: /workflows/tool_discovery.",
);

const HELPER_REFERENCE: &str = concat!(
    "Helpers. Full contracts for admitted tools are under /workflows. ",
    "Example JSON pointer: `await tools.read_file({path:\"", exec_reference_locator!(),
    "\", selectors:[{kind:\"json_pointer\", pointer:\"/workflows/processes\"}]})`. ",
    "Names: ",
);

pub(super) fn helpers(workflows: &str) -> String {
    format!("{HELPER_REFERENCE}{workflows}.")
}

const RESOLVE_TOOL_CONTRACT: &str = concat!(
    "resolve_tool(name,{operation?}) returns the admitted callable, or undefined if the tool or the operation is unavailable; a script that calls undefined gets the reason and the closest names in its error. ",
    ".description is the core contract and .section(name) a listed detail section; an unknown section returns an index or notice, not a contract. ",
    "Check numbered continuations. Namespace instructions may appear in .description or its listed guidance section. ",
    "Discovery names are not interchangeable with JavaScript property paths: invoke the returned function or the exact declared tools namespace/member. ",
    "Follow operation rules.",
);

pub(super) fn tool_discovery() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["resolve_tool", "ALL_TOOL_NAMES"],
        "resolve_tool": RESOLVE_TOOL_CONTRACT,
        "group": "For a native group pass its advertised name with {operation} to check that operation, not just the group. If callable, read its listed .section(operation) and call it with {operation, arguments}, the operation's input object inside arguments. For structured records ask the read tool for .section('structured') or .section('json_pointer'), not its entire arguments union.",
        "catalog": "ALL_TOOL_NAMES lists the admitted names, including deferred tools. Use native tool_search only when advertised, for ranked capability discovery over deferred entries. Search is not required to resolve or call an exact name."
    })
}

const LAZY_NESTED_TOOL_SCHEMA_GUIDANCE: &str = concat!(
    "Stable built-in contracts may follow; external and omitted contracts remain lazy. ",
    "Omission is not deactivation; calls still pass current authorization.",
);

pub(super) fn append_contracts(description: &mut String) {
    // The grammar is stable; callers can append eager built-in contracts to
    // this description. External inventory changes stay lazy.
    description.push_str("\n\n");
    description.push_str(LAZY_NESTED_TOOL_SCHEMA_GUIDANCE);
}
