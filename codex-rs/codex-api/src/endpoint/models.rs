use crate::auth::SharedAuthProvider;
use crate::endpoint::session::EndpointSession;
use crate::endpoint::session::process_json_response;
use crate::error::ApiError;
use crate::provider::Provider;
use codex_client::HttpTransport;
use codex_client::RequestTelemetry;
use codex_protocol::openai_models::ModelInfo;
use http::HeaderMap;
use http::Method;
use http::StatusCode;
use http::header::ETAG;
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

    fn append_client_version_query(req: &mut codex_client::Request, client_version: &str) {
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

    pub async fn list_models_conditional(
        &self,
        request_url: String,
        extra_headers: HeaderMap,
    ) -> Result<ModelsListResult, ApiError> {
        self.list_models_conditional_until(request_url, extra_headers, None).await
    }

    /// Share the caller's overall timeout with retry pacing and response collection.
    pub async fn list_models_conditional_until(
        &self,
        request_url: String,
        extra_headers: HeaderMap,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ModelsListResult, ApiError> {
        let resp = self
            .session
            .execute_with(
                Method::GET,
                Self::path(),
                extra_headers,
                /*body*/ None,
                deadline,
                move |req| {
                    req.url.clone_from(&request_url);
                    req.max_response_bytes = Some(32 * 1024 * 1024);
                },
            )
            .await?;

        if resp.status == StatusCode::NOT_MODIFIED {
            return Ok(ModelsListResult::NotModified);
        }

        let header_etag = resp
            .headers
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);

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

