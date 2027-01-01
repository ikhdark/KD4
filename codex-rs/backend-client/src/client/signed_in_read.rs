//! Owns a signed-in GET that recovers from a rejected login within one deadline.

use codex_http_client::ERROR_BODY_TIMEOUT;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::CodexAuth;

use anyhow::Context;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio::time::timeout_at;

const READ_TIMED_OUT: &str = "ChatGPT read timed out";
const BODY_READ_TIMED_OUT: &str = " [body read timed out]";

const OAI_PRODUCT_SKU_HEADER: &str = "OAI-Product-Sku";
const CODEX_PRODUCT_SKU: &str = "codex";
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// One read budget includes transport, credential recovery, retries and body collection.
/// If no auth manager owns the caller's snapshot, issue just the original request.
/// A result fetched for an account that was replaced meanwhile is refused.
/// Only for reads: the request can be sent more than once.
pub async fn get_json_with_recovery<T: DeserializeOwned>(
    url: &str,
    auth: &CodexAuth,
    auth_manager: Option<&Arc<AuthManager>>,
    http_clients: &RouteAwareClientPool,
    timeout: Duration,
) -> anyhow::Result<T> {
    read_json(
        url,
        auth,
        auth_manager,
        http_clients,
        Instant::now() + timeout,
        |_| Ok(()),
    )
    .await
}

impl super::Client {
    /// Read one page with the caller's listing deadline and decoded body budget.
    pub async fn get_json_page_with_recovery<T: DeserializeOwned>(
        url: &str,
        auth: &CodexAuth,
        auth_manager: Option<&Arc<AuthManager>>,
        http_clients: &RouteAwareClientPool,
        deadline: Instant,
        charge_chunk: impl FnMut(usize) -> anyhow::Result<()>,
    ) -> anyhow::Result<T> {
        read_json(url, auth, auth_manager, http_clients, deadline, charge_chunk).await
    }
}

async fn read_json<T: DeserializeOwned>(
    url: &str,
    auth: &CodexAuth,
    auth_manager: Option<&Arc<AuthManager>>,
    http_clients: &RouteAwareClientPool,
    deadline: Instant,
    mut charge_chunk: impl FnMut(usize) -> anyhow::Result<()>,
) -> anyhow::Result<T> {
    anyhow::ensure!(
        auth.get_account_id().is_some(),
        "ChatGPT account ID not available, please re-run `codex login`"
    );

    let provider = match auth_manager {
        Some(manager) => codex_model_provider::auth_provider_from_auth_manager(
            Arc::clone(manager),
            auth,
        ),
        None => codex_model_provider::auth_provider_from_auth(auth),
    };
    let mut recovery = auth_manager.map(codex_login::AuthManager::unauthorized_recovery);

    loop {
        let mut headers = Default::default();
        provider.try_add_auth_headers(&mut headers)?;
        let request = http_clients
            .get(url)
            .headers(headers)
            .header(OAI_PRODUCT_SKU_HEADER, CODEX_PRODUCT_SKU)
            .header("Content-Type", "application/json")
            .deadline(deadline);
        let mut response = timeout_at(
            deadline,
            codex_http_client::with_dispatch_guard(provider.dispatch_guard(), request.send()),
        )
        .await
        .context(READ_TIMED_OUT)?
        .map_err(codex_http_client::RouteAwareRequestError::without_url)
        .context("Failed to send request")?;

        let status = response.status();
        if status.is_success() {
            let mut body = Vec::new();
            loop {
                anyhow::ensure!(Instant::now() < deadline, READ_TIMED_OUT);
                let chunk = timeout_at(deadline, response.chunk())
                    .await
                    .context(READ_TIMED_OUT)?
                    .map_err(codex_http_client::HttpError::without_url)
                    .context("Failed to read ChatGPT response body")?;
                let Some(chunk) = chunk else { break };
                charge_chunk(chunk.len())?;
                body.extend_from_slice(&chunk);
            }
            // Serde errors can quote rejected values in the error chain.
            let result = serde_json::from_slice(&body).map_err(|error| {
                anyhow::anyhow!(
                    "Failed to parse JSON response: {:?} at line {} column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                )
            })?;
            provider.validate_auth_scope()?;
            return Ok(result);
        }

        // Callers log the full error chain and return failures over RPC. Drain
        // small responses for connection reuse, but report only a bounded count.
        // The text itself may only decide whether the credential was refused.
        let headers = response.headers().clone();
        let body_deadline = deadline.min(Instant::now() + ERROR_BODY_TIMEOUT);
        let mut body = Vec::new();
        let limit = loop {
            if body.len() == MAX_ERROR_BODY_BYTES {
                break " [body read limit reached]";
            }
            if Instant::now() >= body_deadline {
                break BODY_READ_TIMED_OUT;
            }
            match timeout_at(body_deadline, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let remaining = MAX_ERROR_BODY_BYTES - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(Ok(None)) => break "",
                Ok(Err(error)) if !error.is_timeout() => break " [body read failed]",
                Ok(Err(_)) | Err(_) => break BODY_READ_TIMED_OUT,
            }
        };
        drop(response);
        if codex_api::is_http_authentication_failure(
            status,
            Some(&headers),
            Some(&String::from_utf8_lossy(&body)),
        ) && let Some(recovery) = &mut recovery
            && let Some(revision) = provider.auth_recovery_revision()
        {
            // A reload that found the same credentials does not warrant another GET.
            let mut changed = false;
            while recovery.has_next() && Instant::now() < deadline {
                match timeout_at(
                    deadline,
                    recovery.next_with_auth_revision(revision),
                )
                .await
                {
                    Ok(Ok(step)) if step.auth_state_changed() == Some(false) => continue,
                    Ok(Ok(step)) if step.auth_state_changed() == Some(true) => {
                        changed = true;
                        break;
                    }
                    _ => break,
                }
            }
            if changed && provider.validate_auth_scope().is_ok() && Instant::now() < deadline {
                continue;
            }
        }
        anyhow::bail!(
            "Request failed with status {status}; diagnostic_body_bytes={}{limit}",
            body.len()
        );
    }
}
