//! Owns probing whether the model provider answers over HTTP.

use std::time::Duration;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_login::default_client::create_client_pool_without_request_logging;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;

use super::super::CheckStatus;
use super::super::DoctorCheck;

pub(in crate::doctor) async fn provider_reachability_check(
    factory: HttpClientFactory,
    openai_base_url: Option<&str>,
) -> DoctorCheck {
    // A configured loopback endpoint replaces the ChatGPT Codex service for model requests.
    let (endpoint, label, base_url) = match openai_base_url {
        Some(base_url) => ("Codex loopback endpoint (openai_base_url)", "Loopback base URL", base_url),
        None => ("ChatGPT Codex endpoint", "ChatGPT Codex base URL", CHATGPT_CODEX_BASE_URL),
    };
    let (status, summary, detail) = match http_probe_url(factory, base_url).await {
        Ok(response) => (
            CheckStatus::Ok,
            format!("{endpoint} is reachable over HTTP"),
            format!("{label}: {base_url} reachable ({response})"),
        ),
        Err(error) => (
            CheckStatus::Fail,
            format!("{endpoint} is unreachable over HTTP"),
            format!("{label}: {base_url} {error} (required)"),
        ),
    };
    let mut check =
        DoctorCheck::new("network.provider_reachability", "reachability", status, summary)
            .detail(detail);
    if status != CheckStatus::Ok {
        check = check.remediation("Check proxy, VPN, firewall, DNS, and custom CA configuration.");
    }
    check
}

async fn http_probe_url(factory: HttpClientFactory, url: &str) -> Result<String, String> {
    let response = create_client_pool_without_request_logging(factory, ClientRouteClass::Api)
        .head(url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                "request timed out".to_string()
            } else if err.is_connect() {
                "connect failed".to_string()
            } else if err.is_builder() {
                "request could not be built".to_string()
            } else {
                err.to_string()
            }
        })?;
    Ok(format!("HTTP {}", response.status().as_u16()))
}
