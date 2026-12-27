//! Owns the nested tool catalog given to a cell.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Weak;

use codex_tools::ToolName;
use codex_tools::ToolSpec;

use crate::agent::task_capabilities::TypedToolClass;
use super::CodeModeExecuteHandler;

pub(super) type NestedCatalogRender = Box<dyn FnOnce() -> Arc<[codex_code_mode::ToolDefinition]> + Send>;

pub(super) struct TimeoutCatalog {
    key: TimeoutCatalogKey,
    tools: Arc<[codex_code_mode::ToolDefinition]>,
}

struct TimeoutCatalogKey {
    // Runtime identity binds the exact server configuration as well as the manager
    // that issued the catalog revision. Weak identities do not pin either owner.
    mcp_runtime: Weak<crate::session::McpRuntimeSnapshot>,
    mcp_tool_revision: Option<u64>,
    router: Option<Weak<crate::tools::router::ToolRouter>>,
    terminal_poll_ms: u64,
}

impl TimeoutCatalogKey {
    pub(super) fn matches(&self, other: &Self) -> bool {
        self.mcp_runtime.ptr_eq(&other.mcp_runtime)
            && self.mcp_tool_revision == other.mcp_tool_revision
            && self.terminal_poll_ms == other.terminal_poll_ms
            && match (&self.router, &other.router) {
                (Some(left), Some(right)) => left.ptr_eq(right),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Headroom added to the longest wait a nested tool can be asked to perform, so
/// dispatch, hooks, transport, and lock queueing cannot turn a full-length
/// cooperative yield into a guaranteed hard-timeout failure.
/// Allow a tool-owned long poll or transport timeout to finish before its host deadline.
fn extended_nested_tool_timeout_ms(tool_timeout_ms: u64) -> u64 {
    codex_code_mode::tool_owned_timeout_with_grace(tool_timeout_ms)
}

fn nested_tool_timeout_override(
    tool: &codex_code_mode::ToolDefinition,
    terminal_poll_ms: u64,
) -> Option<u64> {
    let name = tool.input_schema.as_ref()?
        .get(codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY)?.as_str()?;
    if tool.tool_name.namespace.is_some() || tool.tool_name.name != name {
        return None;
    }
    let timeout_ms = match name {
        name if codex_code_mode::is_command_launch_name(name) => crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS,
        "manage_process" => terminal_poll_ms,
        // A status watch adds its requested notification period to this allowance.
        "inspect_git" => codex_git_utils::WATCH_CAPTURE_ALLOWANCE.as_millis() as u64,
        "inspect_files" => crate::tools::handlers::FILE_SEARCH_TIMEOUT.as_millis() as u64,
        _ => return None,
    };
    Some(extended_nested_tool_timeout_ms(timeout_ms))
}

impl CodeModeExecuteHandler {
    pub(crate) fn new_with_input_schemas(
        spec: ToolSpec,
        read_only_assignment: bool,
        direct_nested_tool_specs: Vec<ToolSpec>,
        deferred_nested_tool_specs: Vec<ToolSpec>,
        canonical_input_schemas: HashMap<codex_tools::ToolName, serde_json::Value>,
        effective_contract_revisions: HashMap<codex_tools::ToolName, String>,
        registered: &[crate::tools::registry::RegisteredTool],
    ) -> Self {
        // Build fresh annotations from the registry. External schemas (including
        // identically spelled extension keys) never become runtime authority.
        let mut runtime_metadata = registered
            .iter()
            .filter_map(|tool| {
                let operations = tool.runtime().operation_routes();
                let owner = tool.native_name();
                if operations.is_empty() && owner.is_none() {
                    return None;
                }
                let mut metadata = serde_json::json!({});
                if let Some(name) = owner {
                    metadata[codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY] = name.into();
                }
                if !operations.is_empty() {
                    metadata["x-codex-native-routing-v1"] = serde_json::json!({ "operations": operations });
                }
                Some((tool.tool_name().clone(), metadata))
            })
            .collect::<HashMap<_, _>>();
        let render: NestedCatalogRender = Box::new(move || {
            let mut nested_tool_specs = direct_nested_tool_specs;
            // Deferred tools stay out of the model-visible `exec` description, but
            // code running inside the isolate can discover and invoke them through
            // `ALL_TOOLS`. Cache the complete runtime registry once per handler so
            // every cell does not rebuild it from cloned tool specs.
            nested_tool_specs.extend(deferred_nested_tool_specs);
            // Keep multi-member namespace expansion and sorting with the shared
            // collector, but render provider constraints from their canonical owner.
            let mut enabled_tools = codex_tools::collect_code_mode_tool_definitions_with_input_schemas(
                &nested_tool_specs,
                &canonical_input_schemas,
            );
            // The collector assigns unique normalized names. The runtime also
            // validates catalogs at its host boundary; no second pass is needed here.
            // The rendered descriptions already contain the schema-derived TypeScript
            // declarations. The isolate consumes only callable metadata, so do not
            // clone and transport the original JSON schema trees for every cell.
            for definition in &mut enabled_tools {
                // Keep the immutable runtime catalog revision-bound even when a
                // changed constraint has the same TypeScript projection.
                if let Some(revision) = effective_contract_revisions.get(&definition.tool_name) {
                    definition.description = codex_code_mode::append_to_contract_core(
                        &definition.description,
                        &format!("Effective contract revision: {revision}."),
                    )
                    .into();
                }
                definition.output_schema = None;
                // Send only the producer-owned metadata the host consumes, not
                // the schema trees already rendered into the description. The
                // native read capability must survive that projection; hosts use
                // it to avoid preview custody without probing an older producer.
                let mut metadata = runtime_metadata.remove(&definition.tool_name);
                if let Some(metadata) = &mut metadata
                    && metadata[codex_code_mode::ToolDefinition::NATIVE_OWNER_KEY] == "read_file"
                    && definition.input_schema.as_ref().is_some_and(|schema| {
                        schema
                            .pointer("/properties/full_snapshot/type")
                            .and_then(serde_json::Value::as_str)
                            == Some("boolean")
                    })
                {
                    metadata["properties"] =
                        serde_json::json!({ "full_snapshot": { "type": "boolean" } });
                }
                definition.input_schema = metadata;
            }
            enabled_tools.into()
        });
        let enabled_tools = Arc::new(LazyLock::new(render));
        let warm = Arc::clone(&enabled_tools);
        // Best effort: without a thread the first cell renders it.
        let _ = std::thread::Builder::new()
            .name("code-mode-catalog".to_string())
            .spawn(move || {
                LazyLock::force(&warm);
            });
        Self {
            read_only_assignment,
            spec,
            enabled_tools,
            timeout_catalog: std::sync::Mutex::new(None),
        }
    }

    pub(super) async fn catalog_with_timeouts(
        &self,
        step_context: &crate::session::step_context::StepContext,
        terminal_poll_ms: u64,
    ) -> Arc<[codex_code_mode::ToolDefinition]> {
        // Keep the per-step MCP snapshot and its auth freshness check authoritative,
        // including the empty projection while discovery or auth is unavailable.
        let snapshot = step_context.mcp_tool_snapshot().await;
        let router = step_context.tool_router();
        let key = TimeoutCatalogKey {
            mcp_runtime: Arc::downgrade(&step_context.mcp),
            mcp_tool_revision: (!snapshot.temporarily_unavailable).then_some(snapshot.revision),
            router: router.map(Arc::downgrade),
            terminal_poll_ms,
        };
        {
            let cached = self
                .timeout_catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(catalog) = cached.as_ref()
                && catalog.key.matches(&key)
            {
                return Arc::clone(&catalog.tools);
            }
        }

        // The warm catalog needs no worker hop; a cell that outran initialization
        // must not make a runtime worker render or wait on the cold LazyLock.
        if LazyLock::get(&self.enabled_tools).is_none() {
            let catalog = Arc::clone(&self.enabled_tools);
            let _ = tokio::task::spawn_blocking(move || {
                LazyLock::force(&catalog);
            })
            .await;
        }

        let tool_timeouts = snapshot
            .tools
            .iter()
            .map(|tool| {
                let timeout = step_context
                    .mcp
                    .config()
                    .mcp_server_catalog
                    .server(&tool.server_name)
                    .and_then(|server| server.config().tool_timeout_sec)
                    .unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT);
                (
                    tool.canonical_tool_name(),
                    extended_nested_tool_timeout_ms(
                        u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        let resource_timeout = step_context.mcp.config().mcp_server_catalog.enabled_configs()
            .map(|server| server.tool_timeout_sec.unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT))
            .max().unwrap_or(codex_mcp::DEFAULT_TOOL_TIMEOUT);
        // Build the immutable overlay without holding the cache mutex. Active
        // cells retain their old snapshot; a changed timeout cannot mutate it.
        let tools = self
            .enabled_tools
            .iter()
            .map(|tool| {
                // Native agent waits own their deadlines and cleanup.
                // Match the registered owner, not an external tool with the same leaf.
                // Explicit per-call timeouts still override the host-owned zero.
                let owner_manages_deadline = router.is_some_and(|router| {
                    let name = &tool.tool_name;
                    name.name == "wait_agent"
                        && router.classify_tool_name(&step_context.turn, name)
                            == TypedToolClass::AgentCommunication
                });
                let mut tool = tool.clone();
                tool.default_timeout_ms = if owner_manages_deadline {
                    Some(0)
                } else if let Some(&timeout) = tool_timeouts.get(&tool.tool_name) {
                    Some(timeout)
                } else if tool.tool_name == ToolName::plain("mcp_resources")
                    && tool.input_schema.as_ref().is_some_and(|schema| {
                        schema.get("x-codex-native-routing-v1").is_some()
                    })
                {
                    Some(extended_nested_tool_timeout_ms(u64::try_from(resource_timeout.as_millis()).unwrap_or(u64::MAX)))
                } else if tool.tool_name == ToolName::namespaced("web", "run") {
                    // Web operation plus terminal event settlement.
                    Some(extended_nested_tool_timeout_ms(60_000 + 10_000))
                } else {
                    nested_tool_timeout_override(&tool, terminal_poll_ms)
                };
                tool
            })
            .collect::<Arc<[_]>>();
        let displaced = {
            let mut cached = self
                .timeout_catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(catalog) = cached.as_ref()
                && catalog.key.matches(&key)
            {
                return Arc::clone(&catalog.tools);
            }
            cached.replace(TimeoutCatalog {
                key,
                tools: Arc::clone(&tools),
            })
        };
        drop(displaced);
        tools
    }
}
