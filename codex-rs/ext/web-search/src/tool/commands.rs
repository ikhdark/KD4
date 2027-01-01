use codex_api::SearchCommands;
use codex_api::SearchQuery;
use codex_api::SearchResponseLength;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_items::web_search::WebSearchAction;
use url::Url;

pub(super) fn parse_commands(call: &ToolCall) -> Result<SearchCommands, FunctionCallError> {
    let arguments = call.function_arguments()?;
    if arguments.trim().is_empty() {
        return Ok(SearchCommands::default());
    }

    serde_json::from_str(arguments)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

const OPERATION_REQUIRED: &str =
    "web.run requires at least one operation; response_length alone is not an operation";
/// The service takes this many queries in one request, and that many only with a longer response.
const MAX_QUERIES_PER_REQUEST: usize = 4;
const PAGE_REFERENCE_REQUIRED: &str =
    "page operations require a nonblank ref_id (a returned reference or URL)";

pub(super) fn validate_commands(commands: &SearchCommands) -> Result<(), FunctionCallError> {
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
            OPERATION_REQUIRED,
        ));
    }

    // Empty query text is accepted. Page references may be opaque but not blank.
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
            PAGE_REFERENCE_REQUIRED,
        ));
    }
    Ok(())
}

/// The requests that run `commands` within the limits of the service, in order. The first one
/// carries every operation that is not a search query.
pub(super) fn split_requests(mut commands: SearchCommands) -> Vec<SearchCommands> {
    let length = commands.response_length.clone();
    let queries = commands.search_query.take().unwrap_or_default();
    let mut groups = queries
        .chunks(MAX_QUERIES_PER_REQUEST)
        .map(|queries| SearchCommands {
            search_query: Some(queries.to_vec()),
            response_length: match &length {
                None | Some(SearchResponseLength::Short)
                    if queries.len() == MAX_QUERIES_PER_REQUEST =>
                {
                    Some(SearchResponseLength::Medium)
                }
                length => length.clone(),
            },
            ..Default::default()
        })
        .collect::<Vec<_>>();
    match groups.first_mut() {
        Some(first) => {
            *first = SearchCommands {
                search_query: first.search_query.take(),
                response_length: first.response_length.take(),
                ..commands
            };
        }
        None => groups.push(commands),
    }
    groups
}

/// Names the queries of the requests that did not run.
pub(super) fn query_list(requests: &[SearchCommands]) -> String {
    requests
        .iter()
        .flat_map(|request| request.search_query.iter().flatten())
        .map(|query| format!("`{}`", query.q))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn command_action(commands: &SearchCommands) -> WebSearchAction {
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
