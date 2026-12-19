//! Plugin and marketplace requests use the catalog and sharing records defined here.

mod catalog;

pub use catalog::*;

use super::AppSummary;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub enum PluginRemoteErrorReason {
    AuthenticationRequired,
    AccessDenied,
    NotFound,
    Transient,
    InvalidRequest,
    InvalidResponse,
    Internal,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct PluginRemoteErrorData {
    pub reason: PluginRemoteErrorReason,
    pub retryable: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceAddParams {
    #[schemars(schema_with = "codex_protocol::validation::nonblank_text_schema")]
    pub source: String,
    #[ts(optional = nullable)]
    pub ref_name: Option<String>,
    #[ts(optional = nullable)]
    pub sparse_paths: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceAddResponse {
    pub marketplace_name: String,
    pub installed_root: AbsolutePathBuf,
    pub already_added: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceRemoveParams {
    /// Local marketplace segment. Reserved Windows device names are invalid.
    #[schemars(regex(pattern = r"^[A-Za-z0-9_-]+$"))]
    pub marketplace_name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceRemoveResponse {
    pub marketplace_name: String,
    pub installed_root: Option<AbsolutePathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceUpgradeParams {
    /// Select one configured Git marketplace by name. Omit or pass null to select all.
    #[ts(optional = nullable)]
    pub marketplace_name: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceUpgradeResponse {
    /// Selected configured Git marketplace names, including selections that failed.
    pub selected_marketplaces: Vec<String>,
    /// Activated marketplace roots. The final path component is the marketplace name;
    /// this array is not positionally aligned with `selectedMarketplaces`.
    /// Marketplaces that were already current have no entry here.
    pub upgraded_roots: Vec<AbsolutePathBuf>,
    /// Upgrade and subsequent plugin cache refresh errors. A refresh error does not undo
    /// a reported activation; it can identify a marketplace, a path, or the whole selection.
    pub errors: Vec<MarketplaceUpgradeErrorInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceUpgradeErrorInfo {
    pub marketplace_name: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginListParams {
    /// Refresh the global remote directory rather than serving a cached snapshot.
    #[ts(optional = nullable)]
    pub force_refetch: Option<bool>,
    /// Optional working directories used to discover repo marketplaces. When omitted,
    /// only home-scoped marketplaces and the official curated marketplace are considered.
    #[ts(optional = nullable)]
    pub cwds: Option<Vec<AbsolutePathBuf>>,
    /// Optional marketplace kind filter. When omitted, only local marketplaces are queried, plus
    /// the default remote catalog when backend authentication is available.
    #[ts(optional = nullable)]
    pub marketplace_kinds: Option<Vec<PluginListMarketplaceKind>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginInstalledParams {
    /// Optional working directories used to discover repo marketplaces.
    #[ts(optional = nullable)]
    pub cwds: Option<Vec<AbsolutePathBuf>>,
    /// Additional uninstalled plugin names that should be returned when present locally.
    /// This is used by mention surfaces that intentionally expose install entrypoints.
    #[ts(optional = nullable)]
    pub install_suggestion_plugin_names: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub enum PluginListMarketplaceKind {
    #[serde(rename = "local")]
    #[ts(rename = "local")]
    Local,
    #[serde(rename = "vertical")]
    #[ts(rename = "vertical")]
    Vertical,
    #[serde(rename = "workspace-directory")]
    #[ts(rename = "workspace-directory")]
    WorkspaceDirectory,
    #[serde(rename = "shared-with-me")]
    #[ts(rename = "shared-with-me")]
    SharedWithMe,
    #[serde(rename = "created-by-me-remote")]
    #[ts(rename = "created-by-me-remote")]
    CreatedByMeRemote,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginListResponse {
    pub marketplaces: Vec<PluginMarketplaceEntry>,
    #[serde(default)]
    pub marketplace_load_errors: Vec<MarketplaceLoadErrorInfo>,
    /// Individual remote marketplace failures that did not prevent returning this inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<RemoteMarketplaceLoadErrorInfo>>", optional)]
    pub remote_marketplace_load_errors: Vec<RemoteMarketplaceLoadErrorInfo>,
    #[serde(default)]
    pub featured_plugin_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginInstalledResponse {
    pub marketplaces: Vec<PluginMarketplaceEntry>,
    #[serde(default)]
    pub marketplace_load_errors: Vec<MarketplaceLoadErrorInfo>,
    /// Individual remote marketplace failures that did not prevent returning this inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<RemoteMarketplaceLoadErrorInfo>>", optional)]
    pub remote_marketplace_load_errors: Vec<RemoteMarketplaceLoadErrorInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct MarketplaceLoadErrorInfo {
    pub marketplace_path: AbsolutePathBuf,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct RemoteMarketplaceLoadErrorInfo {
    pub remote_marketplace_name: String,
    pub message: String,
    pub error: PluginRemoteErrorData,
}

/// Select exactly one marketplace. The unused selector may be omitted or null.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginReadParams {
    /// Select a local marketplace by its manifest path.
    #[ts(optional = nullable)]
    pub marketplace_path: Option<AbsolutePathBuf>,
    /// Select a remote marketplace by its name.
    #[ts(optional = nullable)]
    pub remote_marketplace_name: Option<String>,
    pub plugin_name: String,
}

impl JsonSchema for PluginReadParams {
    fn schema_name() -> String {
        "PluginReadParams".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        plugin_target_params_schema(generator)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginReadResponse {
    pub plugin: PluginDetail,
}

fn plugin_target_params_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    use schemars::schema::InstanceType;
    use schemars::schema::SchemaObject;

    let mut schema = SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        ..Default::default()
    };
    schema.metadata().description = Some(
        "Select exactly one marketplace. The unused selector may be omitted or null.".to_string(),
    );
    let fields = schema.object();
    fields.required.insert("pluginName".to_string());
    fields
        .properties
        .insert("pluginName".to_string(), String::json_schema(generator));
    fields.properties.insert(
        "marketplacePath".to_string(),
        Option::<AbsolutePathBuf>::json_schema(generator),
    );
    fields.properties.insert(
        "remoteMarketplaceName".to_string(),
        Option::<String>::json_schema(generator),
    );
    let selector = |name: &str, kind: InstanceType, required: bool| -> schemars::schema::Schema {
        let mut selector = SchemaObject::default();
        let fields = selector.object();
        if required {
            fields.required.insert(name.to_string());
        }
        fields.properties.insert(
            name.to_string(),
            SchemaObject {
                instance_type: Some(kind.into()),
                ..Default::default()
            }
            .into(),
        );
        selector.into()
    };
    // Like skills/config/write, preserve the ordinary top-level object shape
    // for generated clients, and use a conditional rule for selector exclusivity.
    let rules = schema.subschemas();
    rules.if_schema = Some(Box::new(selector("marketplacePath", InstanceType::String, true)));
    rules.then_schema = Some(Box::new(selector("remoteMarketplaceName", InstanceType::Null, false)));
    let mut remote = selector("remoteMarketplaceName", InstanceType::String, true).into_object();
    let mut id = String::json_schema(generator).into_object();
    id.string().pattern = Some(r"^[A-Za-z0-9_~-]+$".to_owned());
    remote.object().properties.insert("pluginName".into(), id.into());
    rules.else_schema = Some(Box::new(remote.into()));
    schema.into()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginSkillReadParams {
    /// Use a remote marketplace name returned by the catalog.
    #[schemars(length(min = 1))]
    pub remote_marketplace_name: String,
    #[schemars(length(min = 1), regex(pattern = r"^[A-Za-z0-9_~-]+$"))]
    pub remote_plugin_id: String,
    #[schemars(length(min = 1))]
    pub skill_name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginSkillReadResponse {
    /// Complete skill contents when available. This read is not pinned to a release.
    pub contents: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareSaveParams {
    pub plugin_path: AbsolutePathBuf,
    /// Omit or pass null to create a share; supply the remote ID to republish its contents.
    #[ts(optional = nullable)]
    #[schemars(length(min = 1), regex(pattern = r"^[A-Za-z0-9_~-]+$"))]
    pub remote_plugin_id: Option<String>,
    /// On creation, omit or pass null to leave visibility to the service default.
    /// On republishing, omit or pass null to leave visibility unchanged; other values are rejected.
    #[ts(optional = nullable)]
    #[schemars(with = "Option<PluginShareUpdateDiscoverability>")]
    #[ts(as = "Option<PluginShareUpdateDiscoverability>")]
    pub discoverability: Option<PluginShareDiscoverability>,
    /// On creation, omit or pass null to leave targets unspecified, or pass [] to supply
    /// no explicit targets. UNLISTED still grants workspace link access.
    /// On republishing, omit or pass null to leave targets unchanged; any array is rejected.
    /// Only user and group targets are accepted, not workspace principals.
    /// Identical entries are collapsed; conflicting roles for one principal are rejected.
    #[ts(optional = nullable)]
    pub share_targets: Option<Vec<PluginShareTarget>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareSaveResponse {
    pub remote_plugin_id: String,
    pub share_url: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareUpdateTargetsParams {
    #[schemars(length(min = 1), regex(pattern = r"^[A-Za-z0-9_~-]+$"))]
    pub remote_plugin_id: String,
    /// Supply visibility and targets together; omission does not preserve either value.
    pub discoverability: PluginShareUpdateDiscoverability,
    /// Only user and group targets are accepted, not workspace principals.
    /// Identical entries are collapsed; conflicting roles for one principal are rejected.
    pub share_targets: Vec<PluginShareTarget>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareUpdateTargetsResponse {
    pub principals: Vec<PluginSharePrincipal>,
    pub discoverability: PluginShareDiscoverability,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareListParams {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareListResponse {
    pub data: Vec<PluginShareListItem>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareCheckoutParams {
    #[schemars(length(min = 1), regex(pattern = r"^[A-Za-z0-9_~-]+$"))]
    pub remote_plugin_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareCheckoutResponse {
    pub remote_plugin_id: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_path: AbsolutePathBuf,
    pub marketplace_name: String,
    pub marketplace_path: AbsolutePathBuf,
    pub remote_version: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareDeleteParams {
    #[schemars(length(min = 1), regex(pattern = r"^[A-Za-z0-9_~-]+$"))]
    pub remote_plugin_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginShareDeleteResponse {}

/// Select exactly one marketplace. The unused selector may be omitted or null.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginInstallParams {
    /// Select a local marketplace by its manifest path.
    #[ts(optional = nullable)]
    pub marketplace_path: Option<AbsolutePathBuf>,
    /// Select a remote marketplace by its name.
    #[ts(optional = nullable)]
    pub remote_marketplace_name: Option<String>,
    pub plugin_name: String,
}

impl JsonSchema for PluginInstallParams {
    fn schema_name() -> String {
        "PluginInstallParams".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        plugin_target_params_schema(generator)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginInstallResponse {
    pub auth_policy: PluginAuthPolicy,
    pub apps_needing_auth: Vec<AppSummary>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginUninstallParams {
    /// Remote ID or local plugin@marketplace key. Local segments cannot be Windows device names.
    #[schemars(regex(pattern = r"^(?:[A-Za-z0-9_~-]+|[A-Za-z0-9_-]+@[A-Za-z0-9_-]+)$"))]
    pub plugin_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PluginUninstallResponse {}
