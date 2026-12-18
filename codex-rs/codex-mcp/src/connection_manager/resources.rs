//! Resource and template operations, including bounded multi-server collection.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::McpConnectionManager;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use serde_json::Value as JsonValue;
use tokio::task::JoinSet;
use tracing::warn;

const MAX_MCP_SERVER_COLLECTION_ERROR_CHARS: usize = 240;
const MAX_MCP_COLLECTION_PAGES: usize = 100;
const MAX_MCP_COLLECTION_ITEMS: usize = 10_000;

// An exhaustive collection returns a retained prefix with its retry cursor on
// late failure. Metadata travels with the page so single-server callers cannot
// accidentally drop the incomplete status when extracting a successful prefix.
async fn collect_resource_pages<T, F, Fut>(
    budget: Duration,
    stop_after_page: impl Fn(&[T]) -> bool,
    mut fetch: F,
) -> Result<(Vec<T>, Option<String>, Option<rmcp::model::MetaObject>)>
where
    F: FnMut(Option<String>, Duration) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    let deadline = tokio::time::Instant::now() + budget;
    let mut items = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut completed_pages = 0;
    let failure = loop {
        if completed_pages == MAX_MCP_COLLECTION_PAGES {
            break "collection page limit reached".to_string();
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break "collection deadline expired".to_string();
        }
        let page = tokio::time::timeout_at(deadline, fetch(cursor.clone(), remaining)).await;
        let (page_items, next) = match page {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => break sanitize_server_collection_error(error),
            Err(_) => break "collection deadline expired".to_string(),
        };
        if items.len().saturating_add(page_items.len()) > MAX_MCP_COLLECTION_ITEMS {
            break "collection item limit reached; retry the unconsumed page".to_string();
        }
        let stop = stop_after_page(&page_items);
        items.extend(page_items);
        completed_pages += 1;
        cursor = next;
        let Some(next) = cursor.as_ref() else {
            return Ok((items, None, None));
        };
        if !seen.insert(next.clone()) {
            break "server returned a repeated continuation cursor".to_string();
        }
        if stop {
            return Ok((items, cursor, None));
        }
    };
    if completed_pages == 0 {
        return Err(anyhow!(failure));
    }
    let message = format!("incomplete collection after {completed_pages} page(s): {failure}");
    let mut meta = rmcp::model::MetaObject::new();
    meta.insert("codex/collectionError".into(), JsonValue::String(message));
    Ok((items, cursor, Some(meta)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServerCollectionError {
    pub server: String,
    pub message: String,
}

impl McpServerCollectionError {
    pub(crate) fn new(server: String, message: impl Display) -> Self {
        Self {
            server,
            message: sanitize_server_collection_error(message),
        }
    }
}

#[derive(Debug)]
pub struct McpServerCollection<T> {
    pub results: HashMap<String, T>,
    pub errors: Vec<McpServerCollectionError>,
}

impl<T> Default for McpServerCollection<T> {
    fn default() -> Self {
        Self {
            results: HashMap::new(),
            errors: Vec::new(),
        }
    }
}

fn sanitize_server_collection_error(message: impl Display) -> String {
    use std::fmt::Write;

    const MAX: usize = MAX_MCP_SERVER_COLLECTION_ERROR_CHARS;
    const MARKER: &str = " … ";
    const HEAD: usize = (MAX - 3) / 2;
    const TAIL: usize = MAX - 3 - HEAD;

    #[derive(Default)]
    struct Summary {
        short: String,
        count: usize,
        tail: VecDeque<char>,
        space: bool,
    }

    impl Summary {
        fn push(&mut self, ch: char) {
            self.count = self.count.saturating_add(1);
            if self.count <= MAX {
                self.short.push(ch);
            }
            if self.tail.len() == TAIL {
                self.tail.pop_front();
            }
            self.tail.push_back(ch);
        }
    }

    impl Write for Summary {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for ch in text.chars() {
                if ch.is_whitespace() {
                    self.space = self.count > 0;
                } else {
                    if std::mem::take(&mut self.space) {
                        self.push(' ');
                    }
                    self.push(ch);
                }
            }
            Ok(())
        }
    }

    let mut summary = Summary::default();
    if write!(summary, "{message}").is_err() || summary.count == 0 {
        return "request failed".to_string();
    }
    if summary.count > MAX {
        let prefix_bytes = summary.short.char_indices().nth(HEAD).map(|(index, _)| index);
        if let Some(prefix_bytes) = prefix_bytes {
            summary.short.truncate(prefix_bytes);
        }
        summary.short.push_str(MARKER);
        summary.short.extend(summary.tail);
    }
    summary.short
}

impl McpConnectionManager {
    /// Returns the coarse negotiated resources capability for fully started servers.
    pub async fn has_ready_server_with_resources(&self) -> bool {
        for client in self.clients.values() {
            if client.is_deferred_unstarted()
                && client
                    .deferred_snapshot()
                    .is_some_and(|catalog| catalog.server_supports_resources_capability)
            {
                return true;
            }
            if !client.startup_complete.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(managed_client) = client.client().await
                && managed_client.client.is_healthy().await
                && managed_client
                    .current_catalog()
                    .is_some_and(|catalog| catalog.server_supports_resources_capability)
            {
                return true;
            }
        }
        false
    }

    pub async fn list_all_resources(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(include_server, None).await
    }

    /// Returns complete ordered pages through the first raw URI prefix match.
    /// An unvisited suffix has the server's opaque continuation cursor.
    pub async fn list_resources_through_uri_prefix(
        &self,
        server: &str,
        uri_prefix: &str,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(|candidate| candidate == server, Some(uri_prefix))
            .await
    }

    async fn list_resources_with_stop(
        &self,
        include_server: impl Fn(&str) -> bool,
        uri_prefix: Option<&str>,
    ) -> McpServerCollection<ListResourcesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        let clients_snapshot = &self.clients;

        for (server_name, async_managed_client) in clients_snapshot
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let uri_prefix = uri_prefix.map(str::to_owned);
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let client = &managed_client.client;
                let result = collect_resource_pages(
                    managed_client.tool_timeout,
                    |page: &[rmcp::model::Resource]| {
                        uri_prefix.as_deref().is_some_and(|prefix| {
                            page.iter().any(|resource| resource.uri.starts_with(prefix))
                        })
                    },
                    |cursor, remaining| {
                        async move {
                            let params = cursor.map(|cursor| {
                                PaginatedRequestParams::default().with_cursor(Some(cursor))
                            });
                            let page = client
                                .list_resources(params, Some(remaining))
                                .await?;
                            Ok((page.resources, page.next_cursor))
                        }
                    },
                )
                .await
                .map(|(resources, next_cursor, meta)| {
                    Some(ListResourcesResult {
                        result_type: None,
                        meta,
                        next_cursor,
                        ttl_ms: None,
                        cache_scope: None,
                        resources,
                    })
                });
                (server_name, result)
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(resources))))) => {
                    task_servers.remove(&task_id);
                    if let Some(message) = resources
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("codex/collectionError"))
                        .and_then(JsonValue::as_str)
                    {
                        collection
                            .errors
                            .push(McpServerCollectionError::new(server_name.clone(), message));
                    }
                    collection.results.insert(server_name, resources);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Failed to list resources for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Task panic when listing resources for MCP server: {err:#}"
                    );
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns the first resource page from servers selected by
    /// `include_server`. Callers can continue an unfinished server catalog with
    /// [`Self::list_resources`] and that server's returned cursor.
    pub async fn list_resource_pages(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourcesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        for (server_name, async_managed_client) in self
            .clients
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let timeout = Some(managed_client.tool_timeout);
                let client = managed_client.client.clone();
                (
                    server_name,
                    client
                        .list_resources(/*params*/ None, timeout)
                        .await
                        .map(Some),
                )
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(page))))) => {
                    task_servers.remove(&task_id);
                    collection.results.insert(server_name, page);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Failed to list resources for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Task panic when listing resources for MCP server: {err:#}"
                    );
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns resource templates and sanitized per-server failures from
    /// servers selected by `include_server`.
    pub async fn list_all_resource_templates(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        let clients_snapshot = &self.clients;

        for (server_name, async_managed_client) in clients_snapshot
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let client = &managed_client.client;
                let result = collect_resource_pages(
                    managed_client.tool_timeout,
                    |_| false,
                    |cursor, remaining| {
                        async move {
                            let params = cursor.map(|cursor| {
                                PaginatedRequestParams::default().with_cursor(Some(cursor))
                            });
                            let page = client
                                .list_resource_templates(params, Some(remaining))
                                .await?;
                            Ok((page.resource_templates, page.next_cursor))
                        }
                    },
                )
                .await
                .map(|(resource_templates, next_cursor, meta)| {
                    Some(ListResourceTemplatesResult {
                        result_type: None,
                        meta,
                        next_cursor,
                        ttl_ms: None,
                        cache_scope: None,
                        resource_templates,
                    })
                });
                (server_name, result)
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(templates))))) => {
                    task_servers.remove(&task_id);
                    if let Some(message) = templates
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("codex/collectionError"))
                        .and_then(JsonValue::as_str)
                    {
                        collection
                            .errors
                            .push(McpServerCollectionError::new(server_name.clone(), message));
                    }
                    collection.results.insert(server_name, templates);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Failed to list resource templates for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/templates/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Task panic when listing resource templates for MCP server: {err:#}"
                    );
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource-template listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns the first resource-template page from servers selected by
    /// `include_server`. Callers can continue an unfinished server catalog with
    /// [`Self::list_resource_templates`] and that server's returned cursor.
    pub async fn list_resource_template_pages(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        for (server_name, async_managed_client) in self
            .clients
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let timeout = Some(managed_client.tool_timeout);
                let client = managed_client.client.clone();
                (
                    server_name,
                    client
                        .list_resource_templates(None, timeout)
                        .await
                        .map(Some),
                )
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(page))))) => {
                    task_servers.remove(&task_id);
                    collection.results.insert(server_name, page);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Failed to list resource templates for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/templates/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Task panic when listing resource templates for MCP server: {err:#}"
                    );
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource-template listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// List resources from the specified server.
    pub async fn list_resources(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourcesResult> {
        let managed = self.client_by_name(server).await?;
        let timeout = Some(managed.tool_timeout);

        managed
            .client
            .list_resources(params, timeout)
            .await
            .with_context(|| format!("resources/list failed for `{server}`"))
    }

    /// List resource templates from the specified server.
    pub async fn list_resource_templates(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourceTemplatesResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = Some(managed.tool_timeout);

        client
            .list_resource_templates(params, timeout)
            .await
            .with_context(|| format!("resources/templates/list failed for `{server}`"))
    }

    /// Read a resource from the specified server.
    pub async fn read_resource(
        &self,
        server: &str,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = Some(managed.tool_timeout);
        let uri = params.uri.clone();

        client
            .read_resource(params, timeout)
            .await
            .with_context(|| format!("resources/read failed for `{server}` ({uri})"))
    }
}
