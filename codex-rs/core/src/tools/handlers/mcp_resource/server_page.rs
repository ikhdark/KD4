//! Owns choosing between one page or an exhaustive listing of a server.

use std::future::Future;

use codex_mcp::McpServerCollection;
use rmcp::model::PaginatedRequestParams;

use crate::FunctionCallError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum McpListStrategy {
    Exhaustive,
    ExplicitPage,
}

fn mcp_list_strategy(cursor: Option<&str>, page_only: bool) -> McpListStrategy {
    if page_only || cursor.is_some() {
        McpListStrategy::ExplicitPage
    } else {
        McpListStrategy::Exhaustive
    }
}

pub(super) async fn list_mcp_server_page<Page, Exhaustive, ExhaustiveFuture, Explicit, ExplicitFuture>(
    cursor: Option<String>,
    page_only: bool,
    exhaustive: Exhaustive,
    explicit: Explicit,
) -> Result<Page, FunctionCallError>
where
    Exhaustive: FnOnce() -> ExhaustiveFuture,
    ExhaustiveFuture: Future<Output = Result<Page, FunctionCallError>>,
    Explicit: FnOnce(Option<PaginatedRequestParams>) -> ExplicitFuture,
    ExplicitFuture: Future<Output = Result<Page, FunctionCallError>>,
{
    match mcp_list_strategy(cursor.as_deref(), page_only) {
        McpListStrategy::Exhaustive => exhaustive().await,
        McpListStrategy::ExplicitPage => {
            let params =
                cursor.map(|value| PaginatedRequestParams::default().with_cursor(Some(value)));
            explicit(params).await
        }
    }
}

pub(super) fn take_server_result<Page>(
    mut collection: McpServerCollection<Page>,
    server: &str,
    operation: &str,
) -> Result<Page, FunctionCallError> {
    collection.results.remove(server).ok_or_else(|| {
        collection
            .errors
            .into_iter()
            .find(|error| error.server == server)
            .map_or_else(
                || {
                    FunctionCallError::RespondToModel(format!(
                        "{operation} failed: unknown MCP server '{server}'"
                    ))
                },
                |error| FunctionCallError::RespondToModel(error.message),
            )
    })
}
