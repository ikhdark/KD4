//! Code-mode exec contract pipeline.
//!
//! ToolSpec registration builds the public exec prompt, [`parse_exec_source`]
//! parses the optional execution pragma, and runtime metadata exposes exact nested-tool
//! declarations. Schema rendering is isolated because it changes independently of both
//! the public prompt and the execution parser.

mod contract_sections;
mod exec_prompt;
mod identifiers;
mod metadata;
mod pragma;
mod schema_ts;
mod tool_definition;

pub use contract_sections::append_to_contract_core;
pub use contract_sections::contract_core;
pub use contract_sections::contract_section;
pub use contract_sections::contract_section_names;
pub use contract_sections::first_sentence;
pub use metadata::FREEFORM_FORMAT_OPENING;
pub use metadata::RAW_BYTE_RANGES_OPENING;
pub use metadata::TOOLS_DECLARATION_OPENING;
pub(crate) use contract_sections::namespace_guidance;
pub(crate) use contract_sections::strip_namespace_guidance;
pub use exec_prompt::EXEC_REFERENCE_LOCATOR;
pub use exec_prompt::ExecCapabilities;
pub use exec_prompt::SCRIPT_RUNNING;
pub use exec_prompt::build_exec_tool_description;
pub use exec_prompt::build_wait_tool_description;
pub use exec_prompt::exec_helper_index;
pub use exec_prompt::VERIFY_FEATURE_GUIDANCE;
pub use exec_prompt::evidence_helper_guidance;
pub use crate::description::tool_definition::CodeModeToolKind;
pub use crate::description::tool_definition::EnabledToolMetadata;
pub use crate::description::tool_definition::ToolDefinition;
pub use metadata::augment_tool_definition;
pub use crate::description::identifiers::canonical_code_mode_identifier;
pub use crate::description::tool_definition::is_code_mode_nested_tool;
pub use crate::description::identifiers::normalize_code_mode_identifier;
pub use metadata::render_code_mode_tool_bundle;
pub use pragma::CODE_MODE_PRAGMA_PREFIX;
pub use pragma::parse_exec_source;
