//! Account identity and workspace routing.

mod credits_nudge;
mod login;
mod rate_limits;
mod reset_credits;
mod token_usage;
mod workspace_messages;

use crate::protocol::common::AuthMode;
use codex_protocol::account::PlanType;
use codex_protocol::account::ProviderAccount;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;
pub use credits_nudge::AddCreditsNudgeCreditType;
pub use credits_nudge::AddCreditsNudgeEmailStatus;
pub use credits_nudge::SendAddCreditsNudgeEmailParams;
pub use credits_nudge::SendAddCreditsNudgeEmailResponse;
pub use login::AccountLoginCompletedNotification;
pub use login::CancelLoginAccountParams;
pub use login::CancelLoginAccountResponse;
pub use login::CancelLoginAccountStatus;
pub use login::LoginAccountParams;
pub use login::LoginAccountResponse;
pub use login::LoginAppBrand;
pub use login::LogoutAccountResponse;
pub use rate_limits::AccountRateLimitsUpdatedNotification;
pub use rate_limits::CreditsSnapshot;
pub use rate_limits::GetAccountRateLimitsResponse;
pub use rate_limits::RateLimitReachedType;
pub use rate_limits::RateLimitSnapshot;
pub use rate_limits::RateLimitWindow;
pub use rate_limits::SpendControlLimitSnapshot;
pub use reset_credits::ConsumeAccountRateLimitResetCreditOutcome;
pub use reset_credits::ConsumeAccountRateLimitResetCreditParams;
pub use reset_credits::ConsumeAccountRateLimitResetCreditResponse;
pub use reset_credits::RateLimitResetCredit;
pub use reset_credits::RateLimitResetCreditStatus;
pub use reset_credits::RateLimitResetCreditsSummary;
pub use reset_credits::RateLimitResetType;
pub use token_usage::AccountTokenUsageDailyBucket;
pub use token_usage::AccountTokenUsageSummary;
pub use token_usage::GetAccountTokenUsageResponse;
pub use workspace_messages::GetWorkspaceMessagesResponse;
pub use workspace_messages::WorkspaceMessage;
pub use workspace_messages::WorkspaceMessageType;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum Account {
    #[serde(rename = "chatgpt", rename_all = "camelCase")]
    #[ts(rename = "chatgpt", rename_all = "camelCase")]
    Chatgpt {
        #[schemars(
            required,
            schema_with = "crate::protocol::serde_helpers::nullable_string_schema"
        )]
        email: Option<String>,
        plan_type: PlanType,
    },
}

impl From<ProviderAccount> for Account {
    fn from(account: ProviderAccount) -> Self {
        Self::Chatgpt {
            email: account.email,
            plan_type: account.plan_type,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct GetAccountParams {
    /// When `true`, requests a proactive token refresh before returning.
    ///
    /// This triggers the normal refresh-token flow.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh_token: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct GetAccountResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub requires_openai_auth: Option<bool>,
    pub account: Option<Account>,
    /// Authoritative routing for the signed-in ChatGPT workspace, when available.
    #[serde(default)]
    pub workspace_routing: Option<WorkspaceRouting>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WorkspaceRouting {
    pub chatgpt_account_id: String,
    pub backend_origin: String,
    pub account_routing_override: AccountRoutingOverride,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub enum AccountRoutingOverride {
    #[serde(rename = "NO_CONSTRAINT")]
    NoConstraint,
    #[serde(rename = "us")]
    Us,
    #[serde(rename = "us_cr")]
    UsCr,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AccountUpdatedNotification {
    pub auth_mode: Option<AuthMode>,
    pub plan_type: Option<PlanType>,
}
