//! Owns which settings a repository's own config is not allowed to choose.

use codex_utils_absolute_path::AbsolutePathBuf;
use toml::Value as TomlValue;

use crate::CONFIG_TOML_FILE;

// Project-local config comes from repository contents, so it should not get to
// choose where a user's credentials are sent or which local commands are run.
// These settings are still supported from user, system, managed, and runtime
// config layers.
const PROJECT_LOCAL_CONFIG_DENYLIST: &[&str] = &["openai_base_url", "chatgpt_base_url", "otel"];

pub(super) fn sanitize_project_config(config: &mut TomlValue) -> Vec<String> {
    let Some(table) = config.as_table_mut() else {
        return Vec::new();
    };

    let mut ignored_keys = Vec::new();
    for key in PROJECT_LOCAL_CONFIG_DENYLIST {
        if table.remove(*key).is_some() {
            ignored_keys.push((*key).to_string());
        }
    }
    // Lock replay replaces ordinary layers with authoritative user contents.
    // Repository provenance must never select that replacement (or its output).
    if let Some(debug) = table.get_mut("debug").and_then(TomlValue::as_table_mut)
        && debug.remove("config_lockfile").is_some()
    {
        ignored_keys.push("debug.config_lockfile".to_string());
    }

    ignored_keys
}

pub(super) fn project_ignored_config_keys_warning(
    dot_codex_folder: &AbsolutePathBuf,
    ignored_keys: &[String],
) -> String {
    let config_path = dot_codex_folder.join(CONFIG_TOML_FILE);
    let ignored_keys = ignored_keys.join(", ");
    format!(
        concat!(
            "Ignored unsupported project-local config keys in {config_path}: {ignored_keys}. ",
            "If you want these settings to apply, manually set them in your ",
            "user-level config.toml."
        ),
        config_path = config_path.display(),
        ignored_keys = ignored_keys,
    )
}
