//! Tool discovery, direct-only routing, and lazy contracts.

pub(super) const DISCOVERY: &str = r#"- Deferred tools: ALL_TOOL_NAMES/ALL_TOOLS or resolve_tool("tool_search"); resolve_tool(name) returns a callable or `undefined` if unavailable; check before use. On a callable, `.description` is its core contract and `.section(name)` returns a listed detail section. For a declared section, `resolve_tool(name,{expect_section:{name:section,text:expected}})` returns a callable only on exact match, otherwise a diagnostic. Use the eager contracts below for ordinary calls; do not rediscover or print already-declared contracts. Invoke the returned function (const fn = resolve_tool(name); await fn(args)) or the exact declared tools namespace/member; discovery names are not interchangeable with JavaScript property paths. For a native group, resolve its advertised group name and pass `{operation, arguments}`, with the operation's input object inside `arguments`. For structured records, ask the read tool for `.section("structured")` or `.section("json_pointer")`, not its entire arguments union. Resolve known followups in-cell; never infer arguments from names. Follow namespace_instructions_ref and operation rules."#;

pub(super) const HELPERS: &str = r#"Helpers (for an on-demand capability index, read `context:exec-reference`; for native tool contracts, use `resolve_tool`):"#;

const LAZY_NESTED_TOOL_SCHEMA_GUIDANCE: &str = r#"Stable built-in contracts may follow; external and omitted contracts remain lazy. Omission is not deactivation: resolve known exact names locally; calls still pass current authorization."#;

pub(super) fn append_contracts(description: &mut String, direct_only_tool_names: &[String]) {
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
