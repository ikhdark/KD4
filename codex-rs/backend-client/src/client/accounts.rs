//! Reading which backend each workspace of the account uses.

use super::Client;
use super::RequestError;
use http::Method;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct AccountsCheckResponse {
    #[serde(default)]
    pub accounts: Vec<AccountEntry>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AccountEntry {
    pub id: String,
    pub workspace_backend_origin: Option<String>,
    pub account_routing_override: Option<String>,
}

impl Client {
    pub async fn get_accounts_check(
        &self,
    ) -> std::result::Result<AccountsCheckResponse, RequestError> {
        let url = self.route_url("accounts/check")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, _) = self.exec_request_detailed(req, "GET", url).await?;
        serde_json::from_str(&body)
            .map_err(|_| RequestError::Other(anyhow::anyhow!("Invalid accounts response.")))
    }
}
