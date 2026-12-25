//! Builds the lazy OTLP gRPC channel.

use std::env;
use std::error::Error;
use std::time::Duration;

use codex_http_client::HttpClientFactory;
use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use codex_websocket_client::connect_http_transport;
use http::Uri;
use hyper_util::rt::TokioIo;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_ENDPOINT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_INSECURE;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT;
use tokio::time::Instant;
use tonic::transport::Certificate as TonicCertificate;
use tonic::transport::Channel;
use tonic::transport::ClientTlsConfig;
use tonic::transport::Endpoint;
use tonic::transport::Identity as TonicIdentity;
use tower::service_fn;

use crate::config::OtelTlsConfig;
use super::config_error;
use super::read_bytes;

/// A lazy Tonic channel with no implicit connector. The resolver runs on each
/// transport connection; Tonic still owns destination TLS and HTTP/2 framing.
pub(crate) fn build_grpc_channel(
    endpoint: &str,
    tls: Option<&OtelTlsConfig>,
    endpoint_var: &str,
    insecure_var: &str,
    timeout_var: &str,
) -> Result<(Channel, Duration), Box<dyn Error>> {
    if tls.is_some_and(|tls| tls.client_certificate.is_some() || tls.client_private_key.is_some())
        && endpoint.parse::<Uri>()?.scheme_str() != Some("https")
    {
        return Err(config_error("OTLP gRPC client identity requires an HTTPS endpoint"));
    }
    tokio::runtime::Handle::try_current()
        .map_err(|_| config_error("OTLP gRPC exporter requires an active Tokio runtime"))?;

    let uri = resolve_grpc_endpoint(endpoint, endpoint_var, insecure_var)?;
    // Match the OTLP Tonic exporter's unsigned millisecond timeout parsing.
    let read_timeout = |name: &str| {
        env::var(name)
            .ok()?
            .parse::<u64>()
            .ok()
            .map(Duration::from_millis)
    };
    let timeout = read_timeout(timeout_var)
        .or_else(|| read_timeout(OTEL_EXPORTER_OTLP_TIMEOUT))
        .unwrap_or(OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT);
    let tls_config = grpc_tls_config(&uri, tls)?;
    let factory = HttpClientFactory::new();
    let channel = Endpoint::from(uri)
        .tls_config(tls_config)?
        .timeout(timeout)
        .connect_timeout(timeout)
        .connect_with_connector_lazy(service_fn(move |uri| {
            let factory = factory.clone();
            async move {
                let deadline = Instant::now().checked_add(timeout);
                connect_http_transport(factory, uri, deadline)
                    .await
                    .map(TokioIo::new)
            }
        }));
    // The exporter and its supplied channel share the same configured timeout.
    Ok((channel, timeout))
}

fn resolve_grpc_endpoint(
    endpoint: &str,
    endpoint_var: &str,
    insecure_var: &str,
) -> Result<Uri, Box<dyn Error>> {
    // With a custom channel the upstream exporter no longer resolves endpoints.
    // Keep its configured/signal/global/default precedence and scheme rules.
    let endpoint = if endpoint.is_empty() {
        match read_endpoint_env(endpoint_var)? {
            Some(endpoint) => endpoint,
            None => read_endpoint_env(OTEL_EXPORTER_OTLP_ENDPOINT)?
                .unwrap_or_else(|| "http://localhost:4317".to_owned()),
        }
    } else {
        endpoint.to_owned()
    };
    let has_scheme = endpoint
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']));
    let uri: Uri = if has_scheme {
        endpoint.parse()?
    } else {
        let insecure = env::var(insecure_var)
            .or_else(|_| env::var(OTEL_EXPORTER_OTLP_INSECURE))
            .is_ok_and(|value| value.eq_ignore_ascii_case("true"));
        let scheme = if insecure { "http" } else { "https" };
        format!("{scheme}://{endpoint}").parse()?
    };
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
        return Err(config_error("OTLP gRPC endpoint requires an HTTP(S) authority"));
    }
    Ok(uri)
}

fn read_endpoint_env(name: &str) -> Result<Option<String>, Box<dyn Error>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value).filter(|value| !value.is_empty())),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(config_error(format!("{name} is not valid Unicode"))),
    }
}

fn grpc_tls_config(uri: &Uri, tls: Option<&OtelTlsConfig>) -> Result<ClientTlsConfig, Box<dyn Error>> {
    // Respect an embedding host's provider and retain P-521 support.
    ensure_rustls_crypto_provider();
    let tls_config = ClientTlsConfig::new()
        .with_enabled_roots()
        .assume_http2(true);
    let Some(tls) = tls else {
        return Ok(tls_config);
    };
    let host = uri
        .host()
        .ok_or_else(|| config_error("OTLP gRPC endpoint does not include a host"))?;
    // URI syntax brackets IPv6 literals, but rustls expects the bare address.
    let tls_host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let mut config = tls_config.domain_name(tls_host.to_owned());

    if let Some(path) = tls.ca_certificate.as_ref() {
        let (pem, _) = read_bytes(path)?;
        config = config.ca_certificate(TonicCertificate::from_pem(pem));
    }

    match (&tls.client_certificate, &tls.client_private_key) {
        (Some(cert_path), Some(key_path)) => {
            let (cert_pem, _) = read_bytes(cert_path)?;
            let (key_pem, _) = read_bytes(key_path)?;
            config = config.identity(TonicIdentity::from_pem(cert_pem, key_pem));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(config_error(
                "client_certificate and client_private_key must both be provided for mTLS",
            ));
        }
        (None, None) => {}
    }

    Ok(config)
}
