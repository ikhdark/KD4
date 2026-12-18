//! Managed configuration and authenticated user settings have different cache and error policies.

use super::Client;
use super::RequestError;
use crate::types::ConfigBundleResponse;
use http::Method;
use http::header::CACHE_CONTROL;
use http::header::HeaderValue;
use serde::Deserialize;

/// Authenticated Codex user settings used by CLI runtime policy.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CodexUserSettingsResponse {
    /// Server-computed effective commit-attribution policy.
    ///
    /// Older backend responses omit this field, which safely defaults to disabled.
    #[serde(default)]
    pub commit_attribution_enabled: bool,
}

impl Client {
    /// Fetch the selected cloud-managed config bundle from codex-backend.
    ///
    /// `GET /api/codex/config/bundle` (Codex API style) or
    /// `GET /wham/config/bundle` (ChatGPT backend-api style).
    pub async fn get_config_bundle(
        &self,
    ) -> std::result::Result<ConfigBundleResponse, RequestError> {
        let url = self.route_url("config/bundle")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json::<ConfigBundleResponse>(url, &ct, &body)
            .map_err(RequestError::InvalidResponse)
    }

    /// Fetch authenticated Codex user settings from the active backend route.
    ///
    /// Uses `GET /api/codex/settings/user` for Codex API hosts and
    /// `GET /wham/settings/user` for ChatGPT `backend-api` hosts.
    pub async fn get_user_settings(
        &self,
    ) -> std::result::Result<CodexUserSettingsResponse, RequestError> {
        let url = self.route_url("settings/user")?;
        let url = url.as_str();
        let req = self
            .request(Method::GET, url)
            .headers(self.headers()?)
            .header(
                CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store"),
            );
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json::<CodexUserSettingsResponse>(url, &ct, &body)
            .map_err(RequestError::from)
    }
}
