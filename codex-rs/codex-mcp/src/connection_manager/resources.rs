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
use crate::tools::MCP_TOOL_NAME_PREFIX;
use crate::tools::server_namespace;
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

/// How long finished servers wait for the others when Astra lists all of them.
pub const ALL_SERVERS_PATIENCE: Duration = Duration::from_secs(10);
const SERVER_STILL_BUSY: &str = "no answer yet, so the other servers are shown without it. Name this server to wait for its list";

const MAX_MCP_COLLECTION_PAGES: usize = 100;
const MAX_MCP_COLLECTION_ITEMS: usize = 10_000;

enum ResourceServerSelection<'a> {
    All { servers: Vec<&'a str>, patience: Option<Duration> },
    Named(&'a str),
}

impl<'a> ResourceServerSelection<'a> {
    fn of(servers: &'a [String]) -> Self {
        Self::All { servers: servers.iter().map(String::as_str).collect(), patience: None }
    }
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
    start: Option<String>,
    admitted: impl Fn() -> bool,
    mut fetch: F,
    build_page: impl FnOnce(Vec<T>, Option<String>, Option<MetaObject>) -> Page,
) -> Result<(Page, Option<String>)>
where
    F: FnMut(Option<PaginatedRequestParams>, Duration) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    let deadline = tokio::time::Instant::now() + budget;
    let mut items = Vec::new();
    let mut seen = start.iter().cloned().collect::<HashSet<String>>();
    let mut cursor = start;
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
    /// Lists every server. After `patience` the finished ones do not wait for the others.
    pub async fn list_all_resources(
        &self,
        patience: Duration,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_selected(self.all_resource_servers(patience), None).await
    }

    /// Lists these servers and waits for all of them. One without resources is no error.
    pub(crate) async fn list_resources_of(&self, servers: &[String]) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_selected(ResourceServerSelection::of(servers), None).await
    }

    /// Exhaustively list one explicitly requested server from the cursor on, reporting why it
    /// could not be listed.
    pub async fn list_resources_for_server(
        &self,
        server: &str,
        cursor: Option<String>,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_selected(ResourceServerSelection::Named(server), cursor).await
    }

    async fn list_resources_selected(
        &self,
        selection: ResourceServerSelection<'_>,
        cursor: Option<String>,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_on_resource_servers(selection, RESOURCES, move |managed, provenance, name| async move {
            let client = &managed.client;
            collect_resource_pages(
                managed.tool_timeout,
                cursor,
                || provenance.admits(&name),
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

    /// The same for resource templates.
    pub async fn list_all_resource_templates(
        &self,
        patience: Duration,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_resource_templates_selected(self.all_resource_servers(patience), None).await
    }

    pub(crate) async fn list_resource_templates_of(
        &self,
        servers: &[String],
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_resource_templates_selected(ResourceServerSelection::of(servers), None).await
    }

    /// Exhaustively list templates from one explicitly requested server from the cursor on.
    pub async fn list_resource_templates_for_server(
        &self,
        server: &str,
        cursor: Option<String>,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_resource_templates_selected(ResourceServerSelection::Named(server), cursor).await
    }

    async fn list_resource_templates_selected(
        &self,
        selection: ResourceServerSelection<'_>,
        cursor: Option<String>,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        self.list_on_resource_servers(selection, RESOURCE_TEMPLATES, move |managed, provenance, name| async move {
            let client = &managed.client;
            collect_resource_pages(
                managed.tool_timeout,
                cursor,
                || provenance.admits(&name),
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

    fn all_resource_servers(&self, patience: Duration) -> ResourceServerSelection<'_> {
        ResourceServerSelection::All { servers: self.enabled_servers().collect(), patience: Some(patience) }
    }

    fn enabled_servers(&self) -> impl Iterator<Item = &str> {
        self.server_definitions
            .iter()
            .filter(|(name, config)| config.enabled && self.tool_plugin_provenance.admits(name))
            .map(|(name, _)| name.as_str())
    }

    /// The configured name of a server that is named as its tools show it (`mcp__demo`), or with
    /// another case or separator. Only for reads: an approval is bound to the exact name.
    pub fn resource_server_name(&self, name: &str) -> Result<String, McpServerAccessError> {
        if self.server_definitions.contains_key(name) {
            return Ok(name.to_owned());
        }
        let wanted = loose_server_name(name);
        let mut matches = self.enabled_servers().filter(|server| {
            server_namespace(server) == name || loose_server_name(server) == wanted
        });
        match (matches.next(), matches.next()) {
            (Some(server), None) => Ok(server.to_owned()),
            _ => {
                let mut servers: Vec<_> = self.enabled_servers().collect();
                servers.sort_unstable();
                Err(McpServerAccessError::NoSuchServer {
                    name: name.to_owned(),
                    servers: servers.join(", "),
                })
            }
        }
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
        let (servers, patience) = match selection {
            ResourceServerSelection::All { servers, patience } => (servers, patience),
            ResourceServerSelection::Named(server) => (vec![server], None),
        };
        let patience_ends = patience.map(|patience| tokio::time::Instant::now() + patience);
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

        loop {
            // Without any list, waiting is still better than an answer that holds nothing.
            let joined = match patience_ends.filter(|_| !collection.results.is_empty()) {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, tasks.join_next_with_id()).await {
                        Ok(joined) => joined,
                        Err(_) => break,
                    }
                }
                None => tasks.join_next_with_id().await,
            };
            let Some(joined) = joined else { break };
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
        collection.errors.extend(task_servers.into_values().map(|server| {
            McpServerCollectionError::new(server.to_owned(), SERVER_STILL_BUSY)
        }));
        collection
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

fn loose_server_name(name: &str) -> String {
    let name = name.trim().to_ascii_lowercase();
    let name = name.strip_prefix(MCP_TOOL_NAME_PREFIX).unwrap_or(&name);
    name.trim_end_matches('_').replace(|ch: char| !ch.is_alphanumeric(), "_")
}
