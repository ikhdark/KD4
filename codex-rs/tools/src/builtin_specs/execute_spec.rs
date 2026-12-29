//! Owns the specification of the `exec` tool.

use crate::FreeformTool;
use crate::FreeformToolFormat;
use crate::ToolSpec;

const EAGER_CONTRACTS_HEADING: &str = "\n\nEager nested tool contracts:";

pub fn create_code_mode_tool(
    capabilities: codex_code_mode_protocol::ExecCapabilities,
    eager_nested_tool_descriptions: &[String],
) -> ToolSpec {
    const CODE_MODE_FREEFORM_GRAMMAR: &str = r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;

    let mut description = codex_code_mode_protocol::build_exec_tool_description(capabilities);
    if !eager_nested_tool_descriptions.is_empty() {
        description.push_str(EAGER_CONTRACTS_HEADING);
        for eager_description in eager_nested_tool_descriptions {
            description.push_str("\n\n");
            description.push_str(eager_description);
        }
    }

    ToolSpec::Freeform(FreeformTool {
        name: codex_code_mode_protocol::PUBLIC_TOOL_NAME.to_string(),
        description,
        format: FreeformToolFormat {
            r#type: "grammar".to_string(),
            syntax: "lark".to_string(),
            definition: CODE_MODE_FREEFORM_GRAMMAR.to_string(),
        },
    })
}

