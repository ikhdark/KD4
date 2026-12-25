//! Tool discovery, direct-only routing, and lazy contracts.

pub(super) const DISCOVERY: &str = concat!(
    r#"- Deferred tools: ALL_TOOL_NAMES/ALL_TOOLS or resolve_tool("tool_search"); resolve_tool(name) returns a callable or `undefined` if unavailable; check before use. "#,
    r#"For several exact names, resolve_tools(names) returns callables or unavailable diagnostics in order; check each before use. "#,
    r#"On a callable, `.description` is its core contract and `.section(name)` returns a listed detail section. "#,
    r#"For a declared section, `resolve_tool(name,{expect_section:{name:section,text:expected}})` returns a callable only on exact match, otherwise a diagnostic. "#,
    r#"Use the eager contracts below for ordinary calls; do not rediscover or print already-declared contracts. "#,
    r#"Invoke the returned function (const fn = resolve_tool(name); await fn(args)) or the exact declared tools namespace/member; discovery names are not interchangeable with JavaScript property paths. "#,
    r#"For a native group, use its advertised name with `const fn = resolve_tool(name,{operation})` to check that operation, not just the group. "#,
    r#"If callable, use its listed `.section(operation)` for the branch and pass `{operation, arguments}` with the operation's input object inside `arguments`. "#,
    r#"An unknown section returns an index or notice, not a contract. "#,
    r#"Check numbered continuations. "#,
    r#"For structured records, ask the read tool for `.section("structured")` or `.section("json_pointer")`, not its entire arguments union. "#,
    r#"Resolve known followups in-cell; never infer arguments from names. "#,
    r#"Follow namespace_instructions_ref and operation rules."#,
);

pub(super) const HELPERS: &str = concat!(
    "Helpers (for an on-demand capability index, read `",
    exec_reference_locator!(),
    "`; for native tool contracts, use `resolve_tool`):",
);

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

pub(super) fn append_contracts(description: &mut String, direct_only_tool_names: &[String]) {
    description.push_str(concat!(
        "\n- In `",
        exec_reference_locator!(),
        "` use json_pointer under /workflows: declared_workflows for run_graph/plan, batch_workflows for settled recipes, processes for finish_stdin.\n",
        "- For update_plan proof fields use its inventory section.",
    ));
    if !direct_only_tool_names.is_empty() {
        description.push_str("\n\nDirect-only tools omitted from `ALL_TOOLS`: ");
        for (index, name) in direct_only_tool_names.iter().enumerate() {
            if index > 0 {
                description.push_str(", ");
            }
            description.push('`');
            description.push_str(name);
            description.push('`');
        }
        description.push_str(". Call these through their direct model tool interface using the schema advertised there, not through `exec`.");
    }
    // The grammar is stable; callers can append eager built-in contracts to
    // this description. External inventory changes stay lazy.
    description.push_str("\n\n");
    description.push_str(LAZY_NESTED_TOOL_SCHEMA_GUIDANCE);
}
