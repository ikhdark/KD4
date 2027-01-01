//! Owns when a search result may be reused.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_mcp::McpToolCatalogSnapshot;
use codex_mcp::ToolInfo;
use tokio_util::task::AbortOnDropHandle;

use crate::FunctionCallError;
use crate::session::step_context::McpDiscoveryGap;
use crate::session::step_context::StepContext;
use super::ToolSearchHandlerCache;

use crate::tools::exact_reuse::ExactReuseKey;
use super::ToolSearchHandler;
use super::ToolSearchResult;
use super::query::ToolSearchQueryKey;
use super::result_budget::tool_search_cache_entry_fits_budget;

/// Servers announce their lists in bursts, and a search takes a few milliseconds.
const ATTEMPTS: usize = 6;
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_millis(150);
pub(super) const MAX_TOOL_SEARCH_RESULT_CACHE: usize = 32;

pub(super) const MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES: usize = 256 * 1024;

// Inventory and access configuration are revalidated by get_or_build before
// this immutable handler can be used by the current router.
pub(super) type ToolSearchReuseKey = ExactReuseKey<ToolSearchQueryKey, [u8; 32], &'static str, [u8; 32]>;

const CATALOG_CHANGED: &str = "MCP servers kept changing their tools during the search, so nothing was searched.";

impl ToolSearchHandler {
    /// A list change can arrive after sampling, even between two calls in a
    /// single cell. Recheck both cached and fresh results before activation.
    pub(super) async fn search_current(
        &self,
        step: &StepContext,
        cache: &Arc<ToolSearchHandlerCache>,
        key: ToolSearchQueryKey,
    ) -> Result<(Arc<Self>, Arc<ToolSearchResult>), FunctionCallError> {
        let sampled = step.mcp_tool_snapshot().await;
        let manager = step.mcp.manager();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(SETTLE_WAIT).await;
            }
            let live = manager.tool_catalog_snapshot().await;
            let Some(revision) = live.revision else { continue };
            // Only the sampled inventory is callable. Recompute its gaps
            // even for a reused router, then intersect with the live catalog.
            let context = step.tool_router().map(|router| {
                crate::tools::spec_plan::tool_search_cache_context(step, router.exposure_identity())
            }).filter(|context| !self.matches_cache_context(context));
            let handler = Arc::new(self.clone());
            let tools = Arc::clone(&sampled.tools);
            let cache = Arc::clone(cache);
            let query = key.clone();
            let changed = revision != sampled.revision;
            let span = tracing::Span::current();
            let (handler, result) = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                let _entered = span.enter();
                let handler = match context {
                    Some(context) => cache.get_or_build(handler.search_infos.to_vec(), context),
                    None => handler,
                };
                let handler = if changed {
                    handler.intersect_catalog(&cache, &tools, &live)
                } else {
                    handler
                };
                let result = handler.search_resolved(query);
                (handler, result)
            }))
            .await
            .map_err(|error| FunctionCallError::Fatal(format!("tool search task failed: {error}")))?;
            if manager.tool_catalog_revision().await == revision {
                return Ok((handler, result?));
            }
        }
        Err(FunctionCallError::RespondToModel(CATALOG_CHANGED.to_owned()))
    }

    /// Never expand a frozen router. Exclude retired contracts without hiding
    /// unrelated tools, and report that this view cannot certify completeness.
    fn intersect_catalog(
        self: Arc<Self>,
        cache: &ToolSearchHandlerCache,
        sampled: &[ToolInfo],
        live: &McpToolCatalogSnapshot,
    ) -> Arc<Self> {
        let current = live.tools.iter()
            .map(|tool| (tool.canonical_tool_name(), tool))
            .collect::<HashMap<_, _>>();
        let retired = sampled.iter().filter_map(|tool| {
            let name = tool.canonical_tool_name();
            (current.get(&name).copied() != Some(tool)).then_some(name)
        }).collect::<HashSet<_>>();
        if retired.is_empty() && sampled.len() == current.len()
            && live.pending_servers.is_empty() && live.failed_servers.is_empty()
        {
            return self;
        }
        let infos = self.search_infos.iter()
            .filter(|info| info.entry.output.callable_tool_names().iter().all(|name| !retired.contains(name)))
            .cloned()
            .collect();
        let mut context = self.cache_context.clone();
        let gaps = &mut context["inventory_gaps"];
        let mut reasons = gaps.as_array().cloned().unwrap_or_default();
        for (applies, gap) in [
            (!live.pending_servers.is_empty(), McpDiscoveryGap::InventoryPending),
            (!live.failed_servers.is_empty(), McpDiscoveryGap::InventoryFailed),
            (live.pending_servers.is_empty() && live.failed_servers.is_empty(), McpDiscoveryGap::InventoryUnavailable),
        ] {
            let reason = serde_json::json!(gap);
            if applies && !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        *gaps = serde_json::Value::Array(reasons);
        cache.get_or_build(infos, context)
    }

    pub(super) fn cached_search_result(&self, key: &ToolSearchQueryKey) -> Option<Arc<ToolSearchResult>> {
        self.result_cache.get(&self.reuse_key(key.clone()))
    }

    pub(super) fn cache_search_result(&self, key: ToolSearchQueryKey, result: &Arc<ToolSearchResult>) {
        if !self.search_complete(result) {
            return;
        }
        if !tool_search_cache_entry_fits_budget(&key, result) {
            tracing::trace!(
                target: super::LOG_TARGET, normalized_query_bytes = key.query.len(),
                output_tool_count = result.tools.len(),
                cache_entry_byte_limit = MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES,
                "skipped oversized tool search cache entry"
            );
            return;
        }

        self.result_cache.insert(self.reuse_key(key), Arc::clone(result), MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES);
    }

    pub(crate) fn matches_cache_context(&self, context: &serde_json::Value) -> bool {
        &self.cache_context == context
    }

    fn reuse_key(&self, inputs: ToolSearchQueryKey) -> ToolSearchReuseKey {
        // The cache is confined to this exact inventory/backend/configuration
        // instance, never shared with a merely similar catalog or permission set.
        ExactReuseKey { operation: "tool_search.v1", inputs,
            source_revision: self.inventory_revision, backend: "current_router_catalog",
            configuration: self.inventory_revision }
    }
}
