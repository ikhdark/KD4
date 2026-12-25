use codex_tools::JsonSchema;
use codex_tools::LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME;
use codex_tools::REQUEST_PLUGIN_INSTALL_TOOL_NAME;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;

use super::RequestPluginInstallHandler;

const DISCOVERED_PLUGIN_ID_DESCRIPTION: &str = "Plugin id to suggest.";
const RECOMMENDED_PLUGIN_ID_DESCRIPTION: &str =
    "The parenthesized plugin ID from the `<recommended_plugins>` list.";
const REQUEST_RECOMMENDED_PLUGIN_DESCRIPTION: &str = "# Suggest a recommended plugin installation\n\n\
     Use this tool only when all of the following are true:\n\
     - The user explicitly asks to use a specific plugin that is not already available in the current context or active `tools` list.\n\
     - Tool search is unavailable, or it has already been exhausted and did not find or make the requested tool callable.\n\
     - The plugin is listed in `<recommended_plugins>`.\n\n\
     Do not use it for adjacent capabilities, broad recommendations, or plugins that merely seem useful. \
     Briefly explain why the plugin can help with the current request in `suggest_reason`.";
const PLUGIN_INSTALL_NOT_PARALLEL: &str =
    "\n\nIMPORTANT: DO NOT call this tool in parallel with other tools.";
const PLUGIN_INSTALL_SUGGEST_REASON_DESCRIPTION: &str =
    "Concise one-line user-facing reason why this plugin can help with the current request.";

fn request_discovered_plugin_description() -> String {
    format!(
        "# Request plugin install\n\n\
         Use this tool only after `{LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME}` returns a plugin that exactly matches the user's explicit request.\n\n\
         Do not use it for adjacent capabilities, broad recommendations, or tools that merely seem useful. \
         Pass the returned `id` as `tool_id`."
    )
}

impl RequestPluginInstallHandler {
    fn id_field(&self) -> &'static str {
        match self {
            Self::OnDemand => "tool_id",
            Self::Recommended(_) => "plugin_id",
        }
    }

    pub(super) fn unknown_plugin_message(&self) -> String {
        let source = match self {
            Self::OnDemand => format!(
                "the discoverable tools returned by {LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME}"
            ),
            Self::Recommended(_) => "the entries in the <recommended_plugins> list".to_string(),
        };
        format!("{} must match one of {source}", self.id_field())
    }
}

pub(super) fn create_request_plugin_install_tool(handler: &RequestPluginInstallHandler) -> ToolSpec {
    let (id_description, mut description) = match handler {
        RequestPluginInstallHandler::OnDemand => (
            DISCOVERED_PLUGIN_ID_DESCRIPTION,
            request_discovered_plugin_description(),
        ),
        RequestPluginInstallHandler::Recommended(_) => (
            RECOMMENDED_PLUGIN_ID_DESCRIPTION,
            REQUEST_RECOMMENDED_PLUGIN_DESCRIPTION.to_string(),
        ),
    };
    description.push_str(PLUGIN_INSTALL_NOT_PARALLEL);
    let id = handler.id_field().to_string();
    let properties = BTreeMap::from([
        (id.clone(), JsonSchema::string(Some(id_description.to_string()))),
        (
            "suggest_reason".to_string(),
            JsonSchema::string(Some(PLUGIN_INSTALL_SUGGEST_REASON_DESCRIPTION.to_string())),
        ),
    ]);
    let required = vec![id, "suggest_reason".to_string()];

    ToolSpec::Function(ResponsesApiTool {
        name: REQUEST_PLUGIN_INSTALL_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(required), Some(false.into())),
        output_schema: None,
    })
}

