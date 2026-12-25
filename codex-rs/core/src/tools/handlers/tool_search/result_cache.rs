//! Owns when a search result may be reused.

use std::sync::Arc;

use crate::tools::exact_reuse::ExactReuseKey;
use super::ToolSearchHandler;
use super::ToolSearchResult;
use super::query::ToolSearchQueryKey;
use super::result_budget::tool_search_cache_entry_fits_budget;

pub(super) const MAX_TOOL_SEARCH_RESULT_CACHE: usize = 32;

pub(super) const MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES: usize = 256 * 1024;

// Inventory and access configuration are revalidated by get_or_build before
// this immutable handler can be used by the current router.
pub(super) type ToolSearchReuseKey = ExactReuseKey<ToolSearchQueryKey, [u8; 32], &'static str, [u8; 32]>;

impl ToolSearchHandler {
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

    pub(super) fn search_complete(&self, result: &ToolSearchResult) -> bool {
        self.cache_context["enumeration_complete"] == true
            && result.enumeration_complete
            && result.omitted_result_count == 0
            && result.supplemental_tools.is_empty()
            && result.unmatched_identifiers.is_empty()
            && result.unactivated_matches.is_empty()
            && result.exact_name_ambiguity.is_none()
    }

    fn reuse_key(&self, inputs: ToolSearchQueryKey) -> ToolSearchReuseKey {
        // The cache is confined to this exact inventory/backend/configuration
        // instance, never shared with a merely similar catalog or permission set.
        ExactReuseKey { operation: "tool_search.v1", inputs,
            source_revision: self.inventory_revision, backend: "current_router_catalog",
            configuration: self.inventory_revision }
    }
}
