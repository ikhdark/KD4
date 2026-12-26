use crate::auth::SharedAuthProvider;
use crate::endpoint::session::EndpointSession;
use crate::endpoint::json_jobs::process_json_response;
use crate::error::ApiError;
use crate::provider::Provider;
use codex_http_client::HttpTransport;
use codex_http_client::RequestTelemetry;
use codex_protocol::openai_models::ModelInfo;
use http::HeaderMap;
use http::HeaderName;
use http::Method;
use http::StatusCode;
use http::header::ETAG;
use http::header::IF_NONE_MATCH;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
struct CodexModelsResponse {
    models: Vec<CodexModel>,
}

// This is the service's current capability field, consumed at discovery only.
// Internal catalogs contain verified models, not a generation dialect setting.
#[derive(Deserialize)]
struct CodexModel {
    #[serde(default)]
    use_responses_lite: Option<bool>,
    #[serde(flatten)]
    info: ModelInfo,
}

#[derive(Debug)]
pub enum ModelsListResult {
    Modified {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
    NotModified,
}

pub struct ModelsClient<T: HttpTransport> {
    session: EndpointSession<T>,
}

impl<T: HttpTransport> ModelsClient<T> {
    pub fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            session: EndpointSession::new(transport, provider, auth),
        }
    }

    pub fn with_telemetry(self, request: Option<Arc<dyn RequestTelemetry>>) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
        }
    }

    fn path() -> &'static str {
        "models"
    }

    fn append_client_version_query(req: &mut codex_http_client::Request, client_version: &str) {
        if let Ok(mut url) = url::Url::parse(&req.url) {
            url.query_pairs_mut()
                .append_pair("client_version", client_version);
            req.url = url.into();
            return;
        }
        // Preserve invalid configurations for the fallible transport boundary.
        let separator = if req.url.contains('?') { '&' } else { '?' };
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_version", client_version)
            .finish();
        req.url = format!("{}{separator}{query}", req.url);
    }

    pub fn request_url(provider: &Provider, client_version: &str) -> String {
        let mut request = provider.build_request(Method::GET, Self::path());
        Self::append_client_version_query(&mut request, client_version);
        request.url
    }

    /// Share the caller's overall timeout with retry pacing and response collection.
    pub async fn list_models_conditional_until(
        &self,
        request_url: String,
        extra_headers: HeaderMap,
        deadline: tokio::time::Instant,
    ) -> Result<ModelsListResult, ApiError> {
        let mut request_etag = None;
        let resp = self
            .session
            .execute_with(
                Method::GET,
                Self::path(),
                extra_headers,
                /*body*/ None,
                Some(deadline),
                |req| {
                    req.url = request_url;
                    req.max_response_bytes = Some(32 * 1024 * 1024);
                    // Observe the merged headers, including provider defaults.
                    // A wildcard or list does not identify a single cached catalog.
                    request_etag = concrete_etag(&req.headers, IF_NONE_MATCH).map(str::to_owned);
                    if request_etag.is_none() {
                        req.headers.remove(IF_NONE_MATCH);
                    }
                },
            )
            .await?;

        let header_etag = concrete_etag(&resp.headers, ETAG);

        if resp.status == StatusCode::NOT_MODIFIED {
            let request_etag = request_etag
                .as_deref()
                .ok_or_else(|| {
                    ApiError::invalid_response(
                        "models endpoint returned 304 without a concrete request ETag",
                    )
                })?;
            // A missing echo is compatible. A supplied validator must agree
            // with the cache entry being renewed. If-None-Match compares weakly.
            if resp.headers.contains_key(ETAG)
                && header_etag.is_none_or(|etag| weak_etag(etag) != weak_etag(request_etag))
            {
                return Err(ApiError::invalid_response(
                    "models endpoint returned 304 with a conflicting or invalid ETag",
                ));
            }
            return Ok(ModelsListResult::NotModified);
        }

        let header_etag = header_etag.map(str::to_owned);

        let status = resp.status;
        let models = process_json_response(resp.body, move |body| {
            let envelope = serde_json::from_slice::<CodexModelsResponse>(&body).map_err(|e| {
                ApiError::Stream(format!(
                    "failed to decode models response: {:?} at line {} column {}; status: {status}; body length: {}",
                    e.classify(),
                    e.line(),
                    e.column(),
                    body.len()
                ))
            })?;
            let mut rejected = std::collections::BTreeSet::new();
            for model in &envelope.models {
                if model.use_responses_lite != Some(true) {
                    tracing::warn!(model = %model.info.slug, "model does not declare the required Responses Lite capability");
                    rejected.insert(model.info.slug.clone());
                }
            }
            let nonempty = !envelope.models.is_empty();
            let models: Vec<_> = envelope.models.into_iter()
                .map(|model| model.info)
                .filter(|model| !rejected.contains(&model.slug))
                .collect();
            if nonempty && models.is_empty() {
                return Err(ApiError::Stream(
                    "model catalog contained no models with the required Responses Lite capability".to_string(),
                ));
            }
            Ok(models)
        })
        .await?;

        Ok(ModelsListResult::Modified {
            models,
            etag: header_etag,
        })
    }
}

fn concrete_etag(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let opaque = weak_etag(value);
    let valid = if let Some(quoted) = opaque.strip_prefix('"') {
        quoted.strip_suffix('"').is_some_and(|tag| {
            !tag.contains('"') && !tag.bytes().any(|byte| byte.is_ascii_whitespace())
        })
    } else {
        // Continue accepting legacy opaque tags, but not the wildcard, a
        // list of validators, or a fragment of a quoted tag.
        !opaque.is_empty() && opaque != "*"
            && !opaque.contains([',', '"'])
            && !opaque.bytes().any(|byte| byte.is_ascii_whitespace())
    };
    valid.then_some(value)
}

fn weak_etag(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix("W/").unwrap_or(value)
}

