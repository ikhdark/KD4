use crate::AppConnectorId;

const MAX_CAPABILITY_SUMMARY_DESCRIPTION_LEN: usize = 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginCapabilitySummary {
    pub config_name: String,
    pub display_name: String,
    pub description: Option<String>,
    pub has_skills: bool,
    pub mcp_server_names: Vec<String>,
    pub app_connector_ids: Vec<AppConnectorId>,
}

/// Normalizes plugin descriptions for inclusion in model-facing capability summaries.
pub fn prompt_safe_plugin_description(description: Option<&str>) -> Option<String> {
    let mut normalized = String::new();
    let mut length = 0;
    let mut pending_space = false;
    for ch in description?.chars() {
        if ch.is_whitespace() {
            pending_space = !normalized.is_empty();
            continue;
        }
        if pending_space {
            normalized.push(' ');
            length += 1;
            if length == MAX_CAPABILITY_SUMMARY_DESCRIPTION_LEN {
                break;
            }
            pending_space = false;
        }
        normalized.push(ch);
        length += 1;
        if length == MAX_CAPABILITY_SUMMARY_DESCRIPTION_LEN {
            break;
        }
    }
    (!normalized.is_empty()).then_some(normalized)
}
