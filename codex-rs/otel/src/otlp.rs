//! OTLP over HTTP: headers, TLS material, clients and bounded responses.

mod grpc_channel;

use crate::config::OtelHttpProtocol;
use crate::config::OtelTlsConfig;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientBuilder;
use codex_http_client::RouteAwareClientPool;
use codex_utils_absolute_path::AbsolutePathBuf;
use http::HeaderMap;
use http::StatusCode;
use http::Uri;
use http::header::AUTHORIZATION;
use http::header::HeaderName;
use http::header::HeaderValue;
use opentelemetry::context::FutureExt;
use opentelemetry_http::Bytes;
use opentelemetry_http::HttpClient as OtelHttpClient;
use opentelemetry_http::HttpError as OtelHttpError;
use opentelemetry_http::Request;
use opentelemetry_http::Response;
use opentelemetry_http::ResponseBodyTooLarge;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT;
use opentelemetry_otlp::Protocol;
use std::env;
use std::error::Error;
use std::fs;
use std::future::Future;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use tokio::runtime::Handle;
use url::Url;
pub(crate) use grpc_channel::build_grpc_channel;

const INCOMPLETE_CLIENT_IDENTITY: &str = "client_certificate and client_private_key must both be provided for mTLS";

pub(crate) fn build_header_map(
    headers: &std::collections::HashMap<String, String>,
) -> Result<HeaderMap, Box<dyn Error>> {
    let mut header_map = HeaderMap::new();
    for (key, value) in headers {
        let name = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| config_error(format!("invalid OTLP header name {key:?}")))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| config_error(format!("invalid OTLP header value for {key:?}")))?;
        value.set_sensitive(true);
        if header_map.insert(name, value).is_some() {
            return Err(config_error(format!("duplicate OTLP header name {key:?}")));
        }
    }
    Ok(header_map)
}

/// Builds the HTTP client that carries every OTLP/HTTP signal on the current Tokio runtime.
pub(crate) fn build_http_client(
    tls: Option<&OtelTlsConfig>,
    timeout_var: &str,
) -> Result<OtlpHttpClient, Box<dyn Error>> {
    let runtime = Handle::try_current()
        .map_err(|_| config_error("OTLP HTTP exporter requires an active Tokio runtime"))?;
    let mut builder = HttpClientBuilder::new().timeout(resolve_otlp_timeout(timeout_var));

    if let Some(tls) = tls {
        let HttpTlsMaterial {
            ca_certificate,
            client_identity,
        } = load_http_tls_material(tls)?;
        if let Some(PemMaterial { bytes, location }) = ca_certificate {
            builder = builder.tls_certs_only_pem(&bytes).map_err(|error| certificate_invalid(&location, error))?;
        }
        if let Some(ClientIdentityPem {
            bytes,
            certificate_location,
            key_location,
        }) = client_identity
        {
            builder = builder.identity_pem(&bytes).map_err(|error| client_identity_invalid(&certificate_location, &key_location, error))?;
            builder = builder.https_only(true);
        }
    }

    builder.clone().validate_transport_configuration()?;
    Ok(OtlpHttpClient {
        pool: RouteAwareClientPool::with_builder(ClientRouteClass::Other, builder),
        runtime,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct OtlpHttpClient {
    pool: RouteAwareClientPool,
    runtime: Handle,
}

const MAX_OTLP_RESPONSE_BODY_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn http_protocol(protocol: OtelHttpProtocol) -> Protocol {
    match protocol {
        OtelHttpProtocol::Binary => Protocol::HttpBinary,
        OtelHttpProtocol::Json => Protocol::HttpJson,
    }
}

enum IncompleteBody {
    Read,
    SizeLimit,
}

fn incomplete_http_response_body(
    status: StatusCode,
    reason: IncompleteBody,
    error: impl Error + Send + Sync + 'static,
) -> OtelHttpError {
    // The exporter only consumes status and headers from a complete response.
    // Report the observed status locally without changing the error classification.
    tracing::debug!(
        // Keep exporter diagnostics out of the OTLP log and trace layers.
        target: "codex_otlp_transport",
        status_code = status.as_u16(),
        reason = match reason {
            IncompleteBody::Read => "read",
            IncompleteBody::SizeLimit => "size_limit",
        },
        "OTLP HTTP response body incomplete"
    );
    Box::new(error)
}

fn append_response_chunk(
    status: StatusCode,
    body: &mut Vec<u8>,
    chunk: &[u8],
) -> Result<(), OtelHttpError> {
    if chunk.len() > MAX_OTLP_RESPONSE_BODY_BYTES - body.len() {
        return Err(incomplete_http_response_body(
            status,
            IncompleteBody::SizeLimit,
            ResponseBodyTooLarge::new(),
        ));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

fn complete_http_response(
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Result<Response<Bytes>, OtelHttpError> {
    let mut response = Response::builder().status(status).body(Bytes::from(body))?;
    *response.headers_mut() = headers;
    Ok(response)
}

fn scope_http_export_headers(mut headers: HeaderMap) -> HeaderMap {
    // The OTLP HTTP exporter reconstructs the header values (including env
    // headers), so scope the actual request before the shared redirect step.
    // The router retains values on the same origin and strips sensitive values
    // on origin changes, regardless of header name.
    for value in headers.values_mut() {
        value.set_sensitive(true);
    }
    headers
}

/// Moves credentials from the endpoint URL into a Basic header, which the HTTP client requires.
fn split_url_credentials(uri: &Uri) -> Result<(String, Option<HeaderValue>), OtelHttpError> {
    let mut url = Url::parse(&uri.to_string())?;
    if url.username().is_empty() && url.password().is_none() {
        return Ok((uri.to_string(), None));
    }
    let mut credentials = urlencoding::decode_binary(url.username().as_bytes()).into_owned();
    credentials.push(b':');
    credentials.extend_from_slice(&urlencoding::decode_binary(
        url.password().unwrap_or_default().as_bytes(),
    ));
    let authorization = HeaderValue::from_str(&format!("Basic {}", STANDARD.encode(credentials)))?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Ok((url.into(), Some(authorization)))
}

async fn send_request(
    pool: RouteAwareClientPool,
    request: Request<Bytes>,
) -> Result<Response<Bytes>, OtelHttpError> {
    let (mut parts, body) = request.into_parts();
    let (url, url_authorization) = split_url_credentials(&parts.uri)?;
    if let Some(authorization) = url_authorization {
        // A configured header wins over the URL.
        parts.headers.entry(AUTHORIZATION).or_insert(authorization);
    }
    let mut response = pool
        .request(parts.method, url)
        .headers(scope_http_export_headers(parts.headers))
        .body(body)
        .send()
        .await
        .map_err(codex_http_client::RouteAwareRequestError::without_url)?;
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| incomplete_http_response_body(status, IncompleteBody::Read, error))?
    {
        append_response_chunk(status, &mut body, &chunk)?;
    }
    complete_http_response(status, headers, body)
}

impl OtelHttpClient for OtlpHttpClient {
    fn send_bytes<'life0, 'async_trait>(
        &'life0 self,
        request: Request<Bytes>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Bytes>, OtelHttpError>> + Send + 'async_trait>>
    where
        Self: 'async_trait,
        'life0: 'async_trait,
    {
        Box::pin(async move {
            // The SDK polls exports on its own threads, which have no Tokio reactor. Keep its
            // context, which suppresses telemetry about the export itself.
            let request = send_request(self.pool.clone(), request).with_current_context();
            self.runtime.spawn(request).await?
        })
    }
}

struct HttpTlsMaterial {
    ca_certificate: Option<PemMaterial>,
    client_identity: Option<ClientIdentityPem>,
}

struct PemMaterial {
    bytes: Vec<u8>,
    location: PathBuf,
}

struct ClientIdentityPem {
    bytes: Vec<u8>,
    certificate_location: PathBuf,
    key_location: PathBuf,
}

fn load_http_tls_material(tls: &OtelTlsConfig) -> Result<HttpTlsMaterial, Box<dyn Error>> {
    let ca_certificate = tls
        .ca_certificate
        .as_ref()
        .map(|path| {
            let (bytes, location) = read_bytes(path)?;
            Ok::<_, Box<dyn Error>>(PemMaterial { bytes, location })
        })
        .transpose()?;

    let client_identity = match (&tls.client_certificate, &tls.client_private_key) {
        (Some(cert_path), Some(key_path)) => {
            let (mut cert_pem, cert_location) = read_bytes(cert_path)?;
            let (key_pem, key_location) = read_bytes(key_path)?;
            // Separate independently valid PEM files even when the certificate's
            // final END boundary has no trailing newline.
            cert_pem.push(b'\n');
            cert_pem.extend_from_slice(key_pem.as_slice());
            Some(ClientIdentityPem {
                bytes: cert_pem,
                certificate_location: cert_location,
                key_location,
            })
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(config_error(
                INCOMPLETE_CLIENT_IDENTITY,
            ));
        }
        (None, None) => None,
    };

    Ok(HttpTlsMaterial {
        ca_certificate,
        client_identity,
    })
}

pub(crate) fn resolve_otlp_timeout(signal_var: &str) -> Duration {
    if let Some(timeout) = read_timeout_env(signal_var) {
        return timeout;
    }
    if let Some(timeout) = read_timeout_env(OTEL_EXPORTER_OTLP_TIMEOUT) {
        return timeout;
    }
    OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT
}

fn read_timeout_env(var: &str) -> Option<Duration> {
    let value = env::var(var).ok()?;
    let parsed = value.parse::<i64>().ok()?;
    if parsed < 0 {
        return None;
    }
    Some(Duration::from_millis(parsed as u64))
}

fn read_bytes(path: &AbsolutePathBuf) -> Result<(Vec<u8>, PathBuf), Box<dyn Error>> {
    match fs::read(path) {
        Ok(bytes) => Ok((bytes, path.to_path_buf())),
        Err(error) => Err(Box::new(io::Error::new(
            error.kind(),
            format!("failed to read {}: {error}", path.display()),
        ))),
    }
}

fn config_error(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(io::Error::new(ErrorKind::InvalidData, message.into()))
}

fn certificate_invalid(location: &Path, error: impl std::fmt::Display) -> Box<dyn Error> {
    config_error(format!("failed to parse certificate {}: {error}", location.display()))
}

fn client_identity_invalid(certificate: &Path, key: &Path, error: impl std::fmt::Display) -> Box<dyn Error> {
    config_error(format!(
        "failed to parse client identity using {} and {}: {error}",
        certificate.display(),
        key.display()
    ))
}
