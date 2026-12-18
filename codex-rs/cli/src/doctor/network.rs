use std::env;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_api::ApiError;
use codex_api::RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE;
use codex_api::ResponsesWebsocketClient;
use codex_core::config::Config;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::default_client::create_client_pool_without_request_logging;
use codex_login::default_client::default_headers;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
use codex_model_provider_info::WEBSOCKET_CONNECT_TIMEOUT;
use codex_protocol::auth::AuthMode;
use http::HeaderMap;
use http::HeaderValue;

use super::CheckStatus;
use super::DoctorCheck;
use super::read_probe_file;
use super::redaction::redact_detail;

const OPENAI_BETA_HEADER: &str = "OpenAI-Beta";
const WEBSOCKET_IMMEDIATE_CLOSE_GRACE: Duration = Duration::from_millis(250);
const WEBSOCKET_PROBE_REJECTION_DETAIL: &str = "provider error envelope received (payload redacted)";
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn network_check() -> DoctorCheck {
    let mut details = Vec::new();

    let mut status = CheckStatus::Ok;
    let mut summary = "network-related environment looks readable".to_string();
    for name in ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE"] {
        if let Some(raw) = env::var_os(name) {
            let path = PathBuf::from(raw);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if let Err(err) = read_probe_file(&path) {
                        status = CheckStatus::Warning;
                        summary = "custom CA env var points at an unreadable file".to_string();
                        details.push(format!("{name}: {} ({err})", path.display()));
                    } else {
                        details.push(format!("{name}: readable file {}", path.display()));
                    }
                }
                Ok(_) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var does not point at a file".to_string();
                    details.push(format!("{name}: not a file {}", path.display()));
                }
                Err(err) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var points at an unreadable path".to_string();
                    details.push(format!("{name}: {} ({err})", path.display()));
                }
            }
        }
    }

    details.push("outbound routing: system proxy settings (not proxy environment variables)".to_string());
    DoctorCheck::new("network.env", "network", status, summary).details(details)
}

pub(super) async fn websocket_reachability_check(
    config: &Config,
    auth_manager: Option<Arc<AuthManager>>,
) -> DoctorCheck {
    let mut details = Vec::new();
    details.push(format!(
        "connect timeout: {} ms",
        WEBSOCKET_CONNECT_TIMEOUT.as_millis()
    ));

    let runtime_provider = create_model_provider(auth_manager);
    let auth = runtime_provider.auth().await;
    details.push(format!(
        "auth mode: {}",
        auth.as_ref().map(auth_mode_name).unwrap_or("none")
    ));

    let (api_provider, api_auth) = match runtime_provider.resolve_unscoped_client_setup().await {
        Ok(setup) => setup,
        Err(_) => {
            return websocket_probe_warning(
                "Responses WebSocket auth could not be resolved",
                details,
                "auth resolution failed (details redacted)".to_string(),
                "Resolve the authentication or credential configuration issue, then rerun codex doctor.",
            );
        }
    };
    match api_provider.websocket_url_for_path("responses") {
        Ok(url) => {
            details.push(redact_detail(&format!("endpoint: {url}")));
            if let Some(host) = url.host_str()
                && let Some(port) = url.port_or_known_default()
            {
                details.extend(dns_address_family_details(host, port).await);
            }
        }
        Err(_) => {
            return websocket_probe_warning(
                "Responses WebSocket endpoint could not be built",
                details,
                "endpoint build failed (details redacted)".to_string(),
                "Check the configured endpoint, including any openai_base_url override, and report the redacted failure.",
            );
        }
    }

    let mut extra_headers = HeaderMap::new();
    extra_headers.insert(
        OPENAI_BETA_HEADER,
        HeaderValue::from_static(RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE),
    );
    let client = ResponsesWebsocketClient::new(api_provider, api_auth);
    let http_client_factory = config.http_client_factory();
    let deadline = tokio::time::Instant::now() + WEBSOCKET_CONNECT_TIMEOUT;
    match tokio::time::timeout_at(
        deadline,
        client.probe_handshake_with_deadline(
            &http_client_factory,
            extra_headers,
            default_headers(),
            WEBSOCKET_IMMEDIATE_CLOSE_GRACE,
            deadline,
        ),
    )
    .await
    {
        Ok(Ok(probe)) => {
            details.push(format!("handshake result: HTTP {}", probe.status));
            details.push(format!("reasoning header: {}", probe.reasoning_included));
            details.push(format!(
                "models etag present: {}",
                probe.models_etag_present
            ));
            details.push(format!(
                "server model present: {}",
                probe.server_model_present
            ));
            if probe.rejection_observed {
                details.push(WEBSOCKET_PROBE_REJECTION_DETAIL.to_string());
            }
            if let Some(close) = probe.immediate_close {
                details.push(format!(
                    "immediate close code: {}",
                    close.code.as_deref().unwrap_or("not supplied")
                ));
                details.push(format!(
                    "immediate close reason: {}",
                    if close.reason.is_empty() {
                        "empty"
                    } else {
                        "present (redacted)"
                    }
                ));
                return DoctorCheck::new(
                    "network.websocket_reachability",
                    "websocket",
                    CheckStatus::Warning,
                    "Responses WebSocket closed immediately after handshake",
                )
                .details(details)
                .remediation(
                    "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
                );
            }
            if probe.rejection_observed {
                return DoctorCheck::new(
                    "network.websocket_reachability",
                    "websocket",
                    CheckStatus::Warning,
                    "Responses WebSocket provider reported an error after handshake",
                )
                .details(details)
                .remediation(
                    "Check the configured provider and account policy for Responses WebSocket support.",
                );
            }
            DoctorCheck::new(
                "network.websocket_reachability",
                "websocket",
                CheckStatus::Ok,
                "Responses WebSocket handshake succeeded",
            )
            .details(details)
        }
        Ok(Err(err)) if !matches!(
            err.error.as_ref(),
            ApiError::Transport(codex_api::TransportError::ConnectionTimeout)
        ) => {
            if let Some(status) = err.status {
                details.push(format!("handshake result: HTTP {status}"));
            }
            details.push(format!("handshake failure stage: {:?}", err.stage));
            if err.rejection_observed {
                details.push(WEBSOCKET_PROBE_REJECTION_DETAIL.to_string());
            }
            websocket_probe_warning(
                "Responses WebSocket failed",
                details,
                websocket_error_detail(&err.error),
                "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
            )
        }
        Err(_) | Ok(Err(_)) => websocket_probe_warning(
            "Responses WebSocket timed out",
            details,
            "handshake timed out".to_string(),
            "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
        ),
    }
}

fn websocket_probe_warning(
    summary: &'static str,
    mut details: Vec<String>,
    error_detail: String,
    remediation: &'static str,
) -> DoctorCheck {
    details.push(error_detail);
    DoctorCheck::new(
        "network.websocket_reachability",
        "websocket",
        CheckStatus::Warning,
        summary,
    )
    .details(details)
    .remediation(remediation)
}

fn websocket_error_detail(err: &ApiError) -> String {
    let category = match err {
        ApiError::Transport(transport) => {
            let category = match transport {
                codex_api::TransportError::Http { status, .. } => {
                    return format!("handshake transport error: http {status} [redacted]");
                }
                codex_api::TransportError::RetryLimit => "retry limit",
                codex_api::TransportError::Timeout => "timeout",
                codex_api::TransportError::ConnectionTimeout => "connection timeout",
                codex_api::TransportError::Connection(_) => "connection",
                codex_api::TransportError::Network(_) => "network",
                codex_api::TransportError::PreDispatch(_) => "pre-dispatch",
                codex_api::TransportError::Build(_) => "request build",
                codex_api::TransportError::ResponseTooLarge { .. } => "response too large",
            };
            return format!("handshake transport error: {category} [redacted]");
        }
        ApiError::Api { status, .. } => return format!("handshake API error: {status} [redacted]"),
        ApiError::Stream(_) | ApiError::WebsocketStreamInterrupted(_) => "stream",
        ApiError::WebsocketConnect(_) => "connection",
        ApiError::ContextWindowExceeded => "context window exceeded",
        ApiError::QuotaExceeded => "quota exceeded",
        ApiError::UsageNotIncluded => "usage not included",
        ApiError::Retryable { .. } => "retryable",
        ApiError::WebsocketRejected { .. } => "websocket rejected",
        ApiError::WebsocketClosed { .. } => "websocket closed",
        ApiError::RateLimit(_) => "rate limit",
        ApiError::InvalidRequest { .. } => "invalid request",
        ApiError::CyberPolicy { .. } => "cyber policy",
        ApiError::ServerOverloaded { .. } => "server overloaded",
        ApiError::IncompleteResponse(_) => "incomplete response",
        ApiError::TerminalResponse { source, .. } => return websocket_error_detail(source),
        ApiError::ProviderFailure { .. } => "provider failure",
    };
    format!("handshake error: {category} [redacted]")
}

fn auth_mode_name(auth: &CodexAuth) -> &'static str {
    match auth.auth_mode() {
        AuthMode::Chatgpt => "chatgpt",
    }
}

async fn dns_address_family_details(host: &str, port: u16) -> Vec<String> {
    match tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port))).await {
        Ok(Ok(addresses)) => {
            let addresses = addresses.collect::<Vec<_>>();
            let ipv4_count = addresses
                .iter()
                .filter(|address| matches!(address.ip(), IpAddr::V4(_)))
                .count();
            let ipv6_count = addresses
                .iter()
                .filter(|address| matches!(address.ip(), IpAddr::V6(_)))
                .count();
            let first_family = addresses
                .first()
                .map(|address| match address.ip() {
                    IpAddr::V4(_) => "IPv4",
                    IpAddr::V6(_) => "IPv6",
                })
                .unwrap_or("none");
            vec![format!(
                "DNS: {ipv4_count} IPv4, {ipv6_count} IPv6, first {first_family}"
            )]
        }
        Ok(Err(err)) => vec![format!("DNS: lookup failed ({err})")],
        Err(_) => vec!["DNS: lookup timed out".to_string()],
    }
}

pub(super) async fn provider_reachability_check(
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
