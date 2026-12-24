use super::Client;
use super::RequestError;
use crate::types::ConfigBundleResponse;
use http::Method;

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
}
