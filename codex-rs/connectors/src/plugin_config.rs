use codex_plugin::AppConnectorId;
use codex_plugin::AppDeclaration;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginAppFile {
    #[serde(default)]
    apps: IndexMap<String, Value>,
}

/// The readable declarations, and a message for each one that is not.
#[derive(Debug, Default)]
pub struct PluginAppDeclarations {
    pub apps: Vec<AppDeclaration>,
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PluginAppConfig {
    id: String,
    category: Option<String>,
    #[serde(default)]
    required: bool,
}

/// Parses connector declarations from a plugin app configuration file.
pub fn parse_plugin_app_config(contents: &str) -> serde_json::Result<PluginAppDeclarations> {
    serde_json::from_str(contents).map(app_declarations_from_file)
}

/// Parses connector declarations from an already-decoded plugin app configuration.
/// Preserves the order available in the value; use the string entry point when
/// original declaration order must survive decoding without `preserve_order`.
pub fn parse_plugin_app_config_value(value: Value) -> serde_json::Result<PluginAppDeclarations> {
    serde_json::from_value(value).map(app_declarations_from_file)
}

fn app_declarations_from_file(parsed: PluginAppFile) -> PluginAppDeclarations {
    let mut declarations = PluginAppDeclarations::default();
    for (name, app) in parsed.apps {
        match serde_json::from_value::<PluginAppConfig>(app) {
            Ok(app) => declarations.apps.push(AppDeclaration {
                name,
                connector_id: AppConnectorId(app.id),
                category: cleaned_category(app.category),
                required: app.required,
            }),
            Err(err) => declarations.errors.push(format!("app `{name}`: {err}")),
        }
    }
    declarations
}

fn cleaned_category(category: Option<String>) -> Option<String> {
    category
        .map(|category| category.trim().to_string())
        .filter(|category| !category.is_empty())
}
