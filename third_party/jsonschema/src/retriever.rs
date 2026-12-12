//! Logic for retrieving external resources.
use referencing::{Retrieve, Uri};
use serde_json::Value;

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
use crate::HttpOptions;

/// Error that can occur when creating an HTTP retriever.
#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
#[derive(Debug)]
pub enum HttpRetrieverError {
    /// Failed to read certificate file.
    CertificateRead {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    /// Failed to parse certificate.
    CertificateParse {
        path: std::path::PathBuf,
        source: reqwest::Error,
    },
    /// Failed to build HTTP client.
    ClientBuild(reqwest::Error),
}

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
impl std::fmt::Display for HttpRetrieverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CertificateRead { path, source } => {
                write!(
                    f,
                    "Failed to read certificate file '{}': {source}",
                    path.display()
                )
            }
            Self::CertificateParse { path, source } => {
                write!(
                    f,
                    "Failed to parse certificate '{}': {source}",
                    path.display()
                )
            }
            Self::ClientBuild(e) => write!(f, "Failed to build HTTP client: {e}"),
        }
    }
}

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
impl std::error::Error for HttpRetrieverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CertificateRead { source, .. } => Some(source),
            Self::CertificateParse { source, .. } | Self::ClientBuild(source) => Some(source),
        }
    }
}

/// Load a certificate from a PEM file.
#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
fn load_certificate(path: &std::path::Path) -> Result<reqwest::Certificate, HttpRetrieverError> {
    let cert_data = std::fs::read(path).map_err(|e| HttpRetrieverError::CertificateRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    reqwest::Certificate::from_pem(&cert_data).map_err(|e| HttpRetrieverError::CertificateParse {
        path: path.to_path_buf(),
        source: e,
    })
}

/// Configure an HTTP client builder with the given options.
/// Works with both `reqwest::ClientBuilder` and `reqwest::blocking::ClientBuilder`.
#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
macro_rules! configure_http_client {
    ($builder:expr, $options:expr) => {{
        let mut builder = $builder;
        if let Some(connect_timeout) = $options.connect_timeout {
            builder = builder.connect_timeout(connect_timeout);
        }
        if let Some(timeout) = $options.timeout {
            builder = builder.timeout(timeout);
        }
        if $options.danger_accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
        }
        if let Some(ref cert_path) = &$options.root_certificate {
            builder = builder.add_root_certificate(load_certificate(cert_path)?);
        }
        builder
    }};
}

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
fn install_tls_provider() {
    // When both features are enabled (e.g. `--all-features`), keep aws-lc-rs
    // as the effective default provider.
    #[cfg(feature = "tls-aws-lc-rs")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    #[cfg(all(not(feature = "tls-aws-lc-rs"), feature = "tls-ring"))]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub(crate) struct OfflineRetriever;

impl Retrieve for OfflineRetriever {
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        Err(format!("Retrieval is disabled, cannot fetch {uri}").into())
    }
}

#[cfg(feature = "resolve-async")]
#[cfg_attr(target_family = "wasm", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_family = "wasm"), async_trait::async_trait)]
impl referencing::AsyncRetrieve for OfflineRetriever {
    async fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        Err(format!("Retrieval is disabled, cannot fetch {uri}").into())
    }
}

#[derive(Default)]
pub(crate) struct DefaultRetriever {
    #[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
    blocking: std::sync::OnceLock<reqwest::blocking::Client>,
    #[cfg(all(feature = "resolve-http", feature = "resolve-async", not(target_arch = "wasm32")))]
    asynchronous: std::sync::OnceLock<reqwest::Client>,
}

type RetrievalError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn normalized_scheme(uri: &Uri<String>) -> &str {
    let scheme = uri.scheme().as_str();
    if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("file") {
        "file"
    } else {
        scheme
    }
}

#[cfg(all(
    feature = "resolve-http",
    any(not(target_arch = "wasm32"), all(feature = "resolve-async", target_os = "none"))
))]
fn require_success(status: reqwest::StatusCode, uri: &Uri<String>) -> Result<(), RetrievalError> {
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("Schema retrieval for {uri} returned HTTP {status}").into())
    }
}

#[cfg(all(feature = "resolve-file", not(target_arch = "wasm32")))]
fn file_path(uri: &Uri<String>) -> Result<std::path::PathBuf, RetrievalError> {
    use percent_encoding::percent_decode_str;
    use std::path::PathBuf;

    if let Some(authority) = uri.authority() {
        let host = authority.host();
        if authority.userinfo().is_some()
            || authority.port().is_some()
            || !(host.is_empty() || host.eq_ignore_ascii_case("localhost"))
        {
            return Err("Only local file URIs without credentials or a port are supported".into());
        }
    }

    let path = uri
        .path()
        .as_str()
        .strip_prefix('/')
        .ok_or("File URI must have an absolute path")?;

    #[cfg(windows)]
    {
        let (drive, tail) = path.split_once('/').ok_or("File URI must have an absolute drive path")?;
        let drive = percent_decode_str(drive).decode_utf8()?;
        if !matches!(drive.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
            return Err("File URI must have an absolute drive path".into());
        }
        let mut native = PathBuf::from(format!("{drive}\\"));
        for segment in tail.split('/') {
            let segment = percent_decode_str(segment).decode_utf8()?;
            if segment.contains(['/', '\\', ':', '\0']) {
                return Err("Invalid character in file URI path segment".into());
            }
            native.push(segment.as_ref());
        }
        Ok(native)
    }
    #[cfg(not(windows))]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let mut native = PathBuf::from("/");
        for segment in path.split('/') {
            let decoded: Vec<_> = percent_decode_str(segment).collect();
            if decoded.iter().any(|byte| matches!(byte, b'/' | 0)) {
                return Err("Invalid character in file URI path segment".into());
            }
            native.push(OsStr::from_bytes(&decoded));
        }
        Ok(native)
    }
}

#[cfg(all(feature = "resolve-file", target_arch = "wasm32", not(target_os = "unknown")))]
fn file_path(uri: &Uri<String>) -> Result<std::path::PathBuf, RetrievalError> {
    Ok(std::path::PathBuf::from(uri.path().as_str()))
}

#[cfg(all(feature = "resolve-file", not(all(target_arch = "wasm32", target_os = "unknown"))))]
fn read_file(path: &std::path::Path) -> Result<Value, RetrievalError> {
    if !std::fs::metadata(path)?.is_file() {
        return Err("Schema file URI must refer to a regular file".into());
    }
    let file = std::fs::File::open(path)?;
    Ok(serde_json::from_reader(std::io::BufReader::new(file))?)
}

#[cfg(all(
    feature = "resolve-file",
    feature = "resolve-async",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
async fn read_file_async(uri: &Uri<String>) -> Result<Value, RetrievalError> {
    // Started blocking reads are not interruptible. Only regular files are supported.
    let path = file_path(uri)?;
    tokio::task::spawn_blocking(move || read_file(&path)).await?
}

/// HTTP-based schema retriever with configurable client options.
///
/// This retriever fetches external schemas over HTTP/HTTPS using a
/// configured [`reqwest`](https://docs.rs/reqwest) client.
///
/// # Example
///
/// ```rust,no_run
/// use std::time::Duration;
/// use jsonschema::{HttpOptions, HttpRetriever};
///
/// let http_options = HttpOptions::new()
///     .timeout(Duration::from_secs(30));
///
/// let retriever = HttpRetriever::new(&http_options)
///     .expect("Failed to create HTTP retriever");
/// ```
#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
#[derive(Debug)]
pub struct HttpRetriever {
    client: reqwest::blocking::Client,
}

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
impl HttpRetriever {
    /// Create a new HTTP retriever with the given options.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The certificate file cannot be read
    /// - The certificate is not valid PEM
    /// - The HTTP client cannot be built
    pub fn new(options: &HttpOptions) -> Result<Self, HttpRetrieverError> {
        install_tls_provider();

        let builder = configure_http_client!(reqwest::blocking::Client::builder(), options);
        Ok(Self {
            client: builder.build().map_err(HttpRetrieverError::ClientBuild)?,
        })
    }
}

#[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
impl Retrieve for HttpRetriever {
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        match normalized_scheme(uri) {
            "http" | "https" => {
                let response = self.client.get(uri.as_str()).send()?.error_for_status()?;
                require_success(response.status(), uri)?;
                Ok(response.json()?)
            }
            "file" => {
                #[cfg(feature = "resolve-file")]
                {
                    read_file(&file_path(uri)?)
                }
                #[cfg(not(feature = "resolve-file"))]
                {
                    Err("`resolve-file` feature or a custom resolver is required to resolve external schemas via files".into())
                }
            }
            scheme => Err(format!("Unknown scheme {scheme}").into()),
        }
    }
}

/// Async HTTP-based schema retriever with configurable client options.
///
/// This retriever fetches external schemas over HTTP/HTTPS using a
/// configured async [`reqwest`](https://docs.rs/reqwest) client.
#[cfg(all(
    feature = "resolve-http",
    feature = "resolve-async",
    not(target_arch = "wasm32")
))]
#[derive(Debug)]
pub struct AsyncHttpRetriever {
    client: reqwest::Client,
}

#[cfg(all(
    feature = "resolve-http",
    feature = "resolve-async",
    not(target_arch = "wasm32")
))]
impl AsyncHttpRetriever {
    /// Create a new async HTTP retriever with the given options.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The certificate file cannot be read
    /// - The certificate is not valid PEM
    /// - The HTTP client cannot be built
    pub fn new(options: &HttpOptions) -> Result<Self, HttpRetrieverError> {
        install_tls_provider();

        let builder = configure_http_client!(reqwest::Client::builder(), options);
        Ok(Self {
            client: builder.build().map_err(HttpRetrieverError::ClientBuild)?,
        })
    }
}

#[cfg(all(
    feature = "resolve-http",
    feature = "resolve-async",
    not(target_arch = "wasm32")
))]
#[async_trait::async_trait]
impl referencing::AsyncRetrieve for AsyncHttpRetriever {
    async fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        match normalized_scheme(uri) {
            "http" | "https" => {
                let response = self.client.get(uri.as_str()).send().await?.error_for_status()?;
                require_success(response.status(), uri)?;
                Ok(response.json().await?)
            }
            "file" => {
                #[cfg(feature = "resolve-file")]
                {
                    read_file_async(uri).await
                }
                #[cfg(not(feature = "resolve-file"))]
                {
                    Err("`resolve-file` feature or a custom resolver is required to resolve external schemas via files".into())
                }
            }
            scheme => Err(format!("Unknown scheme {scheme}").into()),
        }
    }
}

impl Retrieve for DefaultRetriever {
    #[allow(unused)]
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            Err("External references are not supported on wasm32-unknown-unknown".into())
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        match normalized_scheme(uri) {
            "http" | "https" => {
                #[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
                {
                    let client = match self.blocking.get() {
                        Some(client) => client,
                        None => {
                            install_tls_provider();
                            let client = reqwest::blocking::Client::builder().build()?;
                            self.blocking.get_or_init(|| client)
                        }
                    };
                    let response = client.get(uri.as_str()).send()?.error_for_status()?;
                    require_success(response.status(), uri)?;
                    Ok(response.json()?)
                }
                #[cfg(all(feature = "resolve-http", target_arch = "wasm32"))]
                {
                    Err("Synchronous HTTP retrieval is not supported on wasm32 targets. Use async_validator_for with the resolve-async feature instead".into())
                }
                #[cfg(not(feature = "resolve-http"))]
                {
                    Err("`resolve-http` feature or a custom resolver is required to resolve external schemas via HTTP".into())
                }
            }
            "file" => {
                #[cfg(feature = "resolve-file")]
                {
                    read_file(&file_path(uri)?)
                }
                #[cfg(not(feature = "resolve-file"))]
                {
                    Err("`resolve-file` feature or a custom resolver is required to resolve external schemas via files".into())
                }
            }
            scheme => Err(format!("Unknown scheme {scheme}").into()),
        }
    }
}

#[cfg(feature = "resolve-async")]
#[cfg_attr(target_family = "wasm", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_family = "wasm"), async_trait::async_trait)]
impl referencing::AsyncRetrieve for DefaultRetriever {
    #[allow(unused)]
    async fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, RetrievalError> {
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            Err("External references are not supported on wasm32-unknown-unknown".into())
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        match normalized_scheme(uri) {
            "http" | "https" => {
                #[cfg(all(feature = "resolve-http", not(target_arch = "wasm32")))]
                {
                    let client = match self.asynchronous.get() {
                        Some(client) => client,
                        None => {
                            install_tls_provider();
                            let client = reqwest::Client::builder().build()?;
                            self.asynchronous.get_or_init(|| client)
                        }
                    };
                    let response = client.get(uri.as_str()).send().await?.error_for_status()?;
                    require_success(response.status(), uri)?;
                    Ok(response.json().await?)
                }
                #[cfg(all(
                    feature = "resolve-http",
                    target_arch = "wasm32",
                    any(target_os = "unknown", target_os = "none"),
                ))]
                {
                    let response = reqwest::get(uri.as_str()).await?.error_for_status()?;
                    require_success(response.status(), uri)?;
                    Ok(response.json().await?)
                }
                #[cfg(all(
                    feature = "resolve-http",
                    target_arch = "wasm32",
                    not(any(target_os = "unknown", target_os = "none")),
                ))]
                {
                    Err("HTTP retrieval is not supported on this wasm32 target; provide a custom `AsyncRetrieve` to resolve external schemas via HTTP".into())
                }
                #[cfg(not(feature = "resolve-http"))]
                Err("`resolve-http` feature or a custom resolver is required to resolve external schemas via HTTP".into())
            }
            "file" => {
                #[cfg(feature = "resolve-file")]
                {
                    read_file_async(uri).await
                }
                #[cfg(not(feature = "resolve-file"))]
                {
                    Err("`resolve-file` feature or a custom resolver is required to resolve external schemas via files".into())
                }
            }
            scheme => Err(format!("Unknown scheme {scheme}").into()),
        }
    }
}
