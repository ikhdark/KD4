//! Owns the JSON shapes returned by the remote plugin service.

use std::collections::HashSet;

use codex_app_server_protocol_types::PluginAuthPolicy;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_app_server_protocol_types::PluginInstallPolicySource;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use super::RemoteAppTemplateUnavailableReason;
use super::catalog_error::RemotePluginCatalogError;
use super::marketplace_names::RemotePluginScope;
use super::share::RemotePluginShareDiscoverability;
use super::share::RemotePluginSharePrincipalRole;
use super::share::RemotePluginSharePrincipalType;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemotePluginPagination {
    next_page_token: Option<String>,
}

impl RemotePluginPagination {
    pub(super) fn checked_next_token(
        self,
        seen: &mut HashSet<String>,
    ) -> Result<Option<String>, RemotePluginCatalogError> {
        if let Some(token) = &self.next_page_token
            && !seen.insert(token.clone())
        {
            return Err(RemotePluginCatalogError::UnexpectedResponse(
                "remote plugin catalog returned a repeated pagination token".to_string(),
            ));
        }
        Ok(self.next_page_token)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemotePluginReleaseInterfaceResponse {
    pub(super) short_description: Option<String>,
    pub(super) long_description: Option<String>,
    pub(super) developer_name: Option<String>,
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) capabilities: Vec<String>,
    pub(super) website_url: Option<String>,
    pub(super) privacy_policy_url: Option<String>,
    pub(super) terms_of_service_url: Option<String>,
    pub(super) brand_color: Option<String>,
    pub(super) default_prompt: Option<String>,
    pub(super) default_prompts: Option<Vec<String>>,
    pub(super) composer_icon_url: Option<String>,
    pub(super) logo_url: Option<String>,
    pub(super) logo_url_dark: Option<String>,
    #[serde(default)]
    pub(super) screenshot_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemotePluginReleaseResponse {
    #[serde(default)]
    pub(super) version: Option<String>,
    pub(super) display_name: String,
    pub(super) description: String,
    #[serde(default)]
    pub(super) bundle_download_url: Option<String>,
    #[serde(default)]
    pub(super) app_ids: Vec<String>,
    #[serde(default)]
    pub(super) app_manifest: Option<JsonValue>,
    #[serde(default, rename = "unavailable_app_templates")]
    pub(super) app_templates: Vec<RemoteAppTemplateResponse>,
    #[serde(default)]
    pub(super) keywords: Vec<String>,
    pub(super) interface: RemotePluginReleaseInterfaceResponse,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) mcp_servers: Vec<RemotePluginMcpServerResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemotePluginMcpServerResponse {
    pub(super) key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemoteAppTemplateResponse {
    pub(super) template_id: String,
    pub(super) name: String,
    #[serde(default)]
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) canonical_connector_id: Option<String>,
    #[serde(default)]
    pub(super) logo_url: Option<String>,
    #[serde(default)]
    pub(super) logo_url_dark: Option<String>,
    #[serde(default)]
    pub(super) materialized_app_ids: Vec<String>,
    #[serde(default)]
    pub(super) reason: Option<RemoteAppTemplateUnavailableReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(super) enum RemotePluginInstallPolicySource {
    #[serde(rename = "WORKSPACE_SETTING")]
    WorkspaceSetting,
    #[serde(rename = "IMPLICIT_CANONICAL_APP")]
    ImplicitCanonicalApp,
    #[serde(other)]
    Unknown,
}

impl RemotePluginInstallPolicySource {
    pub(super) fn into_protocol(self) -> Option<PluginInstallPolicySource> {
        match self {
            Self::WorkspaceSetting => Some(PluginInstallPolicySource::WorkspaceSetting),
            Self::ImplicitCanonicalApp => Some(PluginInstallPolicySource::ImplicitCanonicalApp),
            Self::Unknown => None,
        }
    }
}

/// Plugin-service `status` values: `ENABLED` or `DISABLED_BY_ADMIN`. Mapped once to the
/// app-server `PluginAvailability`, which publishes `AVAILABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
pub(super) enum RemotePluginStatus {
    #[serde(rename = "ENABLED")]
    #[default]
    Enabled,
    #[serde(rename = "DISABLED_BY_ADMIN")]
    DisabledByAdmin,
}

impl RemotePluginStatus {
    pub(super) fn into_protocol(self) -> PluginAvailability {
        match self {
            Self::Enabled => PluginAvailability::Available,
            Self::DisabledByAdmin => PluginAvailability::DisabledByAdmin,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemotePluginDirectoryItem {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) scope: RemotePluginScope,
    #[serde(default)]
    pub(super) discoverability: Option<RemotePluginShareDiscoverability>,
    #[serde(default)]
    pub(super) creator_account_user_id: Option<String>,
    #[serde(default)]
    pub(super) creator_name: Option<String>,
    #[serde(default)]
    pub(super) share_url: Option<String>,
    #[serde(default)]
    pub(super) share_principals: Option<Vec<RemotePluginDirectorySharePrincipal>>,
    pub(super) installation_policy: PluginInstallPolicy,
    pub(super) installation_policy_source: Option<RemotePluginInstallPolicySource>,
    #[serde(default)]
    pub(super) must_show_installation_interstitial: Option<bool>,
    pub(super) authentication_policy: PluginAuthPolicy,
    #[serde(rename = "status", default)]
    pub(super) availability: RemotePluginStatus,
    pub(super) release: RemotePluginReleaseResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct RemotePluginDirectorySharePrincipal {
    pub(super) principal_type: RemotePluginSharePrincipalType,
    pub(super) principal_id: String,
    pub(super) role: RemotePluginSharePrincipalRole,
    pub(super) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemotePluginInstalledItem {
    #[serde(flatten)]
    pub(super) plugin: RemotePluginDirectoryItem,
    pub(super) enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemotePluginListResponse {
    pub(super) plugins: Vec<RemotePluginDirectoryItem>,
    pub(super) pagination: RemotePluginPagination,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemotePluginInstalledResponse {
    pub(super) plugins: Vec<RemotePluginInstalledItem>,
    pub(super) pagination: RemotePluginPagination,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemotePluginMutationResponse {
    pub(super) id: String,
    pub(super) enabled: bool,
    pub(super) app_ids_needing_auth: Option<Vec<String>>,
}
