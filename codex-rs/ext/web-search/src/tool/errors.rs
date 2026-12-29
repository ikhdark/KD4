use std::time::Duration;

use codex_api::ApiError;
use codex_api::TransportError;
use codex_extension_api::FunctionCallError;
use codex_http_client::BuildCustomCaTransportError;
use codex_http_client::BuildRouteAwareHttpClientError;
use codex_http_client::RetryAfter;
use codex_http_client::RouteAwareClientPoolError;
use codex_http_client::RouteAwareRequestError;
use codex_protocol::error::CodexErr;
use http::StatusCode;
use serde_json::Value;

const WEB_SEARCH_CANCELLED_MESSAGE: &str = "web search cancelled";

pub(super) fn cancelled_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(WEB_SEARCH_CANCELLED_MESSAGE.to_string())
}

const PROVIDER_CREDENTIALS_INACCESSIBLE: &str = concat!(
    "Provider credentials or their runtime could not be accessed. ",
    "Check credential availability if the problem persists.",
);
const PROVIDER_UNAVAILABLE: &str =
    "The current provider or authentication state could not be used for web search.";
const PROVIDER_SETUP_FAILED: &str = "Provider setup did not finish successfully.";

pub(super) fn provider_setup_error(error: CodexErr) -> FunctionCallError {
    // The account snapshot reports I/O failures and changes of authority.
    // Cancellation is handled by the caller, outside provider setup.
    let message = match error {
        CodexErr::Io(_) => PROVIDER_CREDENTIALS_INACCESSIBLE,
        CodexErr::UnsupportedOperation(_) => PROVIDER_UNAVAILABLE,
        _ => PROVIDER_SETUP_FAILED,
    };
    setup_error(message)
}

const PROXY_CONFIG_INVALID: &str =
    "The selected outbound proxy configuration is invalid. Correct it before retrying.";
const CA_BUNDLE_INVALID: &str =
    "The configured CA bundle is unavailable or invalid. Correct it before retrying.";

pub(super) fn http_setup_error(error: RouteAwareRequestError) -> FunctionCallError {
    use BuildCustomCaTransportError as CaError;
    use BuildRouteAwareHttpClientError as BuildError;
    use RouteAwareClientPoolError as PoolError;

    const INVALID_ENDPOINT: &str =
        "The provider endpoint configuration is invalid. Correct it before retrying.";

    const ROUTE_UNRESOLVED: &str = "The outbound network route could not be resolved.";
    const CLIENT_CA_ERROR: &str = "The HTTP client could not be built with the configured CA bundle.";
    const CLIENT_BUILD_FAILED: &str = "Local HTTP client construction failed.";

    let message = match error {
        RouteAwareRequestError::Timeout => return search_deadline_error(),
        RouteAwareRequestError::Route(PoolError::Resolve(_)) => ROUTE_UNRESOLVED,
        RouteAwareRequestError::Route(PoolError::Build(BuildError::InvalidProxyConfig { .. })) => {
            PROXY_CONFIG_INVALID
        }
        RouteAwareRequestError::Route(PoolError::Build(BuildError::CustomCa(
            CaError::ReadCaFile { .. }
            | CaError::InvalidCaFile { .. }
            | CaError::RegisterCertificate { .. }
            | CaError::RegisterRustlsCertificate { .. },
        ))) => CA_BUNDLE_INVALID,
        RouteAwareRequestError::Route(PoolError::Build(BuildError::CustomCa(
            CaError::BuildClientWithCustomCa { .. },
        ))) => CLIENT_CA_ERROR,
        RouteAwareRequestError::Build(_) | RouteAwareRequestError::Request(_) => INVALID_ENDPOINT,
        _ => CLIENT_BUILD_FAILED,
    };
    setup_error(message)
}

fn not_dispatched(reason: &str) -> String {
    format!("Web search was not dispatched. {reason}")
}

fn setup_error(reason: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(not_dispatched(reason))
}

const TIMED_OUT_BEFORE_DISPATCH: &str = "Web search timed out before dispatch. No evidence was retrieved.";

pub(super) fn search_deadline_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(
        TIMED_OUT_BEFORE_DISPATCH.to_string(),
    )
}

const SEARCH_CONTEXT_ERROR: &str = "Web search exceeded its context limit; no evidence was retrieved.";
const SEARCH_LIMIT_RECOVERY: &str = concat!(
    "Split independent command entries into smaller calls without dropping entries or changing their filters. ",
    "If the smallest call that preserves the requested operation still fails, report web evidence unavailable. The attached conversation is not a tool argument.",
);

fn limit_rejection(reason: &str) -> String {
    format!("{reason} {SEARCH_LIMIT_RECOVERY}")
}
const SEARCH_POLICY_ERROR: &str = "Web search was blocked by policy. Do not retry the same operation.";

fn replay_stopped_message(reason: &str) -> String {
    format!("{reason} Automatic replay was stopped to avoid duplicating the operation.")
}

fn replay_stopped(reason: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(replay_stopped_message(reason))
}

const RESPONSE_NOT_DECODED: &str =
    "Web search received a response, but decoding did not finish within the operation deadline.";
const RESPONSE_INCOMPLETE: &str = "Web search may have run, but no complete response was received.";
const SEARCH_ACCESS_DENIED: &str =
    "Web search access was denied. User authentication or permissions must be repaired before retrying.";
const SEARCH_BACKEND_UNAVAILABLE: &str =
    "The Codex live web backend (alpha/search) is unavailable at the ChatGPT Codex endpoint. No evidence was retrieved.";
const SEARCH_PAYLOAD_TOO_LARGE: &str =
    "Web search rejected the payload as too large; no evidence was retrieved.";
const SEARCH_RESPONSE_INVALID: &str =
    "Web search failed to obtain a valid service response. No evidence was retrieved; retry only if the evidence is still needed.";

// Standalone search uses the unary HTTP endpoint, not Responses stream events.
// HTTP rejections arrive as TransportError::Http, including their bounded body.
pub(super) fn search_error(error: &ApiError) -> FunctionCallError {
    let message = match error {
        ApiError::ProviderFailure { code: Some(code), .. } if code == ApiError::SEARCH_DEADLINE_CODE => {
            return search_deadline_error();
        }
        ApiError::ProviderFailure { code: Some(code), .. }
            if code == ApiError::SEARCH_DECODE_DEADLINE_CODE =>
        {
            return replay_stopped(
                RESPONSE_NOT_DECODED,
            );
        }
        ApiError::ProviderFailure { code: Some(code), .. }
            if code == ApiError::DISPATCH_OUTCOME_UNKNOWN_CODE =>
        {
            return replay_stopped(
                RESPONSE_INCOMPLETE,
            );
        }
        ApiError::Transport(TransportError::Http { status, body, .. }) => match *status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => SEARCH_ACCESS_DENIED,
            StatusCode::NOT_FOUND => SEARCH_BACKEND_UNAVAILABLE,
            StatusCode::PAYLOAD_TOO_LARGE => {
                return FunctionCallError::RespondToModel(limit_rejection(SEARCH_PAYLOAD_TOO_LARGE));
            }
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                return FunctionCallError::RespondToModel(request_rejection(body.as_deref()));
            }
            status if is_retryable_status(status) => {
                return temporary_search_error(search_retry_after(error));
            }
            _ => SEARCH_RESPONSE_INVALID,
        },
        _ => SEARCH_RESPONSE_INVALID,
    };
    FunctionCallError::RespondToModel(message.to_string())
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

pub(super) fn search_retry_after(error: &ApiError) -> Option<RetryAfter> {
    match error {
        ApiError::Transport(transport @ TransportError::Http { status, .. })
            if is_retryable_status(*status) =>
        {
            transport.retry_after()
        }
        _ => None,
    }
}

pub(super) fn temporary_search_error(advice: Option<RetryAfter>) -> FunctionCallError {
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

// Provider code, message prefix when there is no code, and the only reason exposed for either.
const PARAMETER_ERRORS: &[(&str, &str, &str)] = &[
    ("invalid_type", "Invalid type for '", "wrong value type"),
    ("invalid_value", "Invalid value for '", "invalid value"),
    ("missing_required_parameter", "Missing required parameter: '", "required value missing"),
    ("unsupported_parameter", "Unsupported parameter: '", "unsupported parameter"),
    ("unknown_parameter", "Unknown parameter: '", "unknown parameter"),
    ("unsupported_value", "Unsupported value: '", "unsupported value"),
];

fn request_rejection(diagnostic: Option<&str>) -> String {
    // Provider bodies and messages can contain credentials, user input, or
    // instructions. Use them only to select fixed known fields and reasons.
    let Some(diagnostic) = diagnostic.filter(|text| text.len() <= 8 * 1024) else {
        return rejection_message(None, None);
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
    let field = error.and_then(|error| error.get("param")?.as_str());
    if codes
        .clone()
        .any(|code| matches!(code, "context_length_exceeded" | "context_window_exceeded"))
        || message.starts_with("This model's maximum context length is ")
    {
        return match field.and_then(search_field) {
            Some("input") => rejection_message(Some("input"), Some("context limit exceeded")),
            _ => limit_rejection(SEARCH_CONTEXT_ERROR),
        };
    }

    let from_message = PARAMETER_ERRORS.iter().find_map(|&(_, prefix, reason)| {
        let (field, _) = message.strip_prefix(prefix)?.split_once('\'')?;
        Some((field, reason))
    });
    let field = field
        .and_then(search_field)
        .or_else(|| from_message.and_then(|(field, _)| search_field(field)));
    let reason = codes
        .find_map(|code| match code {
            "string_above_max_length" | "array_above_max_length" | "request_too_large" => {
                Some("size limit exceeded")
            }
            "invalid_parameter" | "invalid_parameter_combination" => {
                Some("invalid parameter or combination")
            }
            _ => PARAMETER_ERRORS
                .iter()
                .find_map(|&(name, _, reason)| (name == code).then_some(reason)),
        })
        .or(from_message.map(|(_, reason)| reason));
    rejection_message(field, reason)
}

const ATTACHED_HISTORY_REJECTED: &str =
    "The provider rejected the automatically attached conversation input. This tool has no argument to change it. Do not retry the same request or drop search commands to try to change that input; report this web evidence unavailable.";
const FIELD_SUPPLIED_BY_RUNTIME: &str =
    "The web-search runtime supplies this field. Do not add it to the command arguments or retry unchanged; report the named runtime setting as the blocker.";
const CORRECT_COMMAND_FIELD: &str =
    "Check the named command field against web.run's schema. Correct the rejected value without dropping other commands or changing their scope.";
const NO_REJECTION_LOCATOR: &str =
    "The provider did not identify a supported command field. Do not retry unchanged or guess which command to drop; report the rejection if there is no exact correction.";

fn rejection_message(field: Option<&str>, reason: Option<&str>) -> String {
    let reason = match (field, reason) {
        (Some(field), Some(reason)) => format!(" in `{field}` ({reason})"),
        (Some(field), None) => format!(" in `{field}`"),
        (None, Some(reason)) => format!(" ({reason})"),
        (None, None) => String::new(),
    };
    let next_step = match field {
        Some("input") => ATTACHED_HISTORY_REJECTED,
        Some("settings" | "model" | "max_output_tokens") => {
            FIELD_SUPPLIED_BY_RUNTIME
        }
        Some(_) => CORRECT_COMMAND_FIELD,
        None => NO_REJECTION_LOCATOR,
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
