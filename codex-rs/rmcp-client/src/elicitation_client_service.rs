use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::approvals::validate_mcp_elicitation_form_schema;
use codex_protocol::schema_validation::check_input_schema;
use rmcp::RoleClient;
use rmcp::model::ClientConfig;
use rmcp::model::ClientResult;
use rmcp::model::CustomRequest;
use rmcp::model::CustomResult;
use rmcp::model::ElicitationAction;
use rmcp::model::RequestMetaObject;
use rmcp::model::RequestParamsMeta;
use rmcp::model::ServerNotification;
use rmcp::model::ServerRequest;
use rmcp::service::NotificationContext;
use rmcp::service::RequestContext;
use rmcp::service::Service;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::logging_client_handler::LoggingClientHandler;
use crate::logging_client_handler::ProgressRoutes;
use crate::rmcp_client::Elicitation;
use crate::rmcp_client::ElicitationPauseRegistry;
use crate::rmcp_client::ElicitationResponse;
use crate::rmcp_client::SendElicitation;
use crate::rmcp_client::SendProgress;
use crate::rmcp_client::SendResourceChanged;
use crate::rmcp_client::SendToolListChanged;
use crate::rmcp_client::SessionLiveness;

const MCP_PROGRESS_TOKEN_META_KEY: &str = "progressToken";
const MCP_ELICITATION_CREATE_METHOD: &str = "elicitation/create";
const OPENAI_FORM_METHOD: &str = "openai/form";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenAiFormRequestParams {
    #[serde(rename = "_meta")]
    meta: Option<Value>,
    message: String,
    requested_schema: Value,
}

#[derive(Clone)]
pub(crate) struct ElicitationClientService {
    handler: LoggingClientHandler,
    supports_openai_form: bool,
    send_elicitation: Arc<SendElicitation>,
    send_tool_list_changed: Arc<SendToolListChanged>,
    pause_state: ElicitationPauseRegistry,
    liveness: Arc<Mutex<SessionLiveness>>,
}

impl ElicitationClientService {
    pub(crate) fn new(
        client_info: ClientConfig,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
        send_tool_list_changed: SendToolListChanged,
        send_resource_changed: SendResourceChanged,
        pause_state: ElicitationPauseRegistry,
    ) -> Self {
        let supports_openai_form = client_info
            .capabilities
            .extensions
            .as_ref()
            .is_some_and(|extensions| extensions.contains_key(OPENAI_FORM_METHOD));
        let send_elicitation = Arc::new(send_elicitation);
        let send_tool_list_changed = Arc::new(send_tool_list_changed);
        let changed = Arc::clone(&send_tool_list_changed);
        Self {
            handler: LoggingClientHandler::new(
                client_info,
                clone_send_elicitation(Arc::clone(&send_elicitation)),
                send_progress,
                Box::new(move || changed()),
                send_resource_changed,
            ),
            supports_openai_form,
            send_elicitation,
            send_tool_list_changed,
            pause_state,
            liveness: Arc::default(),
        }
    }

    pub(crate) fn with_fresh_progress_routes(mut self) -> Self {
        self.handler.progress_routes = Arc::default();
        self.liveness = Arc::default();
        self
    }

    pub(crate) fn liveness(&self) -> &Arc<Mutex<SessionLiveness>> {
        &self.liveness
    }

    pub(crate) fn progress_routes(&self) -> &Arc<ProgressRoutes> {
        &self.handler.progress_routes
    }

    pub(crate) async fn notify_session_changed(&self) {
        (self.send_tool_list_changed)().await;
    }

    async fn create_elicitation(
        &self,
        request: Elicitation,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitationResponse, rmcp::ErrorData> {
        if let Elicitation::Mcp(rmcp::model::ElicitRequestParams::FormElicitationParams {
            requested_schema,
            ..
        }) = &request
        {
            // RMCP has already normalized absent optional schema keywords.
            // Reject invalid forms before invoking the callback (including its
            // policy-based auto-approval and pending user interaction paths).
            let schema = serde_json::to_value(requested_schema)
                .map_err(|err| rmcp::ErrorData::invalid_params(err.to_string(), None))?;
            validate_mcp_elicitation_form_schema(&schema)
                .map_err(|err| rmcp::ErrorData::invalid_params(err, None))?;
        }
        let RequestContext { ct, id, meta, .. } = context;
        // Operation timing is distinct from the global UI pause owned by the
        // caller. Concurrent uncorrelated dialogs use the registry's bounded
        // policy rather than silently spending the eliciting operation's budget.
        let _pause = self.pause_state.enter();
        let is_mcp = matches!(&request, Elicitation::Mcp(_));
        let is_url = matches!(
            &request,
            Elicitation::Mcp(rmcp::model::ElicitRequestParams::UrlElicitationParams { .. })
        );
        let request = restore_context_meta(request, meta);
        let mut response = tokio::select! {
            biased;
            () = ct.cancelled() => {
                return Err(rmcp::ErrorData::internal_error("MCP elicitation was cancelled", None));
            }
            result = (self.send_elicitation)(id, request) => result,
        }.map_err(|err| rmcp::ErrorData::internal_error(err.to_string(), None))?;
        if is_mcp && let Err(reason) = normalize_mcp_response(&mut response, is_url) {
            tracing::warn!(reason, "invalid MCP elicitation response");
            return Ok(ElicitationResponse {
                action: ElicitationAction::Decline,
                content: None,
                meta: None,
            });
        }
        Ok(response)
    }
}

fn clone_send_elicitation(send_elicitation: Arc<SendElicitation>) -> SendElicitation {
    Box::new(move |request_id, request| send_elicitation(request_id, request))
}

impl Service<RoleClient> for ElicitationClientService {
    async fn handle_request(
        &self,
        request: ServerRequest,
        context: RequestContext<RoleClient>,
    ) -> Result<ClientResult, rmcp::ErrorData> {
        match request {
            ServerRequest::ElicitRequest(request) => {
                let response = self
                    .create_elicitation(Elicitation::Mcp(request.params), context)
                    .await?;
                let result = elicitation_response_result(response)?;
                Ok(ClientResult::CustomResult(result))
            }
            // RMCP decodes an `elicitation/create` it cannot type as a custom request.
            ServerRequest::CustomRequest(request)
                if request.method == MCP_ELICITATION_CREATE_METHOD =>
            {
                let response = self
                    .create_elicitation(custom_mcp_elicitation(request)?, context)
                    .await?;
                Ok(ClientResult::CustomResult(elicitation_response_result(
                    response,
                )?))
            }
            ServerRequest::CustomRequest(request)
                if request.method == OPENAI_FORM_METHOD && self.supports_openai_form =>
            {
                let response = self
                    .create_elicitation(openai_form_elicitation(request)?, context)
                    .await?;
                Ok(ClientResult::CustomResult(elicitation_response_result(
                    response,
                )?))
            }
            request => {
                <LoggingClientHandler as Service<RoleClient>>::handle_request(
                    &self.handler,
                    request,
                    context,
                )
                .await
            }
        }
    }

    async fn handle_notification(
        &self,
        notification: ServerNotification,
        context: NotificationContext<RoleClient>,
    ) -> Result<(), rmcp::ErrorData> {
        <LoggingClientHandler as Service<RoleClient>>::handle_notification(
            &self.handler,
            notification,
            context,
        )
        .await
    }

    fn get_info(&self) -> ClientConfig {
        <LoggingClientHandler as Service<RoleClient>>::get_info(&self.handler)
    }
}

fn custom_mcp_elicitation(request: CustomRequest) -> Result<Elicitation, rmcp::ErrorData> {
    let raw_params = request
        .params
        .ok_or_else(|| rmcp::ErrorData::invalid_params("missing params", None))?;
    if raw_params.get("mode").and_then(serde_json::Value::as_str) != Some("url")
        && let Some(schema) = raw_params.get("requestedSchema")
    {
        // This fallback still has the exact JSON numbers. Validate before
        // RMCP materializes floating-point fields or refuses an integer shape.
        validate_mcp_elicitation_form_schema(schema)
            .map_err(|err| rmcp::ErrorData::invalid_params(err, None))?;
    }
    let params: rmcp::model::ElicitRequestParams = serde_json::from_value(raw_params)
        .map_err(|err| rmcp::ErrorData::invalid_params(err.to_string(), None))?;
    Ok(Elicitation::Mcp(params))
}

fn openai_form_elicitation(request: CustomRequest) -> Result<Elicitation, rmcp::ErrorData> {
    let params = request
        .params_as::<OpenAiFormRequestParams>()
        .map_err(|err| rmcp::ErrorData::invalid_params(err.to_string(), None))?
        .ok_or_else(|| rmcp::ErrorData::invalid_params("missing params", None))?;
    check_input_schema(&params.requested_schema)
        .map_err(|error| rmcp::ErrorData::invalid_params(error.to_string(), None))?;
    Ok(Elicitation::OpenAiForm {
        meta: params.meta,
        message: params.message,
        requested_schema: params.requested_schema,
    })
}

fn restore_context_meta(
    mut request: Elicitation,
    mut context_meta: RequestMetaObject,
) -> Elicitation {
    // RMCP lifts JSON-RPC `_meta` into RequestContext before invoking services.
    context_meta.remove(MCP_PROGRESS_TOKEN_META_KEY);
    if context_meta.is_empty() {
        return request;
    }

    match &mut request {
        Elicitation::Mcp(request) => request
            .meta_mut()
            .get_or_insert_with(RequestMetaObject::new)
            .extend(context_meta),
        Elicitation::OpenAiForm { meta, .. } => {
            let meta = meta
                .get_or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut();
            if let Some(meta) = meta {
                meta.extend(context_meta.0.0);
            }
        }
    }
    request
}

fn normalize_mcp_response(
    response: &mut ElicitationResponse,
    is_url: bool,
) -> Result<(), &'static str> {
    if response.meta.as_ref().is_some_and(Value::is_null) {
        response.meta = None;
    }
    if response.meta.as_ref().is_some_and(|meta| !meta.is_object()) {
        return Err("_meta must be an object");
    }
    if response.content.as_ref().is_some_and(Value::is_null) {
        response.content = None;
    }
    match response.action {
        ElicitationAction::Accept if is_url => {
            // The regular core route historically expands omitted accept content
            // into an empty object. URL acceptance must not carry form content.
            if response
                .content
                .as_ref()
                .is_some_and(|content| !content.as_object().is_some_and(Map::is_empty))
            {
                return Err("URL acceptance must not contain form content");
            }
            response.content = None;
        }
        ElicitationAction::Accept => {
            if !response.content.as_ref().is_some_and(Value::is_object) {
                return Err("form acceptance must contain an object");
            }
        }
        ElicitationAction::Decline | ElicitationAction::Cancel => {
            if response.content.is_some() {
                return Err("decline or cancel must not contain form content");
            }
        }
        _ => return Err("unsupported action"),
    }
    Ok(())
}

// The opt-in `openai/form` extension still uses its own opaque metadata.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateElicitationResultWithMeta {
    action: ElicitationAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<Value>,
}

fn elicitation_response_result(
    response: ElicitationResponse,
) -> Result<CustomResult, rmcp::ErrorData> {
    let ElicitationResponse {
        action,
        content,
        meta,
    } = response;
    let result = CreateElicitationResultWithMeta {
        action,
        content,
        meta,
    };

    serde_json::to_value(result)
        .map(CustomResult)
        .map_err(|err| rmcp::ErrorData::internal_error(err.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schema_admission_happens_before_openai_and_mcp_form_dispatch() {
        for (method, parse) in [
            (OPENAI_FORM_METHOD, openai_form_elicitation as fn(_) -> _),
            (MCP_ELICITATION_CREATE_METHOD, custom_mcp_elicitation),
        ] {
            let ordinary = json!({
                "message": "Name?",
                "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
            });
            assert!(parse(CustomRequest::new(method, Some(ordinary.clone()))).is_ok());

            let mut oversized = ordinary;
            oversized["requestedSchema"]["description"] = json!("a".repeat(4 * 1024 * 1024));
            let error = parse(CustomRequest::new(method, Some(oversized)))
                .err()
                .expect("an oversized form must be rejected before dispatch");
            assert!(error.message.contains("byte limit"));
        }
    }
}

