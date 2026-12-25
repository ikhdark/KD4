//! Owns parsing a proxy address for a dial.

use rustls::pki_types::ServerName;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::error::TlsError;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::proxy::ProxyConfig;

/// Proxy settings can carry credentials. Never surface rejected configuration values.
pub(super) fn redact_proxy_config_error(error: WebSocketError) -> WebSocketError {
    match error {
        WebSocketError::Url(UrlError::InvalidProxyConfig(_)) => invalid_proxy_config(),
        error => error,
    }
}

/// `ProxyConfig` keeps the URI brackets around an IPv6 literal, which rustls rejects as a name.
pub(super) fn proxy_server_name(host: &str) -> Result<ServerName<'static>, WebSocketError> {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(host.to_string())
        .map_err(|_| WebSocketError::Tls(TlsError::InvalidDnsName))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProxyEndpoint {
    pub(super) config: ProxyConfig,
    pub(super) tls: bool,
}

impl ProxyEndpoint {
    pub(super) fn parse(url: &str) -> Result<Self, WebSocketError> {
        let mut parsed_url = url::Url::parse(url).map_err(|_| invalid_proxy_config())?;
        let tls = parsed_url.scheme() == "https";
        if tls {
            // Capture the HTTPS default before changing schemes: `Url` normalizes default ports,
            // so setting 443 before rewriting to HTTP would discard it and later imply port 80.
            let port = parsed_url
                .port_or_known_default()
                .ok_or_else(invalid_proxy_config)?;
            parsed_url
                .set_scheme("http")
                .map_err(|_| invalid_proxy_config())?;
            parsed_url
                .set_port(Some(port))
                .map_err(|_| invalid_proxy_config())?;
        }
        let config = ProxyConfig::parse(parsed_url.as_str()).map_err(|error| match error {
            WebSocketError::Url(UrlError::UnsupportedProxyScheme) => error,
            _ => invalid_proxy_config(),
        })?;
        Ok(Self { config, tls })
    }
}

fn invalid_proxy_config() -> WebSocketError {
    WebSocketError::Url(UrlError::InvalidProxyConfig("<redacted>".to_string()))
}
