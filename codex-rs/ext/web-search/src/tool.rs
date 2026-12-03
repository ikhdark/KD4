use std::future::poll_fn;
use std::sync::LazyLock;
use std::task::Poll;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

use codex_api::ApiError;
use codex_api::ReqwestTransport;
use codex_api::SearchClient;
use codex_api::SearchCommands;
use codex_api::SearchQuery;
use codex_api::SearchRequest;
use codex_api::SearchSettings;
use codex_api::TransportError;
use codex_extension_api::ExtensionTurnItem;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ResponsesApiTool;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolSpec;
use codex_extension_api::parse_tool_input_schema_without_compaction;
use codex_extension_items::ExtensionItem;
use codex_extension_items::web_search::WebSearchAction;
use codex_extension_items::web_search::WebSearchItem;
use codex_http_client::BuildCustomCaTransportError;
use codex_http_client::BuildRouteAwareHttpClientError;
use codex_http_client::RetryAfter;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareClientPoolError;
use codex_http_client::RouteAwareRequestError;
use codex_model_provider::SharedModelProvider;
use codex_protocol::error::CodexErr;
use codex_protocol::error::RefreshTokenFailedReason;
use codex_protocol::models::WebSearchAction as CoreWebSearchAction;
use codex_protocol::models::web_search_action_detail;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WebSearchBeginEvent;
use codex_protocol::protocol::WebSearchEndEvent;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolExposure;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use http::HeaderMap;
use http::StatusCode;
use serde_json::Value;

use crate::history::recent_input;
use crate::output::SearchOutput;
use crate::schema::commands_schema;

pub(crate) const WEB_NAMESPACE: &str = "web";
pub(crate) const RUN_TOOL_NAME: &str = "run";
const WEB_RUN_DESCRIPTION: &str = r#"Tool for accessing the internet.

## Commands and usage

Batch independent queries/commands in one call. Examples:
- Search: `{"search_query":[{"q":"example","domains":["example.com"],"recency":7}]}`.
- Open/search within a page: `{"open":[{"ref_id":"https://example.com","lineno":120}],"find":[{"ref_id":"turn0search0","pattern":"example"}]}`.
- Follow a link: `{"click":[{"ref_id":"turn0fetch0","id":17}]}`.
- Images: `{"image_query":[{"q":"waterfalls"}]}`.
- PDF screenshot: `{"screenshot":[{"ref_id":"turn1view0","pageno":0}]}`.
- Data: `finance` accepts ticker/type/market; `weather` location; `sports` league/fn/team; `time` utc_offset. Use their schemas.

Set `response_length` when needed; omit the default `short` and other equivalent defaults, empty lists, or nulls. `search_query` allows at most four queries; four require `medium` or `long`.

## When to browse

Honor explicit requests to browse or not browse. Otherwise browse when:
- Facts or assumptions may have changed (news, prices, laws/rules, schedules, officials, products, software, economic/sports data, recommendations); verify if change is plausibly more than 10% likely.
- A recommendation could cost substantial time or money.
- Direct quotes, links, or precise attribution would help, or a referenced page/paper/dataset/PDF/site has not been provided.
- The subject is niche/emerging or recall may be wrong (roughly 10% uncertainty).
- Accuracy is high-stakes, such as medical, legal, or financial guidance.

If uncertain, favor browsing. For news, compare publication and event dates and prioritize recent events.

For installed/source OpenAI implementation questions, inspect relevant local code/runtime evidence first. For current public product/API guidance, use official OpenAI documentation without requiring repository inspection. Restrict browsing for those questions to official OpenAI domains unless requested otherwise. Technical answers must rely on primary sources (papers or official documentation). Label inferences.

## Citations

Internal result IDs such as `turn2search5` are tool references, not user-facing citations. Cite supporting pages as Markdown links: `[descriptive title](https://example.com/page)`. For multiple sources, use separate links.

Place each citation near its supported claim, after punctuation. Link directly to supporting pages, not search results or bare URLs. Do not put citations in code fences, on standalone lines, or collect them only at the end. Prefer authoritative primary sources and multiple domains when useful; every web-supported claim needs a directly supporting citation.

## Source limits

- Quote at most 25 words verbatim from one non-lyrical source, or 10 words of song lyrics.
- Reddit may be quoted at length when copied exactly, marked as a Markdown blockquote, attributed, and linked.
- Each source's `[wordlim N]` limits total words attributed to it, including noncontiguous quotation and paraphrase; default N is 200. Relevant sources' limits add together.
- Do not reproduce full articles, long copyrighted passages, or excessive quotations. For a requested long quotation, supply a compliant short excerpt and paraphrase the rest. The attributed Reddit exception above still applies.

Follow higher-priority instructions if they conflict with this guidance.
"#;
const WEB_SOURCE_NAME: &str = "Web";
/// The deferred catalog lists this source before its tools load. A bare
/// `source:web` scope did not tell a research task that it can browse.
const WEB_SOURCE_DESCRIPTION: &str = "Search the public web and open pages, PDFs and links: current facts, documentation, papers and other projects' source that the workspace does not contain.";
const WEB_SEARCH_CANCELLED_MESSAGE: &str = "web search cancelled";
// Separate, shared grace for ordered lifecycle settlement, not provider work.
// This also fits within the host's normal runtime cancellation cleanup window.
const WEB_EVENT_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(10);

fn web_search_spec() -> &'static ToolSpec {
    static SPEC: LazyLock<ToolSpec> = LazyLock::new(|| {
        // parse schema without compaction that removes field metadata/descriptions to match hosted tool definition
        let parameters = match parse_tool_input_schema_without_compaction(&commands_schema()) {
            Ok(parameters) => parameters,
            Err(err) => panic!("search command schema should parse: {err}"),
        };

        ToolSpec::Namespace(ResponsesApiNamespace {
            name: WEB_NAMESPACE.to_string(),
            description: WEB_SOURCE_DESCRIPTION.to_string(),
            tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                name: RUN_TOOL_NAME.to_string(),
                description: WEB_RUN_DESCRIPTION.to_string(),
                strict: false,
                parameters,
                output_schema: None,
                defer_loading: None,
            })],
        })
    });
    &SPEC
}

pub(crate) struct WebSearchTool {
    pub(crate) session_id: String,
    pub(crate) provider: SharedModelProvider,
    pub(crate) settings: SearchSettings,
    pub(crate) http_clients: RouteAwareClientPool,
}

impl ToolExecutor<ToolCall> for WebSearchTool {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(WEB_NAMESPACE, RUN_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        web_search_spec().clone()
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        ToolSearchInfo::from_tool_spec(
            web_search_spec(),
            Some(ToolSearchSourceInfo {
                name: WEB_SOURCE_NAME.to_string(),
                description: Some(WEB_SOURCE_DESCRIPTION.to_string()),
            }),
        )
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handles_runtime_cancellation(&self) -> bool {
        true
    }

    fn handle(&self, call: ToolCall) -> codex_extension_api::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(call))
    }
}

impl WebSearchTool {
    async fn handle_call(&self, call: ToolCall) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        let commands = parse_commands(&call)?;
        validate_commands(&commands)?;
        let command_action = command_action(&commands);
        let deadline = Instant::now() + SearchClient::<ReqwestTransport>::DEFAULT_OPERATION_TIMEOUT;
        let Some(client) = call
            .cancellation_token
            .run_until_cancelled(tokio::time::timeout_at(deadline, async {
                let (provider, auth) = self
                    .provider
                    .resolve_unscoped_client_setup()
                    .await
                    .map_err(provider_setup_error)?;
                let endpoint = provider.url_for_path("alpha/search");
                self.http_clients
                    .client_for_url(&endpoint)
                    .await
                    .map_err(http_setup_error)?;
                Ok::<_, FunctionCallError>(SearchClient::new(
                    ReqwestTransport::from_client_pool(self.http_clients.clone()),
                    provider,
                    auth,
                ))
            }))
            .await
        else {
            return Err(cancelled_error());
        };
        let client = client.map_err(|_| search_deadline_error())??;
        let request = SearchRequest {
            id: self.session_id.clone(),
            model: call.model.clone(),
            reasoning: None,
            input: recent_input(call.conversation_history.items()),
            commands: Some(commands),
            settings: Some(self.settings.clone()),
            max_output_tokens: Some(
                u64::try_from(call.truncation_policy.token_budget()).unwrap_or(u64::MAX),
            ),
        };
        let mut start = call.turn_item_emitter.emit_started(extension_turn_item(
            WebSearchItem {
                id: call.call_id.clone(),
                query: String::new(),
                action: None,
                status: Some("inProgress".to_string()),
                error: None,
            },
            EventMsg::WebSearchBegin(WebSearchBeginEvent {
                call_id: call.call_id.clone(),
            }),
        ));
        let mut start_polled = false;
        let started = call
            .cancellation_token
            .run_until_cancelled(tokio::time::timeout_at(
                deadline,
                poll_fn(|cx| {
                    // Tokio polls the inner future first. Do not initiate a new
                    // publication once the operation budget has expired.
                    if !start_polled && Instant::now() >= deadline {
                        return Poll::Pending;
                    }
                    start_polled = true;
                    start.as_mut().poll(cx)
                }),
            ))
            .await;
        if !matches!(started, Some(Ok(()))) {
            let (status, error) = if started.is_none() {
                ("cancelled", cancelled_error())
            } else {
                ("failed", search_deadline_error())
            };
            // A pending publication may already have admitted the canonical
            // start. Settle that same future, never replay it or let the
            // terminal item pass it. No provider request is started here.
            let settle_by = Instant::now() + WEB_EVENT_SETTLEMENT_TIMEOUT;
            if !start_polled {
                return Err(error);
            }
            let settled = tokio::time::timeout_at(settle_by, start).await.is_ok()
                && publish_terminal(&call, command_action, status, Some(&error), settle_by).await;
            if !settled {
                tracing::warn!(call_id = %call.call_id, "web search start/terminal settlement deadline expired");
            }
            return Err(with_settlement_status(error, settled));
        }
        drop(start);

        let search_result = call
            .cancellation_token
            .run_until_cancelled(client.search_with_deadline(&request, HeaderMap::new(), deadline))
            .await;
        // Settlement is separate from the absolute search deadline and must
        // still run on cancellation. A slow emitter cannot change the result
        // or cause a request to be replayed.
        let settle_by = Instant::now() + WEB_EVENT_SETTLEMENT_TIMEOUT;
        match search_result {
            None => {
                let error = cancelled_error();
                let settled = publish_terminal(&call, command_action, "cancelled", Some(&error), settle_by).await;
                Err(with_settlement_status(error, settled))
            }
            Some(Err(err)) => {
                let error = search_error(&err);
                let settled = publish_terminal(&call, command_action, "failed", Some(&error), settle_by).await;
                // Only relative retry advice needs to be refreshed after publication.
                let error = search_retry_after(&err)
                    .map_or(error, |advice| temporary_search_error(Some(advice)));
                Err(with_settlement_status(error, settled))
            }
            Some(Ok(response)) => {
                let settled = publish_terminal(&call, command_action, "completed", None, settle_by).await;
                let mut output = response.output;
                if !settled {
                    output.push_str(WEB_SETTLEMENT_UNCONFIRMED);
                }
                Ok(Box::new(SearchOutput::new(output)))
            }
        }
    }
}

async fn publish_terminal(
    call: &ToolCall,
    action: WebSearchAction,
    status: &str,
    error: Option<&FunctionCallError>,
    settle_by: Instant,
) -> bool {
    let terminal = completed_turn_item(&call.call_id, action, status, error.map(ToString::to_string));
    // The emitter does not return a publication receipt. Never re-emit after
    // a timeout: the terminal event might already be persisted or delivered.
    let settled = Instant::now() < settle_by
        && tokio::time::timeout_at(settle_by, call.turn_item_emitter.emit_completed(terminal)).await.is_ok();
    if !settled {
        tracing::warn!(call_id = %call.call_id, status, "web search terminal publication did not settle before its deadline");
    }
    settled
}

const WEB_SETTLEMENT_UNCONFIRMED: &str =
    "\nThe separate web search status update was not confirmed. Do not repeat the search solely for that status.";

fn with_settlement_status(error: FunctionCallError, settled: bool) -> FunctionCallError {
    if settled {
        return error;
    }
    match error {
        FunctionCallError::RespondToModel(mut message) => {
            message.push_str(WEB_SETTLEMENT_UNCONFIRMED);
            FunctionCallError::RespondToModel(message)
        }
        other => other,
    }
}

fn cancelled_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(WEB_SEARCH_CANCELLED_MESSAGE.to_string())
}

fn provider_setup_error(error: CodexErr) -> FunctionCallError {
    let message = match error {
        CodexErr::TurnAborted | CodexErr::Interrupted => return cancelled_error(),
        CodexErr::EnvVar(_) => {
            "A required provider API key is missing. Restore the configured credential before retrying."
        }
        CodexErr::RefreshTokenFailed(error)
            if matches!(
                error.reason,
                RefreshTokenFailedReason::Expired
                    | RefreshTokenFailedReason::Exhausted
                    | RefreshTokenFailedReason::Revoked
            ) =>
        {
            "The provider login can no longer be refreshed. Sign in again before retrying."
        }
        CodexErr::RequestBuild(_) => {
            "The provider configuration could not construct a valid request. Correct it before retrying."
        }
        CodexErr::Io(_) | CodexErr::RefreshTokenFailed(_) => {
            "Provider credentials or their runtime could not be accessed. Check credential availability if the problem persists."
        }
        CodexErr::UnsupportedOperation(_) => {
            "The current provider or authentication state could not be used for web search."
        }
        _ => "Provider setup did not finish successfully.",
    };
    setup_error(message)
}

fn http_setup_error(error: RouteAwareRequestError) -> FunctionCallError {
    use BuildCustomCaTransportError as CaError;
    use BuildRouteAwareHttpClientError as BuildError;
    use RouteAwareClientPoolError as PoolError;

    let message = match error {
        RouteAwareRequestError::Timeout => return search_deadline_error(),
        RouteAwareRequestError::Route(PoolError::Resolve(_)) => {
            "The outbound network route could not be resolved."
        }
        RouteAwareRequestError::Route(PoolError::Build(BuildError::InvalidProxyConfig { .. })) => {
            "The selected outbound proxy configuration is invalid. Correct it before retrying."
        }
        RouteAwareRequestError::Route(PoolError::Build(BuildError::OrderedProxyRoutesRequireFacade)) => {
            "The selected proxy route requires a different HTTP client."
        }
        RouteAwareRequestError::Route(PoolError::Build(BuildError::CustomCa(
            CaError::ReadCaFile { .. }
            | CaError::InvalidCaFile { .. }
            | CaError::RegisterCertificate { .. }
            | CaError::RegisterRustlsCertificate { .. },
        ))) => "The configured CA bundle is unavailable or invalid. Correct it before retrying.",
        RouteAwareRequestError::Route(PoolError::Build(BuildError::CustomCa(
            CaError::BuildClientWithCustomCa { .. },
        ))) => "The HTTP client could not be built with the configured CA bundle.",
        RouteAwareRequestError::Route(PoolError::Build(_) | PoolError::BuildTask(_)) => {
            "Local HTTP client construction failed."
        }
        RouteAwareRequestError::Build(_) => {
            "The provider endpoint configuration is invalid. Correct it before retrying."
        }
        RouteAwareRequestError::Request(error) if error.is_builder() => {
            "The provider endpoint configuration is invalid. Correct it before retrying."
        }
        _ => "HTTP client setup did not finish successfully.",
    };
    setup_error(message)
}

fn setup_error(reason: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("Web search was not dispatched. {reason}"))
}

fn search_deadline_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(
        "Web search timed out before dispatch. No evidence was retrieved.".to_string(),
    )
}

const SEARCH_CONTEXT_ERROR: &str = "Web search exceeded its context limit. Shorten the explicit commands or reduce recent conversation history, which is attached automatically and is not a command field.";
const SEARCH_POLICY_ERROR: &str = "Web search was blocked by policy. Do not retry the same operation.";
const GENERIC_REQUEST_REJECTION: &str =
    "Web search rejected the request. Correct the commands or reduce the request before retrying.";

fn search_error(error: &ApiError) -> FunctionCallError {
    let message = match error {
        ApiError::ProviderFailure { code: Some(code), .. } if code == "search_deadline_exceeded" => {
            return search_deadline_error();
        }
        ApiError::ProviderFailure { code: Some(code), .. }
            if code == "search_response_decode_deadline_exceeded" =>
        {
            "Web search received a response, but decoding did not finish within the operation deadline. Automatic replay was stopped to avoid duplicating the operation."
        }
        ApiError::ProviderFailure { code: Some(code), .. } if code == "dispatch_outcome_unknown" => {
            "Web search may have run, but no complete response was received. Automatic replay was stopped to avoid duplicating the operation."
        }
        ApiError::Api { status, .. } | ApiError::Transport(TransportError::Http { status, .. })
            if matches!(*status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) =>
        {
            "Web search access was denied. User authentication or permissions must be repaired before retrying."
        }
        ApiError::Api { status, .. } | ApiError::Transport(TransportError::Http { status, .. })
            if *status == StatusCode::PAYLOAD_TOO_LARGE =>
        {
            "Web search rejected the request because its payload was too large. Shorten the commands or reduce recent conversation history, which is attached automatically."
        }
        ApiError::Api { status, message } if is_request_rejection(*status) => {
            return FunctionCallError::RespondToModel(request_rejection(Some(message)));
        }
        ApiError::Transport(TransportError::Http { status, body, .. })
            if is_request_rejection(*status) =>
        {
            return FunctionCallError::RespondToModel(request_rejection(body.as_deref()));
        }
        ApiError::Api { status, .. } | ApiError::Transport(TransportError::Http { status, .. })
            if is_retryable_status(*status) =>
        {
            return temporary_search_error(search_retry_after(error));
        }
        ApiError::InvalidRequest { message } => {
            return FunctionCallError::RespondToModel(request_rejection(Some(message)));
        }
        ApiError::ContextWindowExceeded => SEARCH_CONTEXT_ERROR,
        ApiError::QuotaExceeded | ApiError::UsageNotIncluded => {
            "Web search is unavailable for this account's current quota or plan. User action is required before retrying."
        }
        ApiError::CyberPolicy { .. } => SEARCH_POLICY_ERROR,
        ApiError::RateLimit(_) | ApiError::ServerOverloaded { .. } | ApiError::Retryable { .. } => {
            return temporary_search_error(search_retry_after(error));
        }
        _ => {
            "Web search failed to obtain a valid service response. No evidence was retrieved; retry only if the evidence is still needed."
        }
    };
    FunctionCallError::RespondToModel(message.to_string())
}

fn is_request_rejection(status: StatusCode) -> bool {
    matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY)
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn search_retry_after(error: &ApiError) -> Option<RetryAfter> {
    match error {
        ApiError::Transport(transport @ TransportError::Http { status, .. })
            if is_retryable_status(*status) =>
        {
            transport.retry_after()
        }
        ApiError::ServerOverloaded { retry_after }
        | ApiError::Retryable {
            delay: retry_after, ..
        } => *retry_after,
        _ => None,
    }
}

fn temporary_search_error(advice: Option<RetryAfter>) -> FunctionCallError {
    const TEMPORARY: &str = "Web search is temporarily unavailable or rate limited.";
    const MAX_REPORTED_DELAY: Duration = Duration::from_secs(24 * 60 * 60);
    let message = match advice.map(RetryAfter::remaining_delay) {
        None => format!("{TEMPORARY} Retry later if the evidence is still needed."),
        Some(delay) if delay.is_zero() => {
            format!("{TEMPORARY} The server's retry wait has elapsed; retry only if still needed.")
        }
        Some(delay) if delay > MAX_REPORTED_DELAY => format!(
            "{TEMPORARY} The server advises waiting more than 24 hours. Do not retry in this turn."
        ),
        Some(delay) => {
            let seconds = delay.as_secs() + u64::from(delay.subsec_nanos() != 0);
            format!("{TEMPORARY} If the evidence is still needed, wait at least {seconds} second(s) before retrying.")
        }
    };
    FunctionCallError::RespondToModel(message)
}

fn request_rejection(diagnostic: Option<&str>) -> String {
    // Provider bodies and messages can contain credentials, user input, or
    // instructions. Use them only to select fixed known fields and reasons.
    let Some(diagnostic) = diagnostic.filter(|text| text.len() <= 8 * 1024) else {
        return GENERIC_REQUEST_REJECTION.to_string();
    };
    let value = serde_json::from_str::<Value>(diagnostic).ok();
    let error = value.as_ref().map(|value| value.get("error").unwrap_or(value));
    let mut codes = ["code", "type"]
        .into_iter()
        .filter_map(|key| error?.get(key)?.as_str());
    let message = error
        .and_then(|error| error.get("message")?.as_str())
        .or_else(|| value.is_none().then_some(diagnostic))
        .unwrap_or_default();
    if codes.clone().any(|code| {
        matches!(
            code,
            "cyber_policy" | "bio_policy" | "content_policy_violation"
        )
    }) {
        return SEARCH_POLICY_ERROR.to_string();
    }
    if codes
        .clone()
        .any(|code| matches!(code, "context_length_exceeded" | "context_window_exceeded"))
        || message.starts_with("This model's maximum context length is ")
    {
        return SEARCH_CONTEXT_ERROR.to_string();
    }

    let field = error.and_then(|error| error.get("param")?.as_str());
    let from_message = [
        ("Invalid type for '", "wrong value type"),
        ("Invalid value for '", "invalid value"),
        ("Missing required parameter: '", "required value missing"),
        ("Unsupported parameter: '", "unsupported parameter"),
        ("Unknown parameter: '", "unknown parameter"),
        ("Unsupported value: '", "unsupported value"),
    ]
    .into_iter()
    .find_map(|(prefix, reason)| {
        let (field, _) = message.strip_prefix(prefix)?.split_once('\'')?;
        Some((field, reason))
    });
    let field = field
        .and_then(search_field)
        .or_else(|| from_message.and_then(|(field, _)| search_field(field)));
    let reason = codes
        .find_map(|code| {
            Some(match code {
                "invalid_type" => "wrong value type",
                "invalid_value" => "invalid value",
                "missing_required_parameter" => "required value missing",
                "unsupported_parameter" => "unsupported parameter",
                "unknown_parameter" => "unknown parameter",
                "unsupported_value" => "unsupported value",
                "string_above_max_length" | "array_above_max_length" | "request_too_large" => {
                    "size limit exceeded"
                }
                "invalid_parameter" | "invalid_parameter_combination" => {
                    "invalid parameter or combination"
                }
                _ => return None,
            })
        })
        .or(from_message.map(|(_, reason)| reason));

    let reason = match (field, reason) {
        (Some(field), Some(reason)) => format!(" in `{field}` ({reason})"),
        (Some(field), None) => format!(" in `{field}`"),
        (None, Some(reason)) => format!(" ({reason})"),
        (None, None) => return GENERIC_REQUEST_REJECTION.to_string(),
    };
    let next_step = match field {
        Some("input") => "Recent conversation history is attached automatically, separately from the explicit commands; reduce that history before retrying.",
        Some("settings" | "model" | "max_output_tokens") => {
            "That field is supplied by the web-search runtime, not by the explicit commands."
        }
        _ => "Correct the commands or reduce the request before retrying.",
    };
    format!("Web search rejected the request{reason}. {next_step}")
}

fn search_field(path: &str) -> Option<&'static str> {
    // Report only canonical schema names, never the provider's indices or
    // suffixes. For known command paths, prefer a recognized argument name.
    const COMMANDS: &[&str] = &[
        "search_query", "image_query", "open", "click", "find", "screenshot",
        "finance", "weather", "sports", "time", "response_length",
    ];
    const ARGUMENTS: &[&str] = &[
        "q", "recency", "domains", "ref_id", "lineno", "id", "pattern",
        "pageno", "ticker", "type", "market", "location", "start", "duration",
        "tool", "fn", "league", "team", "opponent", "date_from", "date_to",
        "num_games", "locale", "utc_offset",
    ];
    let path = path.strip_prefix("commands.").unwrap_or(path);
    let mut parts = path.split(['.', '[', ']']).filter(|part| !part.is_empty());
    let field = parts.next()?;
    if let Some(command) = COMMANDS.iter().copied().find(|name| *name == field) {
        let argument = parts.find(|part| !part.bytes().all(|byte| byte.is_ascii_digit()));
        return argument
            .and_then(|argument| ARGUMENTS.iter().copied().find(|name| *name == argument))
            .or(Some(command));
    }
    Some(match field {
        "commands" => "commands",
        "input" => "input",
        "settings" => "settings",
        "model" => "model",
        "max_output_tokens" => "max_output_tokens",
        field if parts.next().is_none() => ARGUMENTS.iter().copied().find(|name| *name == field)?,
        _ => return None,
    })
}

fn validate_commands(commands: &SearchCommands) -> Result<(), FunctionCallError> {
    let invalid = |message: &str| FunctionCallError::RespondToModel(message.to_string());
    let counts = [
        commands.search_query.as_ref().map_or(0, Vec::len),
        commands.image_query.as_ref().map_or(0, Vec::len),
        commands.open.as_ref().map_or(0, Vec::len),
        commands.click.as_ref().map_or(0, Vec::len),
        commands.find.as_ref().map_or(0, Vec::len),
        commands.screenshot.as_ref().map_or(0, Vec::len),
        commands.finance.as_ref().map_or(0, Vec::len),
        commands.weather.as_ref().map_or(0, Vec::len),
        commands.sports.as_ref().map_or(0, Vec::len),
        commands.time.as_ref().map_or(0, Vec::len),
    ];
    if counts.iter().all(|count| *count == 0) {
        return Err(invalid(
            "web.run requires at least one operation; response_length alone is not an operation",
        ));
    }
    if counts[0] > 4 {
        return Err(invalid("search_query accepts at most four queries"));
    }
    if counts[0] == 4
        && !matches!(
            commands.response_length,
            Some(codex_api::SearchResponseLength::Medium | codex_api::SearchResponseLength::Long)
        )
    {
        return Err(invalid(
            "four search queries require response_length medium or long",
        ));
    }
    // Empty search queries remain supported by the documented accidental-call
    // escape hatch. Opaque references are valid, but blank references are not.
    let references = commands
        .open
        .iter()
        .flatten()
        .map(|op| op.ref_id.as_str())
        .chain(commands.click.iter().flatten().map(|op| op.ref_id.as_str()))
        .chain(commands.find.iter().flatten().map(|op| op.ref_id.as_str()))
        .chain(
            commands
                .screenshot
                .iter()
                .flatten()
                .map(|op| op.ref_id.as_str()),
        );
    if references
        .into_iter()
        .any(|reference| reference.trim().is_empty())
    {
        return Err(invalid(
            "page operations require a nonblank ref_id (a returned reference or URL)",
        ));
    }
    Ok(())
}

fn completed_turn_item(
    call_id: &str,
    action: WebSearchAction,
    status: &str,
    error: Option<String>,
) -> ExtensionTurnItem {
    let legacy_action = match &action {
        WebSearchAction::Search { query, queries } => CoreWebSearchAction::Search {
            query: query.clone(),
            queries: queries.clone(),
        },
        WebSearchAction::OpenPage { url } => CoreWebSearchAction::OpenPage { url: url.clone() },
        WebSearchAction::FindInPage { url, pattern } => CoreWebSearchAction::FindInPage {
            url: url.clone(),
            pattern: pattern.clone(),
        },
        WebSearchAction::Other => CoreWebSearchAction::Other,
    };
    let query = web_search_action_detail(&legacy_action);
    extension_turn_item(
        WebSearchItem {
            id: call_id.to_string(),
            query: query.clone(),
            action: Some(action),
            status: Some(status.to_string()),
            error,
        },
        EventMsg::WebSearchEnd(WebSearchEndEvent {
            call_id: call_id.to_string(),
            query,
            action: legacy_action,
        }),
    )
}

fn parse_commands(call: &ToolCall) -> Result<SearchCommands, FunctionCallError> {
    let arguments = call.function_arguments()?;
    if arguments.trim().is_empty() {
        return Ok(SearchCommands::default());
    }

    serde_json::from_str(arguments)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

fn command_action(commands: &SearchCommands) -> WebSearchAction {
    commands
        .search_query
        .as_deref()
        .and_then(query_action)
        .or_else(|| commands.image_query.as_deref().and_then(query_action))
        .or_else(|| {
            commands
                .open
                .as_deref()
                .and_then(|operations| operations.first())
                .map(|operation| WebSearchAction::OpenPage {
                    url: literal_url(&operation.ref_id),
                })
        })
        .or_else(|| {
            commands
                .find
                .as_deref()
                .and_then(|operations| operations.first())
                .map(|operation| WebSearchAction::FindInPage {
                    url: literal_url(&operation.ref_id),
                    pattern: Some(operation.pattern.clone()),
                })
        })
        .unwrap_or(WebSearchAction::Other)
}

fn query_action(queries: &[SearchQuery]) -> Option<WebSearchAction> {
    match queries {
        [] => None,
        [query] => Some(WebSearchAction::Search {
            query: Some(query.q.clone()),
            queries: None,
        }),
        queries => Some(WebSearchAction::Search {
            query: None,
            queries: Some(queries.iter().map(|query| query.q.clone()).collect()),
        }),
    }
}

fn literal_url(ref_id: &str) -> Option<String> {
    Url::parse(ref_id).is_ok().then(|| ref_id.to_string())
}

fn extension_turn_item(item: WebSearchItem, legacy_event: EventMsg) -> ExtensionTurnItem {
    // The legacy end event has no failure representation. Publishing it for a
    // failed request would overwrite the honest canonical item during replay.
    let legacy_events = if matches!(item.status.as_deref(), Some("failed" | "cancelled")) {
        Vec::new()
    } else {
        vec![legacy_event]
    };
    ExtensionTurnItem {
        item: ExtensionItem::WebSearch(item),
        legacy_events,
    }
}
