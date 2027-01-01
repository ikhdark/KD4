//! Owns the workspace routing that account status reports and how long one discovery answers for.

use super::AccountRequestProcessor;
use codex_app_server_protocol_types::AccountRoutingOverride;
use codex_app_server_protocol_types::WorkspaceRouting;
use codex_backend_client::AccountEntry;
use codex_config::ResidencyRequirement;
use std::time::Duration;
use std::time::Instant;

/// Clients read the account on every open and every screen change, in bursts. Discovery is a
/// backend round trip, so one answer serves the burst.
const ROUTING_DISCOVERY_TTL: Duration = Duration::from_secs(5 * 60);

/// The last discovered account entry. Identity is never cached: the auth epoch changes with every
/// sign-in, sign-out and login policy change, so an entry answers only for its own principal.
pub(super) struct DiscoveredAccount {
    auth_epoch: u64,
    chatgpt_base_url: String,
    discovered_at: Instant,
    entry: AccountEntry,
}

impl AccountRequestProcessor {
    /// `refresh` asks for current state, so it discovers again.
    pub(super) async fn workspace_routing(
        &self,
        config: &super::Config,
        auth_epoch: u64,
        refresh: bool,
    ) -> Option<WorkspaceRouting> {
        let auth = self.auth_manager.auth_cached()?;
        let account_id = auth.get_account_id().filter(|id| !id.is_empty())?;
        let known = self.discovered_account.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|known| {
                !refresh
                    && known.auth_epoch == auth_epoch
                    && known.chatgpt_base_url == config.chatgpt_base_url
                    && known.entry.id == account_id
                    && known.discovered_at.elapsed() < ROUTING_DISCOVERY_TTL
            })
            .map(|known| known.entry.clone());
        if let Some(entry) = known {
            if self.auth_manager.refresh_failure_for_auth(&auth).is_some() {
                return None;
            }
            return routing_from_account(
                entry,
                &config.chatgpt_base_url,
                config.enforce_residency.value(),
                auth.is_fedramp_account(),
            );
        }
        let client = self.backend_client_for_auth(&auth, config);
        let accounts = match tokio::time::timeout(
            Duration::from_secs(10),
            client.get_accounts_check(),
        )
        .await
        {
            Ok(Ok(accounts)) => accounts,
            _ => {
                tracing::warn!("workspace routing discovery failed; preserving account status");
                return None;
            }
        };
        // Never publish routing discovered for a principal that has since signed out or changed.
        let current = self.auth_manager.auth_cached()?;
        if current.get_account_id() != Some(account_id.clone())
            || current.get_chatgpt_user_id() != auth.get_chatgpt_user_id()
            || self
                .auth_manager
                .refresh_failure_for_auth(&current)
                .is_some()
        {
            return None;
        }
        let account = accounts
            .accounts
            .into_iter()
            .find(|account| account.id == account_id)?;
        *self.discovered_account.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(DiscoveredAccount {
                auth_epoch,
                chatgpt_base_url: config.chatgpt_base_url.clone(),
                discovered_at: Instant::now(),
                entry: account.clone(),
            });
        routing_from_account(
            account,
            &config.chatgpt_base_url,
            config.enforce_residency.value(),
            auth.is_fedramp_account(),
        )
    }
}

fn routing_from_account(
    account: AccountEntry,
    chatgpt_base_url: &str,
    residency: Option<ResidencyRequirement>,
    is_fedramp: bool,
) -> Option<WorkspaceRouting> {
    let backend_origin = match account.workspace_backend_origin?.as_str() {
        // The accounts API uses this sentinel when the workspace does not
        // override the configured backend. Desktop still requires an origin URL.
        "NO_CONSTRAINT" => {
            let base_url = url::Url::parse(chatgpt_base_url).ok()?;
            if base_url.scheme() != "https"
                || !base_url.username().is_empty()
                || base_url.password().is_some()
            {
                return None;
            }
            base_url.origin().ascii_serialization()
        }
        origin => origin.to_string(),
    };
    let url = url::Url::parse(&backend_origin).ok()?;
    if url.scheme() != "https" || url.origin().ascii_serialization() != backend_origin {
        return None;
    }
    let account_routing_override = match account.account_routing_override.as_deref()? {
        "NO_CONSTRAINT" => AccountRoutingOverride::NoConstraint,
        "us" => AccountRoutingOverride::Us,
        "us_cr" => AccountRoutingOverride::UsCr,
        _ => return None,
    };
    if (residency == Some(ResidencyRequirement::Us)
        && account_routing_override == AccountRoutingOverride::NoConstraint)
        || (is_fedramp && account_routing_override != AccountRoutingOverride::UsCr)
    {
        return None;
    }
    Some(WorkspaceRouting {
        chatgpt_account_id: account.id,
        backend_origin,
        account_routing_override,
    })
}

