//! Owns the per-app section of the effective config.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use serde_json::Value as JsonValue;
use std::collections::HashMap;

pub(in crate::protocol::v2) const fn default_enabled() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum AppToolApproval {
    Auto,
    Prompt,
    Writes,
    Approve,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub struct AppsDefaultConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_enabled")]
    pub destructive_enabled: bool,
    #[serde(default = "default_enabled")]
    pub open_world_enabled: bool,
    pub default_tools_approval_mode: Option<AppToolApproval>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub struct AppToolConfig {
    pub enabled: Option<bool>,
    pub approval_mode: Option<AppToolApproval>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub struct AppToolsConfig {
    #[serde(default, flatten)]
    pub tools: HashMap<String, AppToolConfig>,
}

impl JsonSchema for AppToolsConfig {
    fn schema_name() -> String {
        "AppToolsConfig".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        // Schemars drops the value constraint when deriving a flattened map.
        HashMap::<String, AppToolConfig>::json_schema(generator)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub struct AppConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub destructive_enabled: Option<bool>,
    pub open_world_enabled: Option<bool>,
    pub default_tools_approval_mode: Option<AppToolApproval>,
    pub default_tools_enabled: Option<bool>,
    pub tools: Option<AppToolsConfig>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[ts(export_to = "v2/")]
#[ts(as = "AppsConfigTypeScript")]
pub struct AppsConfig {
    #[serde(default, rename = "_default")]
    pub default: Option<AppsDefaultConfig>,
    #[serde(default, flatten)]
    pub apps: HashMap<String, AppConfig>,
}

impl JsonSchema for AppsConfig {
    fn schema_name() -> String {
        "AppsConfig".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = HashMap::<String, AppConfig>::json_schema(generator).into_object();
        let mut default = generator
            .subschema_for::<Option<AppsDefaultConfig>>()
            .into_object();
        default.metadata().default = Some(JsonValue::Null);
        schema
            .object()
            .properties
            .insert("_default".to_owned(), default.into());
        schema.into()
    }
}

/// TypeScript index values must also admit the reserved `_default` property.
#[derive(TS)]
#[ts(export_to = "v2/")]
pub struct AppsConfigTypeScript {
    #[ts(rename = "_default")]
    pub default: Option<AppsDefaultConfig>,
    #[ts(flatten)]
    pub apps: HashMap<String, Option<AppsConfigValue>>,
}

#[derive(TS)]
#[ts(untagged, export_to = "v2/")]
pub enum AppsConfigValue {
    App(AppConfig),
    Default(AppsDefaultConfig),
}
