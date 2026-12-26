use codex_api::SearchCommands;
use codex_api::SearchQuery;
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
const TOO_MANY_SEARCH_QUERIES: &str =
    "No search ran. Split the original search_query list into calls of at most four entries without dropping any query. In each four-entry call set response_length to \"medium\" unless it is already \"long\".";
const FOUR_QUERIES_NEED_LONGER_RESPONSE: &str =
    "No search ran. Retry the same four queries with response_length set to \"medium\".";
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
    if counts[0] > 4 {
        return Err(invalid(TOO_MANY_SEARCH_QUERIES));
    }
    if counts[0] == 4
        && !matches!(
            commands.response_length,
            Some(codex_api::SearchResponseLength::Medium | codex_api::SearchResponseLength::Long)
        )
    {
        return Err(invalid(
            FOUR_QUERIES_NEED_LONGER_RESPONSE,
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
