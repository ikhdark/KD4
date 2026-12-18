//! Account discovery and credit nudges. Account checks accept both list and keyed responses.

use super::Client;
use super::RequestError;
use http::Method;
use http::header::CONTENT_TYPE;
use http::header::HeaderValue;
use serde::Deserialize;
use serde::Serialize;
use serde::de::Deserializer;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct AccountsCheckResponse {
    pub accounts: Vec<AccountEntry>,
    pub account_ordering: Vec<String>,
    pub default_account_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AccountEntry {
    pub id: String,
    /// Current subscription reported by the accounts endpoint, independent of token claims.
    #[serde(default)]
    pub plan_type: Option<codex_protocol::account::PlanType>,
    pub workspace_backend_origin: Option<String>,
    pub account_routing_override: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub profile_picture_url: Option<String>,
    #[serde(default)]
    pub structure: String,
}

#[derive(Deserialize)]
struct RawAccountsCheckResponse {
    #[serde(default)]
    accounts: RawAccounts,
    #[serde(default)]
    account_ordering: Vec<String>,
    #[serde(default)]
    default_account_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawAccounts {
    List(Vec<AccountEntry>),
    Map(BTreeMap<String, ChatGptAccountEntry>),
}

impl Default for RawAccounts {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

#[derive(Deserialize)]
struct ChatGptAccountEntry {
    account: ChatGptAccountInfo,
}

#[derive(Deserialize)]
struct ChatGptAccountInfo {
    account_id: Option<String>,
    #[serde(default)]
    plan_type: Option<codex_protocol::account::PlanType>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    profile_picture_url: Option<String>,
    #[serde(default)]
    structure: String,
}

impl ChatGptAccountInfo {
    fn into_account_entry(self) -> Option<AccountEntry> {
        Some(AccountEntry {
            id: self.account_id?,
            plan_type: self.plan_type,
            workspace_backend_origin: None,
            account_routing_override: None,
            name: self.name,
            profile_picture_url: self.profile_picture_url,
            structure: self.structure,
        })
    }
}

impl<'de> Deserialize<'de> for AccountsCheckResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawAccountsCheckResponse::deserialize(deserializer)?;
        let accounts = match raw.accounts {
            RawAccounts::List(accounts) => accounts,
            RawAccounts::Map(mut accounts) => {
                let mut ordered = Vec::with_capacity(accounts.len());
                ordered.extend(raw.account_ordering.iter().filter_map(|key| {
                    accounts.remove(key)?.account.into_account_entry()
                }));
                // Ordering is partial metadata. Append unlisted accounts in map-key order,
                // but always take account identity from the nested account.
                ordered.extend(
                    accounts
                        .into_values()
                        .filter_map(|entry| entry.account.into_account_entry()),
                );
                ordered
            }
        };
        Ok(Self {
            accounts,
            account_ordering: raw.account_ordering,
            default_account_id: raw.default_account_id,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AddCreditsNudgeCreditType {
    Credits,
    UsageLimit,
}

#[derive(Serialize)]
struct SendAddCreditsNudgeEmailRequest {
    credit_type: AddCreditsNudgeCreditType,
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

    pub async fn send_add_credits_nudge_email(
        &self,
        credit_type: AddCreditsNudgeCreditType,
    ) -> std::result::Result<(), RequestError> {
        let url = self.route_url("accounts/send_add_credits_nudge_email")?;
        let url = url.as_str();
        let req = self
            .request(Method::POST, url)
            .headers(self.headers()?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&SendAddCreditsNudgeEmailRequest { credit_type });
        self.exec_request_detailed(req, "POST", url).await?;
        Ok(())
    }
}
