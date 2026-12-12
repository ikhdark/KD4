use std::pin::Pin;
use std::time::Duration;

use crate::AuthError;
use crate::AuthProvider;
use crate::SharedAuthProvider;
use bytes::Bytes;
use codex_http_client::BuildRouteAwareHttpClientError;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareClientPoolError;
use codex_http_client::RouteAwareRequestBuilder;
use codex_http_client::RouteAwareRequestError;
use futures::Stream;
use http::Method;
use http::StatusCode;
use http::header::CONTENT_LENGTH;
use http::header::CONTENT_TYPE;
use serde::Deserialize;
use tokio::time::Instant;

pub const OPENAI_FILE_URI_PREFIX: &str = "sediment://";
pub const OPENAI_FILE_UPLOAD_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

const OPENAI_FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const OPENAI_FILE_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(5);
// Bound the number of in-progress allocations and detached rollback tasks.
static OPENAI_FILE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
const OPENAI_FILE_CONTROL_BODY_LIMIT: usize = 64 * 1024;
const OPENAI_FILE_ERROR_BODY_LIMIT: usize = 4 * 1024;
const OPENAI_FILE_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(1);
/// Slowest sustained blob-upload rate still treated as progress. The upload's
/// whole-request timeout grows with the file so files up to the size limit remain
/// uploadable on ordinary uplinks while a stalled transfer is still bounded.
const OPENAI_FILE_UPLOAD_MIN_BYTES_PER_SECOND: u64 = 256 * 1024;
const OPENAI_FILE_FINALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const OPENAI_FILE_FINALIZE_RETRY_DELAY: Duration = Duration::from_millis(250);
const OPENAI_FILE_BLOB_MAX_RETRIES: u32 = 4;
const OPENAI_FILE_BLOB_RETRY_DELAY: Duration = Duration::from_millis(250);
const OPENAI_FILE_BLOB_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const OPENAI_FILE_BLOB_DRAIN_LIMIT: usize = 16 * 1024;
const OPENAI_FILE_USE_CASE: &str = "codex";

enum OpenAiFileContents {
    Stream(Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>),
    Replayable(Bytes),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedOpenAiFile {
    pub file_id: String,
    pub uri: String,
    pub download_url: String,
    pub file_name: String,
    pub file_size_bytes: u64,
    pub mime_type: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenAiFileError {
    #[error("OpenAI file base URL must be an absolute HTTP(S) URL")]
    InvalidBaseUrl,
    #[error("failed to authenticate OpenAI file request to {url}: {source}")]
    Auth {
        url: String,
        #[source]
        source: AuthError,
    },
    #[error(
        "file `{file_name}` is too large: {size_bytes} bytes exceeds the limit of {limit_bytes} bytes"
    )]
    FileTooLarge {
        file_name: String,
        size_bytes: u64,
        limit_bytes: u64,
    },
    #[error("failed to send OpenAI file request to {url}: {source}")]
    Request {
        url: String,
        #[source]
        source: RouteAwareRequestError,
    },
    #[error("signed file upload request failed: {category}")]
    SignedUploadRequest { category: &'static str },
    #[error(
        "OpenAI file response from {url} was incomplete after HTTP {status} (request ID: {request_id:?}): {source}"
    )]
    IncompleteControlResponse {
        url: String,
        status: StatusCode,
        request_id: Option<String>,
        #[source]
        source: RouteAwareRequestError,
    },
    #[error("OpenAI file request to {url} failed with status {status}: {body}")]
    UnexpectedStatus {
        url: String,
        status: StatusCode,
        body: String,
    },
    #[error(
        "OpenAI file response from {url} with status {status} exceeds the {limit_bytes}-byte limit (request ID: {request_id:?})"
    )]
    ControlResponseTooLarge {
        url: String,
        status: StatusCode,
        limit_bytes: usize,
        request_id: Option<String>,
    },
    #[error("failed to parse OpenAI file response from {url}: {source}")]
    Decode {
        url: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to build OpenAI file client for {url}: {source}")]
    ClientBuild {
        url: String,
        #[source]
        source: BuildRouteAwareHttpClientError,
    },
    #[error("OpenAI file upload for `{file_id}` is not ready yet")]
    UploadNotReady { file_id: String },
    #[error("OpenAI file upload for `{file_id}` failed: {message}")]
    UploadFailed { file_id: String, message: String },
    #[error(
        "{source}; additionally failed to delete remote file `{file_id}` during rollback: {rollback}"
    )]
    RollbackFailed {
        file_id: String,
        #[source]
        source: Box<OpenAiFileError>,
        rollback: Box<OpenAiFileError>,
    },
}

#[derive(Deserialize)]
struct CreateFileResponse {
    file_id: String,
    upload_url: String,
}

#[derive(Deserialize)]
struct CreatedFileId {
    file_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
struct DownloadLinkResponse {
    status: String,
    download_url: Option<String>,
    file_name: Option<String>,
    mime_type: Option<String>,
    error_message: Option<String>,
}

pub fn openai_file_uri(file_id: &str) -> String {
    format!("{OPENAI_FILE_URI_PREFIX}{file_id}")
}

/// Deletes a previously created OpenAI file.
///
/// This is intentionally idempotent so callers can use it for best-effort rollback after a
/// multi-file upload fails partway through.
pub async fn delete_openai_file(
    base_url: &str,
    auth: &dyn AuthProvider,
    http_client_factory: &HttpClientFactory,
    file_id: &str,
) -> Result<(), OpenAiFileError> {
    let http_clients = openai_file_http_client_pool(http_client_factory);
    delete_openai_file_with_pool(base_url, auth, &http_clients, file_id).await
}

pub async fn delete_openai_file_with_pool(
    base_url: &str,
    auth: &dyn AuthProvider,
    http_clients: &RouteAwareClientPool,
    file_id: &str,
) -> Result<(), OpenAiFileError> {
    delete_openai_file_before(
        base_url,
        auth,
        http_clients,
        file_id,
        Instant::now() + OPENAI_FILE_REQUEST_TIMEOUT,
    )
    .await
}

async fn delete_openai_file_before(
    base_url: &str,
    auth: &dyn AuthProvider,
    http_clients: &RouteAwareClientPool,
    file_id: &str,
    deadline: Instant,
) -> Result<(), OpenAiFileError> {
    let delete_url = file_endpoint_url(base_url, Some(file_id), false)?;
    send_file_control_request(
        http_clients,
        auth,
        codex_client::Request::new(Method::DELETE, delete_url),
        deadline,
    )
    .await?;
    Ok(())
}

fn percent_encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn validate_file_id(file_id: &str) -> Result<(), OpenAiFileError> {
    let message = if matches!(file_id, "." | "..") {
        "invalid dot-segment file ID"
    } else if file_id.trim().is_empty() {
        "empty file ID"
    } else {
        return Ok(());
    };
    Err(OpenAiFileError::UploadFailed {
        file_id: file_id.into(),
        message: message.into(),
    })
}

fn file_endpoint_url(
    base_url: &str,
    file_id: Option<&str>,
    uploaded: bool,
) -> Result<String, OpenAiFileError> {
    let mut url = url::Url::parse(base_url).map_err(|_| OpenAiFileError::InvalidBaseUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.cannot_be_a_base() {
        return Err(OpenAiFileError::InvalidBaseUrl);
    }
    let mut path = format!("{}/files", url.path().trim_end_matches('/'));
    if let Some(file_id) = file_id {
        validate_file_id(file_id)?;
        path.push('/');
        path.push_str(&percent_encode_path_segment(file_id));
    }
    if uploaded { path.push_str("/uploaded"); }
    url.set_path(&path);
    Ok(url.to_string())
}

pub async fn upload_openai_file(
    base_url: &str,
    auth: SharedAuthProvider,
    http_client_factory: &HttpClientFactory,
    file_name: String,
    file_size_bytes: u64,
    contents: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Result<UploadedOpenAiFile, OpenAiFileError> {
    let http_clients = openai_file_http_client_pool(http_client_factory);
    upload_openai_file_with_pool(
        base_url,
        auth,
        &http_clients,
        file_name,
        file_size_bytes,
        contents,
    )
    .await
}

pub async fn upload_openai_file_with_pool(
    base_url: &str,
    auth: SharedAuthProvider,
    http_clients: &RouteAwareClientPool,
    file_name: String,
    file_size_bytes: u64,
    contents: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Result<UploadedOpenAiFile, OpenAiFileError> {
    upload_openai_file_contents_with_pool(
        base_url,
        auth,
        http_clients,
        file_name,
        file_size_bytes,
        OpenAiFileContents::Stream(Box::pin(contents)),
    )
    .await
}

/// Uploads immutable staged bytes, allowing bounded retries of the same blob PUT.
/// File allocation and finalization are never replayed by the blob retry loop.
pub async fn upload_openai_file_bytes_with_pool(
    base_url: &str,
    auth: SharedAuthProvider,
    http_clients: &RouteAwareClientPool,
    file_name: String,
    contents: Bytes,
) -> Result<UploadedOpenAiFile, OpenAiFileError> {
    upload_openai_file_contents_with_pool(
        base_url,
        auth,
        http_clients,
        file_name,
        u64::try_from(contents.len()).unwrap_or(u64::MAX),
        OpenAiFileContents::Replayable(contents),
    )
    .await
}

async fn upload_openai_file_contents_with_pool(
    base_url: &str,
    auth: SharedAuthProvider,
    http_clients: &RouteAwareClientPool,
    file_name: String,
    file_size_bytes: u64,
    contents: OpenAiFileContents,
) -> Result<UploadedOpenAiFile, OpenAiFileError> {
    if file_size_bytes > OPENAI_FILE_UPLOAD_LIMIT_BYTES {
        return Err(OpenAiFileError::FileTooLarge {
            file_name,
            size_bytes: file_size_bytes,
            limit_bytes: OPENAI_FILE_UPLOAD_LIMIT_BYTES,
        });
    }

    let slot = OPENAI_FILE_SLOTS.acquire().await.map_err(|_| {
        OpenAiFileError::UploadFailed {
            file_id: String::new(),
            message: "file upload admission closed".into(),
        }
    })?;
    let pending_file = |file_id| UploadRollback(Some(PendingFileRollback {
        base_url: base_url.to_owned(),
        auth: auth.clone(),
        http_clients: http_clients.clone(),
        file_id,
        _slot: slot,
    }));
    let create_deadline = Instant::now() + OPENAI_FILE_REQUEST_TIMEOUT;
    let create_url = file_endpoint_url(base_url, None, false)?;
    let create_request = codex_client::Request::new(Method::POST, create_url.clone())
        .with_json(&serde_json::json!({
            "file_name": file_name.as_str(),
            "file_size": file_size_bytes,
            "use_case": OPENAI_FILE_USE_CASE,
        }));
    let create_body =
        send_file_control_request(http_clients, auth.as_ref(), create_request, create_deadline).await?;
    let create_payload: CreateFileResponse = match serde_json::from_str(&create_body) {
        Ok(payload) => payload,
        Err(source) => {
            let error = OpenAiFileError::Decode {
                url: diagnostic_url(&create_url),
                source,
            };
            // Only recover an ID from a JSON object with an unambiguous file_id field.
            // The full decode is still required before attempting the blob upload.
            if create_body.trim_start().starts_with('{')
                && let Ok(CreatedFileId { file_id }) = serde_json::from_str(&create_body)
                && validate_file_id(&file_id).is_ok()
            {
                return Err(pending_file(file_id).rollback(error).await);
            }
            return Err(error);
        }
    };
    // A fully decoded allocation still must be usable before sending the blob.
    // An invalid ID cannot name a rollback target either.
    let finalize_url = file_endpoint_url(base_url, Some(&create_payload.file_id), true)?;
    let rollback = pending_file(create_payload.file_id.clone());
    let upload_result: Result<UploadedOpenAiFile, OpenAiFileError> = async {
        let upload_timeout = openai_file_upload_timeout(file_size_bytes);
        let upload_deadline = Instant::now() + upload_timeout;
        let blob_request = |timeout| http_clients
            .request(Method::PUT, &create_payload.upload_url)
            .redirect_filter(|_| false)
            .timeout(timeout)
            .deadline(upload_deadline)
            .header("x-ms-blob-type", "BlockBlob")
            .header(CONTENT_LENGTH, file_size_bytes);
        let request = blob_request(upload_timeout);
        let (mut request, replayable_contents) = match contents {
            OpenAiFileContents::Stream(contents) => (request.body_stream(contents), None),
            OpenAiFileContents::Replayable(contents) => {
                (request.body(contents.clone()), Some(contents))
            }
        };
        let mut retries = 0;
        let upload_timed_out = || OpenAiFileError::SignedUploadRequest { category: "deadline" };
        loop {
            if Instant::now() >= upload_deadline {
                return Err(upload_timed_out());
            }
            let response = tokio::time::timeout_at(
                upload_deadline,
                codex_http_client::with_dispatch_guard(auth.dispatch_guard(), request.send()),
            )
            .await
            .map_err(|_| upload_timed_out())?;
            if Instant::now() >= upload_deadline {
                return Err(upload_timed_out());
            }
            let attempt_finished = Instant::now();
            let (error, retryable, server_advice) = match response {
                Ok(response) => {
                    let status = response.status();
                    let server_advice = blob_upload_retry_after(response.headers());
                    drain_blob_response(response, upload_deadline).await;
                    if status.is_success() {
                        break;
                    }
                    (OpenAiFileError::UnexpectedStatus {
                        url: "signed file upload URL".to_owned(),
                        status,
                        body: "response body omitted".to_owned(),
                    }, matches!(status, StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT), server_advice)
                }
                Err(source) => {
                    let retryable = source.is_timeout() || source.is_connect()
                        || source.is_body() || source.is_request();
                    (OpenAiFileError::SignedUploadRequest { category: source.safe_category() }, retryable, None)
                }
            };
            let retry_at = server_advice.map(codex_http_client::RetryAfter::deadline)
                .unwrap_or_else(|| attempt_finished
                    + OPENAI_FILE_BLOB_RETRY_DELAY.saturating_mul(1 << retries));
            if retryable
                && retries < OPENAI_FILE_BLOB_MAX_RETRIES
                && let Some(contents) = replayable_contents.as_ref()
                && retry_at < upload_deadline
            {
                tokio::time::sleep_until(retry_at).await;
                if let Some(remaining) = upload_deadline.checked_duration_since(Instant::now()) {
                    request = blob_request(remaining).body(contents.clone());
                    retries += 1;
                    continue;
                }
            }
            return Err(error);
        }

        let finalize_deadline = Instant::now() + OPENAI_FILE_FINALIZE_TIMEOUT;
        let finalize_timed_out = || OpenAiFileError::UploadNotReady {
            file_id: create_payload.file_id.clone(),
        };
        loop {
            if Instant::now() >= finalize_deadline {
                return Err(finalize_timed_out());
            }
            let request = codex_client::Request::new(Method::POST, finalize_url.clone())
                .with_json(&serde_json::json!({}));
            let finalize_result =
                send_file_control_request(http_clients, auth.as_ref(), request, finalize_deadline).await;
            if Instant::now() >= finalize_deadline {
                return Err(finalize_timed_out());
            }
            let finalize_body = finalize_result?;
            let finalize_payload = serde_json::from_str::<DownloadLinkResponse>(&finalize_body);
            if Instant::now() >= finalize_deadline {
                return Err(finalize_timed_out());
            }
            let finalize_payload = finalize_payload.map_err(|source| OpenAiFileError::Decode {
                url: diagnostic_url(&finalize_url),
                source,
            })?;
            match finalize_payload.status.as_str() {
                "success" => {
                    return Ok(UploadedOpenAiFile {
                        file_id: create_payload.file_id.clone(),
                        uri: openai_file_uri(&create_payload.file_id),
                        download_url: finalize_payload.download_url.ok_or_else(|| {
                            OpenAiFileError::UploadFailed {
                                file_id: create_payload.file_id.clone(),
                                message: "missing download_url".to_string(),
                            }
                        })?,
                        file_name: finalize_payload.file_name.unwrap_or(file_name),
                        file_size_bytes,
                        mime_type: finalize_payload.mime_type,
                    });
                }
                "retry" => {
                    let retry_deadline =
                        (Instant::now() + OPENAI_FILE_FINALIZE_RETRY_DELAY).min(finalize_deadline);
                    tokio::time::sleep_until(retry_deadline).await;
                    if Instant::now() >= finalize_deadline {
                        return Err(OpenAiFileError::UploadNotReady {
                            file_id: create_payload.file_id.clone(),
                        });
                    }
                }
                _ => {
                    return Err(OpenAiFileError::UploadFailed {
                        file_id: create_payload.file_id.clone(),
                        message: finalize_payload
                            .error_message
                            .unwrap_or_else(|| "upload finalization returned an error".to_string()),
                    });
                }
            }
        }
    }
    .await;

    match upload_result {
        Ok(uploaded) => {
            rollback.disarm();
            Ok(uploaded)
        }
        Err(source) => Err(rollback.rollback(source).await),
    }
}

struct PendingFileRollback {
    base_url: String,
    auth: SharedAuthProvider,
    http_clients: RouteAwareClientPool,
    file_id: String,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

impl PendingFileRollback {
    async fn delete(&self) -> Result<(), OpenAiFileError> {
        delete_openai_file_before(
            &self.base_url,
            self.auth.as_ref(),
            &self.http_clients,
            &self.file_id,
            Instant::now() + OPENAI_FILE_ROLLBACK_TIMEOUT,
        ).await
    }
}

struct UploadRollback(Option<PendingFileRollback>);

impl UploadRollback {
    fn disarm(mut self) {
        self.0 = None;
    }

    async fn rollback(mut self, source: OpenAiFileError) -> OpenAiFileError {
        let Some(pending) = self.0.as_ref() else {
            return source;
        };
        let result = pending.delete().await;
        let pending = self.0.take();
        match (result, pending) {
            (Err(rollback), Some(pending)) => OpenAiFileError::RollbackFailed {
                file_id: pending.file_id,
                source: Box::new(source),
                rollback: Box::new(rollback),
            },
            _ => source,
        }
    }
}

impl Drop for UploadRollback {
    fn drop(&mut self) {
        let Some(pending) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Keep one owned cleanup attempt when the caller drops the upload.
            // DELETE remains idempotent if an explicit rollback raced cancellation.
            runtime.spawn(async move {
                if pending.delete().await.is_err() {
                    tracing::warn!(file_id = %pending.file_id, "cancelled OpenAI file rollback failed");
                }
            });
        } else {
            tracing::warn!(file_id = %pending.file_id, "no runtime available for cancelled OpenAI file rollback");
        }
    }
}

fn openai_file_upload_timeout(file_size_bytes: u64) -> Duration {
    OPENAI_FILE_REQUEST_TIMEOUT.saturating_add(Duration::from_secs(
        file_size_bytes.div_ceil(OPENAI_FILE_UPLOAD_MIN_BYTES_PER_SECOND),
    ))
}

async fn drain_blob_response(mut response: HttpResponse, upload_deadline: Instant) {
    // Keep connection reuse opportunistic: the signed endpoint's body does not
    // determine success or retry, and is never collected or logged.
    let drain_deadline = upload_deadline.min(Instant::now() + OPENAI_FILE_BLOB_DRAIN_TIMEOUT);
    let mut remaining = OPENAI_FILE_BLOB_DRAIN_LIMIT;
    while remaining > 0 && Instant::now() < drain_deadline {
        let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(drain_deadline, response.chunk()).await
        else {
            break;
        };
        remaining = remaining.saturating_sub(chunk.len());
    }
}

fn blob_upload_retry_after(headers: &http::HeaderMap) -> Option<codex_http_client::RetryAfter> {
    headers.get("x-ms-retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .and_then(|delay| codex_http_client::RetryAfter::from_delay(Duration::from_millis(delay)))
        .or_else(|| codex_http_client::RetryAfter::from_headers(headers))
}

async fn send_file_control_request(
    http_clients: &RouteAwareClientPool,
    auth: &dyn AuthProvider,
    request: codex_client::Request,
    deadline: Instant,
) -> Result<String, OpenAiFileError> {
    let url = diagnostic_url(&request.url);
    let delete = request.method == Method::DELETE;
    let timed_out = || request_error(&url, RouteAwareRequestError::Timeout);
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    let send = async {
        let request = authorized_request(http_clients, auth, request, deadline).await?;
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        codex_http_client::with_dispatch_guard(auth.dispatch_guard(), request.send())
            .await
            .map_err(|source| request_error(&url, source))
    };
    let mut response = match tokio::time::timeout_at(deadline, send).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if Instant::now() < deadline => return Err(error),
        _ => return Err(timed_out()),
    };
    let status = response.status();
    let request_id = file_response_request_id(response.headers());
    let incomplete_response = |source: RouteAwareRequestError| {
        OpenAiFileError::IncompleteControlResponse {
            url: url.clone(),
            status,
            request_id: request_id.clone(),
            source: source.without_url(),
        }
    };
    let incomplete_timeout = || incomplete_response(RouteAwareRequestError::Timeout);
    if delete && (status.is_success() || status == StatusCode::NOT_FOUND) {
        if Instant::now() >= deadline {
            return Err(incomplete_timeout());
        }
        return Ok(String::new());
    }
    let success = status.is_success();
    let (limit, body_deadline) = if success {
        (OPENAI_FILE_CONTROL_BODY_LIMIT, deadline)
    } else {
        (
            OPENAI_FILE_ERROR_BODY_LIMIT,
            deadline.min(Instant::now() + OPENAI_FILE_ERROR_BODY_TIMEOUT),
        )
    };
    let mut body = Vec::new();
    let incomplete = loop {
        if Instant::now() >= body_deadline {
            if success {
                return Err(incomplete_timeout());
            }
            break Some("deadline reached");
        }
        let chunk = match tokio::time::timeout_at(body_deadline, response.chunk()).await {
            Ok(chunk) if Instant::now() < body_deadline => chunk,
            _ if success => return Err(incomplete_timeout()),
            _ => break Some("deadline reached"),
        };
        match chunk {
            Ok(Some(chunk)) => {
                let remaining = limit - body.len();
                if chunk.len() > remaining {
                    if success {
                        return Err(OpenAiFileError::ControlResponseTooLarge {
                            url,
                            status,
                            limit_bytes: limit,
                            request_id,
                        });
                    }
                    body.extend_from_slice(&chunk[..remaining]);
                    break Some("diagnostic byte limit reached");
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break None,
            Err(source) if success => return Err(incomplete_response(source.into())),
            Err(source) if source.is_timeout() => break Some("response body timed out"),
            Err(_) => break Some("body read failed"),
        }
    };
    // Decode only the retained bytes with the original Content-Type, preserving
    // reqwest's charset and BOM handling for responses within the byte cap.
    let mut bounded_response = http::Response::new(Bytes::from(body));
    if let Some(content_type) = response.headers().get(CONTENT_TYPE) {
        bounded_response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type.clone());
    }
    drop(response);
    let body = HttpResponse::from(bounded_response).text().await;
    if success {
        if Instant::now() >= deadline {
            return Err(incomplete_timeout());
        }
        return body.map_err(|source| incomplete_response(source.into()));
    }
    let mut body = body.unwrap_or_default();
    if let Some(reason) = incomplete {
        body.push_str(&format!("\n[HTTP error body incomplete: {reason}]"));
    }
    if let Some(request_id) = request_id {
        body.push_str(&format!("\n[request ID: {request_id:?}]"));
    }
    Err(OpenAiFileError::UnexpectedStatus { url, status, body })
}

fn file_response_request_id(headers: &http::HeaderMap) -> Option<String> {
    const MAX_REQUEST_ID_BYTES: usize = 128;
    ["x-request-id", "request-id", "x-oai-request-id", "x-ms-request-id"]
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok())
        .find(|value| !value.is_empty())
        .map(|value| {
            // HeaderValue::to_str only accepts visible ASCII.
            if value.len() > MAX_REQUEST_ID_BYTES {
                format!("{}…", &value[..MAX_REQUEST_ID_BYTES])
            } else {
                value.to_owned()
            }
        })
}

async fn authorized_request(
    http_clients: &RouteAwareClientPool,
    auth: &dyn AuthProvider,
    mut request: codex_client::Request,
    deadline: Instant,
) -> Result<RouteAwareRequestBuilder, OpenAiFileError> {
    let url = diagnostic_url(&request.url);
    request.timeout = Some(deadline.saturating_duration_since(Instant::now()));
    let request = request.into_prepared_async().await
        .map_err(|message| OpenAiFileError::Auth { url: url.clone(), source: AuthError::Build(message) })?;
    let request = auth.apply_auth(request).await
        .map_err(|source| OpenAiFileError::Auth {
            url: url.clone(),
            source,
        })?;
    let prepared = request.prepare_body_for_send()
        .map_err(|message| OpenAiFileError::Auth { url, source: AuthError::Build(message) })?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let timeout = request.timeout.map_or(remaining, |timeout| timeout.min(remaining));
    let mut builder = http_clients.request(request.method.clone(), &request.url)
        .headers(prepared.headers.clone())
        .timeout(timeout)
        .deadline(deadline);
    if request.body.is_some() { builder = builder.body(prepared.body_bytes()); }
    Ok(builder)
}

pub fn openai_file_http_client_pool(
    http_client_factory: &HttpClientFactory,
) -> RouteAwareClientPool {
    RouteAwareClientPool::new_without_request_logging(
        http_client_factory.clone(),
        ClientRouteClass::Api,
    )
}

fn request_error(url: &str, source: RouteAwareRequestError) -> OpenAiFileError {
    let url = diagnostic_url(url);
    match source.without_url() {
        RouteAwareRequestError::Route(RouteAwareClientPoolError::Build(source)) => {
            OpenAiFileError::ClientBuild { url, source }
        }
        source => OpenAiFileError::Request { url, source },
    }
}

pub(crate) fn diagnostic_url(value: &str) -> String {
    let Ok(mut url) = url::Url::parse(value) else {
        return "<invalid URL>".to_string();
    };
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

