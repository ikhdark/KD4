//! Resource and template operations, including bounded multi-server collection.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use super::McpConnectionManager;
use super::McpServerAccessError;
use crate::rmcp_client::ManagedClient;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use rmcp::model::ConstString;
use rmcp::model::ListResourceTemplatesRequestMethod;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesRequestMethod;
use rmcp::model::ListResourcesResult;
use rmcp::model::MetaObject;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use serde_json::Value as JsonValue;
use tokio::task::JoinSet;
use tracing::warn;

const COLLECTION_ERROR_META_KEY: &str = "codex/collectionError";
const COLLECTION_DEADLINE_EXPIRED: &str = "collection deadline expired";
const COLLECTION_ITEM_LIMIT_REACHED: &str = "collection item limit reached; retry the unconsumed page";

const MAX_MCP_COLLECTION_PAGES: usize = 100;
const MAX_MCP_COLLECTION_ITEMS: usize = 10_000;

enum ResourceServerSelection<'a> {
    Matching(Vec<&'a str>),
    Named(&'a str),
}

struct ResourceList {
    method: &'static str,
    subject: &'static str,
    task_failure: &'static str,
}

const RESOURCES: ResourceList = ResourceList {
    method: ListResourcesRequestMethod::VALUE,
    subject: "resources",
    task_failure: "resource listing task failed",
};

const RESOURCE_TEMPLATES: ResourceList = ResourceList {
    method: ListResourceTemplatesRequestMethod::VALUE,
    subject: "resource templates",
    task_failure: "resource-template listing task failed",
};

// A late failure travels with the prefix both as page metadata (for callers
// extracting one server) and as a diagnostic for the aggregate.
async fn collect_resource_pages<T, Page, F, Fut>(
    budget: Duration,
    admitted: impl Fn() -> bool,
    stop_after_page: impl Fn(&[T]) -> bool,
    mut fetch: F,
    build_page: impl FnOnce(Vec<T>, Option<String>, Option<MetaObject>) -> Page,
) -> Result<(Page, Option<String>)>
where
    F: FnMut(Option<PaginatedRequestParams>, Duration) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    let deadline = tokio::time::Instant::now() + budget;
    let mut items = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut completed_pages = 0;
    let failure = loop {
        if !admitted() {
            return Err(anyhow!(super::PLUGIN_SERVER_DISABLED));
        }
        if completed_pages == MAX_MCP_COLLECTION_PAGES {
            break "collection page limit reached".to_string();
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break COLLECTION_DEADLINE_EXPIRED.to_string();
        }
        let params = cursor
            .clone()
            .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = tokio::time::timeout_at(deadline, fetch(params, remaining)).await;
        let (page_items, next) = match page {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => break sanitize_server_collection_error(error),
            Err(_) => break COLLECTION_DEADLINE_EXPIRED.to_string(),
        };
        if items.len().saturating_add(page_items.len()) > MAX_MCP_COLLECTION_ITEMS {
            break COLLECTION_ITEM_LIMIT_REACHED.to_string();
        }
        let stop = stop_after_page(&page_items);
        items.extend(page_items);
        completed_pages += 1;
        cursor = next;
        let Some(next) = cursor.as_ref() else {
            return Ok((build_page(items, None, None), None));
        };
        if !seen.insert(next.clone()) {
            // The returned cursor is known to revisit a consumed page.
            cursor = None;
            break "server returned a repeated continuation cursor".to_string();
        }
        if stop {
            return Ok((build_page(items, cursor, None), None));
        }
    };
    if completed_pages == 0 {
        return Err(anyhow!(failure));
    }
    let message = format!("incomplete collection after {completed_pages} page(s): {failure}");
    let mut meta = MetaObject::new();
    meta.insert(
        COLLECTION_ERROR_META_KEY.into(),
        JsonValue::String(message.clone()),
    );
    Ok((build_page(items, cursor, Some(meta)), Some(message)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServerCollectionError {
    pub server: String,
    pub message: String,
}

impl McpServerCollectionError {
    /// The bounded form of a partial-page warning in the aggregate error list.
    pub fn summary(message: &str) -> String {
        sanitize_server_collection_error(message)
    }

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

    const MAX: usize = 240;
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

impl ManagedClient {
    fn ensure_resource_listing(&self, server: &str) -> Result<(), McpServerAccessError> {
        let catalog = self.negotiated_catalog()
            .ok_or_else(|| McpServerAccessError::Unavailable(server.to_owned()))?;
        if !catalog.server_supports_resources_capability {
            return Err(McpServerAccessError::ResourcesUnsupported(server.to_owned()));
        }
        Ok(())
    }
}

impl McpConnectionManager {
    pub async fn list_all_resources(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourcesResult> {
        let selection = self.matching_resource_servers(include_server);
        self.list_resources_with_stop(selection, None)
            .await
    }

    /// Exhaustively list one explicitly requested server, reporting why it could not be listed.
    pub async fn list_resources_for_server(
        &self,
        server: &str,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(ResourceServerSelection::Named(server), None)
            .await
    }

    /// Returns complete ordered pages through the first raw URI prefix match.
    /// An unvisited suffix has the server's opaque continuation cursor.
    pub async fn list_resources_through_uri_prefix(
        &self,
        server: &str,
        uri_prefix: &str,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(ResourceServerSelection::Named(server), Some(uri_prefix))
            .await
    }

    async fn list_resources_with_stop(
        &self,
        selection: ResourceServerSelection<'_>,
        uri_prefix: Option<&str>,
    ) -> McpServerCollection<ListResourcesResult> {
        let uri_prefix = uri_prefix.map(std::sync::Arc::<str>::from);
        self.list_on_resource_servers(selection, RESOURCES, move |managed, provenance, name| async move {
            let client = &managed.client;
            collect_resource_pages(
                managed.tool_timeout,
                || provenance.admits(&name),
                |page: &[rmcp::model::Resource]| {
                    uri_prefix.as_deref().is_some_and(|prefix| {
                        page.iter().any(|resource| resource.uri.starts_with(prefix))
                    })
                },
                |params, remaining| async move {
                    let page = client.list_resources(params, Some(remaining)).await?;
                    Ok((page.resources, page.next_cursor))
                },
                |resources, next_cursor, meta| ListResourcesResult {
                    result_type: None,
                    meta,
                    next_cursor,
                    ttl_ms: None,
                    cache_scope: None,
                    resources,
                },
            )
            .await
        })
        .await
    }

    /// Returns resource templates and sanitized per-server failures from
    /// servers selected by `include_server`.
    pub async fn list_all_resource_templates(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        let selection = self.matching_resource_servers(include_server);
        self.list_resource_templates_selected(selection).await
    }

    /// Exhaustively list templates from one explicitly requested server.
    pub async fn list_resource_templates_for_server(
        &self,
        server: &str,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_resource_templates_selected(ResourceServerSelection::Named(server)).await
    }

    async fn list_resource_templates_selected(
        &self,
        selection: ResourceServerSelection<'_>,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_on_resource_servers(selection, RESOURCE_TEMPLATES, |managed, provenance, name| async move {
            let client = &managed.client;
            collect_resource_pages(
                managed.tool_timeout,
                || provenance.admits(&name),
                |_| false,
                |params, remaining| async move {
                    let page = client
                        .list_resource_templates(params, Some(remaining))
                        .await?;
                    Ok((page.resource_templates, page.next_cursor))
                },
                |resource_templates, next_cursor, meta| ListResourceTemplatesResult {
                    result_type: None,
                    meta,
                    next_cursor,
                    ttl_ms: None,
                    cache_scope: None,
                    resource_templates,
                },
            )
            .await
        })
        .await
    }

    fn matching_resource_servers(
        &self,
        include: impl Fn(&str) -> bool,
    ) -> ResourceServerSelection<'_> {
        ResourceServerSelection::Matching(
            self.server_definitions
                .iter()
                .filter(|(name, config)| {
                    config.enabled && self.tool_plugin_provenance.admits(name) && include(name)
                })
                .map(|(name, _)| name.as_str())
                .collect(),
        )
    }

    async fn list_on_resource_servers<Page, Fut>(
        &self,
        selection: ResourceServerSelection<'_>,
        operation: ResourceList,
        list: impl FnOnce(ManagedClient, std::sync::Arc<super::ToolPluginProvenance>, String) -> Fut + Clone + Send + 'static,
    ) -> McpServerCollection<Page>
    where
        Page: Send + 'static,
        Fut: Future<Output = Result<(Page, Option<String>)>> + Send + 'static,
    {
        let explicit = matches!(selection, ResourceServerSelection::Named(_));
        let servers = match selection {
            ResourceServerSelection::Matching(servers) => servers,
            ResourceServerSelection::Named(server) => vec![server],
        };
        let mut collection = McpServerCollection::default();
        let mut tasks = JoinSet::new();
        let mut task_servers = HashMap::new();
        for server in servers {
            let client = match self.client_registration(server) {
                Ok(client) => client.clone(),
                Err(error) => {
                    collection.errors.push(McpServerCollectionError::new(
                        server.to_owned(), error,
                    ));
                    continue;
                }
            };
            let list = list.clone();
            let name = server.to_owned();
            let task = tasks.spawn(async move {
                let managed = client
                    .client_for_operation()
                    .await
                    .with_context(|| McpServerAccessError::Unavailable(name.clone()))?;
                if !client.tool_plugin_provenance.admits(&name) {
                    return Err(McpServerAccessError::WorkspaceDisabled(name).into());
                }
                match managed.ensure_resource_listing(&name) {
                    Ok(()) => {}
                    Err(McpServerAccessError::ResourcesUnsupported(_)) if !explicit => return Ok(None),
                    Err(error) => return Err(error.into()),
                }
                list(managed, std::sync::Arc::clone(&client.tool_plugin_provenance), name).await.map(Some)
            });
            task_servers.insert(task.id(), server);
        }

        while let Some(joined) = tasks.join_next_with_id().await {
            let (id, result) = match joined {
                Ok(pair) => pair,
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Task panic when listing {} for MCP server: {err:#}", operation.subject
                    );
                    let server = task_servers.remove(&err.id()).unwrap_or("unknown");
                    collection.errors.push(McpServerCollectionError::new(
                        server.to_owned(),
                        operation.task_failure,
                    ));
                    continue;
                }
            };
            let server = task_servers.remove(&id).unwrap_or("unknown");
            // Do not publish a page fetched while the server lost admission.
            let result = self.ensure_server_admitted(server).and(result);
            match result {
                Ok(None) => {}
                Ok(Some((page, warning))) => {
                    if let Some(message) = warning {
                        collection
                            .errors
                            .push(McpServerCollectionError::new(server.to_owned(), message));
                    }
                    collection.results.insert(server.to_owned(), page);
                }
                Err(err) => {
                    warn!(
                        target: "codex_mcp::connection_manager",
                        "Failed to list {} for MCP server '{server}': {err:#}", operation.subject
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server.to_owned(),
                        format!("{} failed: {err:#}", operation.method),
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
        managed.ensure_resource_listing(server)?;
        let timeout = Some(managed.tool_timeout);

        let mut result = managed
            .client
            .list_resources(params, timeout)
            .await
            .with_context(|| format!("resources/list failed for `{server}`"))?;
        self.ensure_server_admitted(server)?;
        // A wire page cannot assert the host's exhaustive-collection outcome.
        remove_collection_error(&mut result.meta);
        Ok(result)
    }

    /// List resource templates from the specified server.
    pub async fn list_resource_templates(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourceTemplatesResult> {
        let managed = self.client_by_name(server).await?;
        managed.ensure_resource_listing(server)?;
        let client = managed.client.clone();
        let timeout = Some(managed.tool_timeout);

        let mut result = client
            .list_resource_templates(params, timeout)
            .await
            .with_context(|| format!("resources/templates/list failed for `{server}`"))?;
        self.ensure_server_admitted(server)?;
        remove_collection_error(&mut result.meta);
        Ok(result)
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

        let result = client
            .read_resource(params, timeout)
            .await
            .with_context(|| format!("resources/read failed for `{server}` ({uri})"))?;
        self.ensure_server_admitted(server)?;
        Ok(result)
    }
}

fn remove_collection_error(meta: &mut Option<MetaObject>) {
    if let Some(meta) = meta {
        meta.0.remove(COLLECTION_ERROR_META_KEY);
    }
}
