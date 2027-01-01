mod commands;
mod errors;

use std::future::poll_fn;
use std::sync::LazyLock;
use std::task::Poll;
use std::time::Duration;
use tokio::time::Instant;

use codex_api::ReqwestTransport;
use codex_api::SearchClient;
use codex_api::SearchRequest;
use codex_api::SearchSettings;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ResponsesApiTool;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolSpec;
use codex_extension_api::parse_tool_input_schema;
use codex_extension_items::ExtensionItem;
use codex_extension_items::web_search::WebSearchAction;
use codex_extension_items::web_search::WebSearchItem;
use codex_extension_items::web_search::WebSearchTerminal as SearchTerminal;
use codex_extension_items::web_search::web_search_action_detail;
use codex_http_client::RouteAwareClientPool;
use codex_model_provider::SharedModelProvider;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolExposure;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use http::HeaderMap;

use self::commands::command_action;
use self::commands::parse_commands;
use self::commands::query_list;
use self::commands::split_requests;
use self::commands::validate_commands;
use self::errors::cancelled_error;
use self::errors::http_setup_error;
use self::errors::provider_setup_error;
use self::errors::search_deadline_error;
use self::errors::search_error;
use self::errors::search_retry_after;
use self::errors::temporary_search_error;
use crate::history::recent_input;
use crate::output::SearchOutput;
use crate::schema::commands_schema;

pub(crate) const WEB_NAMESPACE: &str = "web";
pub(crate) const RUN_TOOL_NAME: &str = "run";
const WEB_RUN_DESCRIPTION: &str = r#"Tool for accessing the live web.

## Commands and usage

Batch independent queries/commands in one call. Examples:
- Search: `{"search_query":[{"q":"example","domains":["example.com"],"recency":7}]}`.
- Open/search within a page: `{"open":[{"ref_id":"https://example.com","lineno":120}],"find":[{"ref_id":"turn0search0","pattern":"example"}]}`.
- Follow a link: `{"click":[{"ref_id":"turn0fetch0","id":17}]}`.
- Images: `{"image_query":[{"q":"waterfalls"}]}`.
- PDF screenshot: `{"screenshot":[{"ref_id":"turn1view0","pageno":0}]}`.
- Data: `finance` accepts ticker/type/market; `weather` location; `sports` league/fn/team; `time` utc_offset. Use their schemas.

Omit the default `response_length: "short"`, other equivalent defaults, empty lists, and nulls.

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
// Separate, shared grace for ordered lifecycle settlement, not provider work.
// This also fits within the host's normal runtime cancellation cleanup window.
const WEB_EVENT_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(10);

fn web_search_spec() -> &'static ToolSpec {
    static SPEC: LazyLock<ToolSpec> = LazyLock::new(|| {
        let parameters = match parse_tool_input_schema(&commands_schema()) {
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
        let requests = split_requests(commands);
        let max_output_tokens = u64::try_from(call.truncation_policy.token_budget() / requests.len())
            .unwrap_or(u64::MAX);
        let input = recent_input(call.conversation_history.items());
        let mut start = call.turn_item_emitter.emit_started(ExtensionItem::WebSearch(
            WebSearchItem {
                id: call.call_id.clone(),
                query: String::new(),
                action: None,
                status: Some(WebSearchItem::IN_PROGRESS.to_string()),
                error: None,
            },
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
                (SearchTerminal::Cancelled, cancelled_error())
            } else {
                (SearchTerminal::Failed, search_deadline_error())
            };
            // A pending publication may already have admitted the canonical
            // start. Settle that same future, never replay it or let the
            // terminal item pass it. No provider request is started here.
            let settle_by = Instant::now() + WEB_EVENT_SETTLEMENT_TIMEOUT;
            if !start_polled {
                return Err(error);
            }
            let settled = tokio::time::timeout_at(settle_by, start).await.is_ok()
                && publish_terminal(&call, command_action, status, Some(error.to_string()), settle_by).await;
            if !settled {
                tracing::warn!(call_id = %call.call_id, "web search start/terminal settlement deadline expired");
            }
            return Err(with_settlement_status(error, settled));
        }
        drop(start);

        let mut output = String::new();
        let mut search_result = Some(Ok(()));
        for (index, commands) in requests.iter().enumerate() {
            let request = SearchRequest {
                id: self.session_id.clone(),
                model: call.model.clone(),
                input: input.clone(),
                commands: Some(commands.clone()),
                settings: self.settings.clone(),
                max_output_tokens: Some(max_output_tokens),
            };
            let deadline = if index == 0 {
                deadline
            } else {
                Instant::now() + SearchClient::<ReqwestTransport>::DEFAULT_OPERATION_TIMEOUT
            };
            match call
                .cancellation_token
                .run_until_cancelled(client.search_with_deadline(&request, HeaderMap::new(), deadline))
                .await
            {
                Some(Ok(response)) => {
                    if index > 0 {
                        output.push_str("\n\n");
                    }
                    output.push_str(&response.output);
                }
                Some(Err(err)) if index > 0 => {
                    // What the earlier requests found is delivered, with the rest named.
                    output.push_str(&format!(
                        "\n\n{SEARCH_STOPPED} {}. {}",
                        query_list(&requests[index..]),
                        search_error(&err)
                    ));
                    break;
                }
                Some(Err(err)) => {
                    search_result = Some(Err(err));
                    break;
                }
                None => {
                    search_result = None;
                    break;
                }
            }
        }
        // Settlement is separate from the absolute search deadline and must
        // still run on cancellation. A slow emitter cannot change the result
        // or cause a request to be replayed.
        let settle_by = Instant::now() + WEB_EVENT_SETTLEMENT_TIMEOUT;
        match search_result {
            None => {
                let error = cancelled_error();
                let settled = publish_terminal(&call, command_action, SearchTerminal::Cancelled, Some(error.to_string()), settle_by).await;
                Err(with_settlement_status(error, settled))
            }
            Some(Err(err)) => {
                let error = search_error(&err);
                let settled = publish_terminal(&call, command_action, SearchTerminal::Failed, Some(error.to_string()), settle_by).await;
                // Only relative retry advice needs to be refreshed after publication.
                let error = search_retry_after(&err)
                    .map_or(error, |advice| temporary_search_error(Some(advice)));
                Err(with_settlement_status(error, settled))
            }
            Some(Ok(())) => {
                let settled = publish_terminal(&call, command_action, SearchTerminal::Completed, None, settle_by).await;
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
    result: SearchTerminal,
    error: Option<String>,
    settle_by: Instant,
) -> bool {
    let status = result.as_str();
    let terminal = ExtensionItem::WebSearch(WebSearchItem {
        id: call.call_id.to_string(),
        query: web_search_action_detail(&action),
        action: Some(action),
        status: Some(status.to_string()),
        error,
    });
    // The emitter does not return a publication receipt. Never re-emit after
    // a timeout: the terminal event might already be persisted or delivered.
    let settled = Instant::now() < settle_by
        && tokio::time::timeout_at(settle_by, call.turn_item_emitter.emit_completed(terminal)).await.is_ok();
    if !settled {
        tracing::warn!(call_id = %call.call_id, status, "web search terminal publication did not settle before its deadline");
    }
    settled
}

const SEARCH_STOPPED: &str = "The search stopped here. No result for";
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
